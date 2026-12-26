package com.agentc2.companion

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONArray
import org.json.JSONObject

internal class WorktreeTarget(
    private val model: CompanionModel,
    private val row: JSONObject,
    private val operation: String
) {
    private val origin = model.address
    private val handle = model.handle
    private val generation = row.optString("terminalGeneration")
    fun current(): Boolean {
        if (origin != model.address || handle.isEmpty() || handle != model.handle ||
            model.selected !== row || !model.canObserve(row)) return false
        if (!model.inventory.has("sessions")) return true
        return model.sessions.singleOrNull { it.optString("key") == row.optString("key") }?.let { live ->
            model.canObserve(live) && live.optString("worktreeOperation") == operation &&
                live.optString("terminalGeneration") == generation
        } == true
    }
}

@Composable
internal fun WorktreeChanges(model: CompanionModel, row: JSONObject) {
    val operation = (row.opt("worktreeOperation") as? String)?.takeIf(String::isNotBlank) ?: return
    if (!model.supports("diff:files") || !model.supports("diff:detail")) return
    val origin = model.address
    val handle = model.handle
    val host = row.optString("hostId")
    val name = row.optString("id")
    val target = WorktreeTarget(model, row, operation)
    var shown by remember(origin, row, operation) { mutableStateOf(false) }
    val available = target.current()
    Action("Changed files", available) { shown = true }
    if (!shown) return
    key(handle, available) {
        val changes = remember { Changes(model, host, name, operation, target::current) }
        DisposableEffect(changes) { onDispose { changes.active = false } }
        LaunchedEffect(changes) { if (available) changes.refresh() }
        Dialog(onDismissRequest = { shown = false }, properties = DialogProperties(usePlatformDefaultWidth = false,
            dismissOnClickOutside = false)) {
            Surface(Modifier.fillMaxSize().safeDrawingPadding()) {
                Column(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        Column(Modifier.weight(1f)) {
                            Text("Worktree changes", style = MaterialTheme.typography.headlineSmall)
                            Text(row.optString("title") + " · " + row.optString("hostName", host), maxLines = 2)
                        }
                        Action("Close") { shown = false }
                    }
                    Action("Refresh changes", available) { changes.refresh() }
                    if (!available) {
                        Text("This worktree view is stale. Reconnect or reopen the current session.")
                    } else {
                        LazyColumn(Modifier.heightIn(max = 160.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            items(changes.files) { file ->
                                val selectedFile = file == changes.file
                                OutlinedButton(onClick = { changes.select(file) },
                                    colors = ButtonDefaults.outlinedButtonColors(
                                        containerColor = if (selectedFile) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                                        contentColor = if (selectedFile) MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
                                    modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp).semantics {
                                        selected = selectedFile
                                    }) {
                                    Text(file.optString("path"), Modifier.fillMaxWidth())
                                }
                            }
                        }
                        HorizontalDivider()
                        val detail = changes.detail
                        when {
                            changes.loading -> Text(if (changes.file == null) "Reading changed files…" else "Reading diff…")
                            changes.error.isNotBlank() -> Text(changes.error, color = MaterialTheme.colorScheme.error)
                            changes.files.isEmpty() -> Text("No changed files.")
                            detail == null -> Text("Select a changed file.")
                            else -> DiffContent(detail, Modifier.weight(1f))
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun DiffContent(detail: JSONObject, modifier: Modifier) {
    when {
        detail.optBoolean("large") -> Text("Diff exceeds the desktop's display limit.")
        detail.optBoolean("binary") -> Text("Binary change.")
        else -> LazyColumn(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            val summary = detail.optString("summary")
            val staged = detail.optJSONArray("staged").rows()
            val unstaged = detail.optJSONArray("unstaged").rows()
            if (summary.isNotBlank()) item { PatchText(summary) }
            if (staged.isNotEmpty()) {
                item { Text("Staged", style = MaterialTheme.typography.titleMedium) }
                items(staged) { PatchText(it.optString("text")) }
            }
            if (unstaged.isNotEmpty()) {
                item { Text("Unstaged", style = MaterialTheme.typography.titleMedium) }
                items(unstaged) { PatchText(it.optString("text")) }
            }
            if (summary.isBlank() && staged.isEmpty() && unstaged.isEmpty()) item { Text("No changes for this file.") }
        }
    }
}

@Composable
private fun PatchText(text: String) {
    SelectionContainer(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())) {
        Text(text, fontFamily = FontFamily.Monospace, softWrap = false)
    }
}

internal class Changes(private val model: CompanionModel, private val host: String, private val name: String,
    private val operation: String, private val viewIsCurrent: () -> Boolean) {
    var active = true
    private var request = 0
    var files by mutableStateOf(emptyList<JSONObject>())
        private set
    var file by mutableStateOf<JSONObject?>(null)
        private set
    var detail by mutableStateOf<JSONObject?>(null)
        private set
    var loading by mutableStateOf(true)
        private set
    var error by mutableStateOf("")
        private set

    fun refresh() {
        val previouslySelected = file?.optString("id")
        file = null
        files = emptyList()
        load("diff:files", scope()) { result ->
            if (result !is JSONArray) return@load false
            files = result.rows().filter { it.optString("id").isNotBlank() && it.optString("path").isNotBlank() }
            files.singleOrNull { it.optString("id") == previouslySelected }?.let(::select)
            true
        }
    }

    fun select(next: JSONObject) {
        file = next
        load("diff:detail", scope().put("fileId", next.getString("id"))) { result ->
            detail = result as? JSONObject
            detail != null
        }
    }

    private fun scope() = obj("hostId" to host, "name" to name, "operationId" to operation)

    private fun load(method: String, args: JSONObject, accept: (Any?) -> Boolean) {
        val version = ++request
        fun current() = active && version == request && viewIsCurrent()
        if (!current()) return
        detail = null
        loading = true
        error = ""
        fun fail(message: String) {
            loading = false
            error = message
        }
        model.call(method, args, onError = ::fail, failureIsCurrent = ::current,
            onNoReply = { fail("No reply for worktree changes. Refresh to try again.") }) { result ->
            if (current()) {
                loading = false
                if (!accept(result)) fail("Could not read worktree changes.")
            }
        }
    }
}
