package com.agentc2.companion

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.delay
import org.json.JSONArray
import org.json.JSONObject

private val historyProviders = mapOf(
    "codex" to "Codex", "claude" to "Claude", "antigravity" to "Antigravity", "opencode" to "OpenCode"
)
private val savedHistoryId = Regex("[A-Za-z0-9_-]{6,100}")

internal fun CompanionModel.supportsHistoryCleanup() =
    listOf("cleanup:state", "cleanup:preview", "cleanup:execute").all(::supports)

internal fun isSavedHistory(row: JSONObject) = row.optString("kind") == "conversation" &&
    !row.optBoolean("stale") && row.optString("provider") in historyProviders &&
    row.optString("id").matches(savedHistoryId) && row.optString("hostId").isNotBlank()

@Composable
internal fun HistoryCleanupAction(m: CompanionModel) {
    if (!m.supportsHistoryCleanup()) {
        Text("History cleanup · available on desktop")
        return
    }
    var open by remember(m.address) { mutableStateOf(false) }
    Action("History cleanup", m.connected) { open = true }
    if (open) HistoryCleanupDialog(m) { open = false }
}

@Composable
internal fun HistoryCleanupDialog(m: CompanionModel, target: JSONObject? = null, close: () -> Unit) {
    val settings = m.bootstrap.optJSONObject("settings")
    val hosts = settings?.optJSONArray("hosts").rows().filter { it.optBoolean("enabled", true) }
        .mapNotNull { row -> (row.opt("id") as? String)?.takeIf(String::isNotBlank)?.let { id ->
            val name = row.optString("name", id).ifBlank { id }
            id to if (id == name) id else "$name ($id)"
        } }.toMap()
    var hostId by remember { mutableStateOf(target?.optString("hostId") ?: hosts.keys.firstOrNull().orEmpty()) }
    var provider by remember { mutableStateOf(target?.optString("provider") ?: "codex") }
    // A connection change discards a review. The persisted outcomes can be read on reconnect.
    key(m.address, m.connected) {
        val review = remember { HistoryReview(m) }
        DisposableEffect(review) { onDispose { review.active = false } }
        LaunchedEffect(m.connected) { if (m.connected) review.loadOutcomes() }
        Dialog(onDismissRequest = { if (!review.busy) close() }, properties = DialogProperties(
            usePlatformDefaultWidth = false, dismissOnClickOutside = false)) {
            Surface(Modifier.fillMaxSize().safeDrawingPadding().imePadding()) {
                Column(Modifier.padding(horizontal = 16.dp)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically) {
                        Text("History cleanup", style = MaterialTheme.typography.headlineSmall)
                        Action("Close", !review.busy, close)
                    }
                    Column(Modifier.weight(1f).verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        if (!m.connected) Text("Reconnect to review cleanup outcomes.")
                        if (target == null) {
                            HistoryChoice("History host", hostId, hosts, m.connected && !review.busy) {
                                review.clearPreview()
                                hostId = it
                            }
                            HistoryChoice("History provider", provider, historyProviders, m.connected && !review.busy) {
                                review.clearPreview()
                                provider = it
                            }
                        } else {
                            Text("${hosts[hostId] ?: hostId} · ${historyProviders[provider]}")
                            Text("Conversation: ${target.optString("title", target.optString("id"))}")
                        }
                        Text("Deletion permanently removes reviewed conversation files and provider records. Live or ambiguous histories are excluded.")
                        if (provider == "antigravity") Text(
                            "Antigravity CLI 1.4.4 deletes by exact ID. Its picker may remove its own internal worktrees and sidecars. Back up uncommitted work before enabling retention."
                        )
                        val enabled = m.connected && m.supportsHistoryCleanup() && hostId in hosts && !review.busy
                        if (hostId !in hosts) Text("Choose an enabled host to review history.")
                        key(hostId, provider) {
                            var days by remember { mutableStateOf("30") }
                            var allowPinned by remember { mutableStateOf(false) }
                            val age = days.toIntOrNull()?.takeIf { it in 1..36500 }
                            if (target == null) HistoryAge("Minimum age in days", days, enabled) {
                                review.clearPreview()
                                days = it
                            }
                            HistoryCheckbox("Include pinned histories in this preview", allowPinned, enabled) {
                                review.clearPreview()
                                allowPinned = it
                            }
                            Action(if (target == null) "Preview old histories" else "Preview selected history",
                                enabled && age != null) {
                                review.preview(hostId, provider, requireNotNull(age), allowPinned, target?.optString("id"))
                            }
                            if (target == null && settings != null && m.supports("cleanup:save-retention")) {
                                RetentionEditor(review, settings, hostId, hosts[hostId].orEmpty(), provider, enabled)
                            }
                        }
                        if (review.busy) Text("Working…")
                        if (review.message.isNotBlank()) Text(review.message, color = MaterialTheme.colorScheme.primary)
                        CleanupPreview(review, hosts[hostId].orEmpty(), enabled)
                        CleanupOutcomes(review, hostId, provider, target?.optString("key"), enabled)
                        Spacer(Modifier.height(12.dp))
                    }
                }
            }
        }
    }
}

@Composable
private fun HistoryChoice(label: String, value: String, choices: Map<String, String>, enabled: Boolean,
    select: (String) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        Action("$label · ${choices[value] ?: "Choose"}", enabled && choices.isNotEmpty()) { open = true }
        DropdownMenu(open, { open = false }) {
            choices.forEach { (id, name) ->
                DropdownMenuItem(text = { Text(name) }, onClick = { open = false; select(id) }, enabled = enabled)
            }
        }
    }
}

@Composable
private fun HistoryAge(label: String, value: String, enabled: Boolean, update: (String) -> Unit) {
    OutlinedTextField(value, { if (it.length <= 5 && it.all(Char::isDigit)) update(it) },
        modifier = Modifier.fillMaxWidth(), enabled = enabled, label = { Text(label) }, singleLine = true,
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
        isError = value.toIntOrNull() !in 1..36500)
}

@Composable
private fun HistoryCheckbox(label: String, checked: Boolean, enabled: Boolean, update: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).toggleable(checked, enabled = enabled,
        role = Role.Checkbox, onValueChange = update), verticalAlignment = Alignment.CenterVertically) {
        Checkbox(checked, onCheckedChange = null, enabled = enabled)
        Text(label, Modifier.padding(start = 8.dp))
    }
}

@Composable
private fun CleanupPreview(review: HistoryReview, host: String, enabled: Boolean) {
    val preview = review.preview ?: return
    val items = preview.optJSONArray("items").rows()
    val expires = preview.optLong("expiresAt")
    var expired by remember(preview) { mutableStateOf(false) }
    LaunchedEffect(preview) {
        delay((expires - System.currentTimeMillis()).coerceAtLeast(0))
        expired = true
    }
    Text("Review ${items.size} ${if (items.size == 1) "history" else "histories"}", style = MaterialTheme.typography.titleMedium)
    Text("${historyProviders[preview.optString("provider")]} · $host")
    if (items.isEmpty()) Text("No saved histories match this preview.")
    if (preview.optBoolean("truncated")) Text("Showing the first 50 histories. Preview again for another batch.")
    Text(if (expired) "Preview expired. Request a fresh review." else "This preview expires in five minutes.")
    items.forEach { item ->
        val key = item.optString("key")
        val title = item.optString("title", key)
        val allowed = item.optBoolean("eligible")
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(12.dp)) {
                HistoryCheckbox(title, key in review.selected, enabled && allowed && !expired) { checked ->
                    review.selected = if (checked) review.selected + key else review.selected - key
                }
                val reason = item.optString("reason").ifBlank {
                    when {
                        !allowed -> "Ineligible"
                        item.optBoolean("missing") -> "Already absent. Remove remaining local references."
                        else -> "Eligible for deletion"
                    }
                }
                val bytes = (item.opt("bytes") as? Number)?.toLong()
                val size = bytes?.let { "${if (item.optBoolean("estimated")) "About " else ""}$it bytes" }
                    ?: "Size unavailable"
                Text("$reason · $size · ${item.optString("updatedAt", "Activity unknown")}")
                val files = item.optJSONArray("files")
                if (files != null && files.length() > 0) {
                    var expanded by remember(preview, key) { mutableStateOf(false) }
                    val paths = if (files.length() == 1) "1 path" else "${files.length()} paths"
                    Action(if (expanded) "Hide reviewed paths" else "Review $paths") { expanded = !expanded }
                    if (expanded) SelectionContainer {
                        Text((0 until files.length()).joinToString("\n") { files.optString(it) })
                    }
                }
            }
        }
    }
    val selected = items.filter { it.optBoolean("eligible") && it.optString("key") in review.selected }
    val titles = selected.joinToString("\n") { "${it.optString("title")} · ${it.optString("id")}" }
    val count = "${selected.size} ${if (selected.size == 1) "history" else "histories"}"
    key(preview, review.selected) {
        Confirm("Delete selected histories", "Permanently delete $count from $host " +
            "(${historyProviders[preview.optString("provider")]}).\n\n$titles\n\nThis cannot be undone.",
            enabled && !expired && selected.isNotEmpty()) { review.execute(preview, selected.map { it.optString("key") }) }
    }
}

@Composable
private fun RetentionEditor(review: HistoryReview, settings: JSONObject, hostId: String, host: String,
    provider: String, enabled: Boolean) {
    var baseline by remember { mutableStateOf<JSONObject?>(null) }
    val previous = baseline
    if (previous == null) {
        Action("Automatic retention", enabled) { baseline = settings }
        return
    }
    val policies = previous.optJSONArray("cleanup").rows()
    val current = policies.find { it.optString("hostId") == hostId && it.optString("provider") == provider }
    var keepDays by remember(previous) { mutableStateOf((current?.optInt("days", 30) ?: 30).toString()) }
    var automatic by remember(previous) { mutableStateOf(current?.optBoolean("enabled") == true) }
    val days = keepDays.toIntOrNull()?.takeIf { it in 1..36500 }
    Text("Automatic retention · $host · ${historyProviders[provider]}", style = MaterialTheme.typography.titleMedium)
    HistoryCheckbox("Automatically delete old, unpinned histories", automatic, enabled) {
        review.clearPreview()
        automatic = it
    }
    HistoryAge("Retention age in days", keepDays, enabled) {
        review.clearPreview()
        keepDays = it
    }
    Text("Enabled policies run daily while the desktop is running, up to 50 histories per host and provider. Pinned, live, ambiguous or unsupported histories are excluded.")
    Text("Last automatic run: ${review.lastRuns.optString("$hostId/$provider", "Never")}")
    Action("Preview retention / run now", enabled && days != null) {
        review.preview(hostId, provider, requireNotNull(days), false, null)
    }
    val summary = if (automatic) "Automatically delete eligible, unpinned histories at least $keepDays days old"
        else "Turn off automatic deletion"
    Confirm("Save retention", "$summary on $host for ${historyProviders[provider]}?", enabled && days != null) {
        val updated = obj("hostId" to hostId, "provider" to provider, "days" to days, "enabled" to automatic)
        val otherPolicies = policies.filterNot { it === current }
        review.saveRetention(previous, JSONArray(otherPolicies + updated)) { baseline = it }
    }
    Action("Close retention editor", !review.busy) { baseline = null }
}

@Composable
private fun CleanupOutcomes(review: HistoryReview, host: String, provider: String, key: String?, enabled: Boolean) {
    Text("Recent cleanup outcomes", style = MaterialTheme.typography.titleMedium)
    Action("Refresh outcomes", enabled && !review.loading) { review.loadOutcomes() }
    val results = review.results.filter { it.optString("hostId") == host && it.optString("provider") == provider &&
        (key == null || it.optString("key") == key) }.take(50)
    if (review.loading) Text("Loading outcomes…")
    else if (results.isEmpty()) Text("No recorded outcomes for this selection.")
    results.forEach { result ->
        Text(listOf(result.optString("status"), result.optString("key"), result.optString("at"),
            result.optString("detail")).filter(String::isNotBlank).joinToString(" · "))
    }
}

private class HistoryReview(private val model: CompanionModel) {
    var active = true
    var busy by mutableStateOf(false)
        private set
    var loading by mutableStateOf(false)
        private set
    var message by mutableStateOf("")
        private set
    var preview by mutableStateOf<JSONObject?>(null)
        private set
    var selected by mutableStateOf(emptySet<String>())
    var lastRuns by mutableStateOf(JSONObject())
        private set
    var results by mutableStateOf(emptyList<JSONObject>())
        private set
    private var outcomeRead = 0

    fun clearPreview() {
        preview = null
        selected = emptySet()
    }

    fun loadOutcomes() {
        val read = ++outcomeRead
        fun current() = active && read == outcomeRead
        fun fail(error: String) {
            loading = false
            message = error
        }
        loading = true
        model.call("cleanup:state", onError = ::fail, failureIsCurrent = ::current,
            onNoReply = { fail("No reply for cleanup outcomes. Refresh to check again.") }) { result ->
            if (current()) {
                val state = result as? JSONObject
                val rows = state?.optJSONArray("results")
                val runs = state?.optJSONObject("lastRuns")
                if (rows == null || runs == null) fail("Invalid cleanup outcomes received.")
                else {
                    results = rows.rows()
                    lastRuns = runs
                    loading = false
                }
            }
        }
    }

    fun preview(host: String, provider: String, days: Int, pinned: Boolean, id: String?) {
        clearPreview()
        val input = obj("hostId" to host, "provider" to provider, "days" to days, "allowPinned" to pinned)
        if (id != null) input.put("ids", JSONArray(listOf(id)))
        request("cleanup:preview", "No reply for the preview. Request a new review.", input) { result ->
            val value = result as? JSONObject
            val rows = value?.optJSONArray("items")
            val items = rows.rows()
            val valid = value != null && rows != null && rows.length() == items.size && items.size <= 50 &&
                value.optString("hostId") == host && value.optString("provider") == provider &&
                value.optInt("days") == days && value.opt("allowPinned") == pinned &&
                (value.opt("token") as? String)?.isNotBlank() == true &&
                value.optLong("expiresAt") > System.currentTimeMillis() &&
                items.all { item ->
                    val historyId = item.opt("id") as? String ?: return@all false
                    historyId.matches(savedHistoryId) && (id == null || historyId == id) &&
                        item.optString("key") == "$host/$provider:$historyId"
                } && items.distinctBy { it.optString("key") }.size == items.size
            if (valid) preview = value else message = "The cleanup preview expired or did not match the requested scope."
        }
    }

    fun execute(reviewed: JSONObject, keys: List<String>) {
        if (busy || reviewed !== preview) return
        clearPreview()
        if (reviewed.optLong("expiresAt") <= System.currentTimeMillis()) {
            message = "Preview expired. Request a fresh review."
            return
        }
        request("cleanup:execute", "No reply for deletion. Refresh outcomes before trying again.",
            reviewed.getString("token"), JSONArray(keys)) { result ->
            val rows = result as? JSONArray
            if (rows == null) {
                message = "No confirmed deletion outcome. Refresh outcomes before trying again."
            } else {
                outcomeRead++
                loading = false
                val updated = rows.rows()
                val completed = updated.map { it.optString("key") }.toSet()
                results = updated + results.filterNot { it.optString("key") in completed }
                message = "Review the outcomes for this batch."
                model.refresh()
            }
        }
    }

    fun saveRetention(previous: JSONObject, policies: JSONArray, saved: (JSONObject) -> Unit) {
        clearPreview()
        request("cleanup:save-retention", "No reply for retention. Refresh settings before editing again.",
            policies, previous) { result ->
            val settings = result as? JSONObject
            if (settings == null) message = "Could not verify the saved retention policy. Refresh settings."
            else {
                saved(settings)
                message = "Retention saved."
            }
            model.refresh()
        }
    }

    private fun request(method: String, noReply: String, vararg args: Any, read: (Any?) -> Unit) {
        if (busy || !active || !model.connected) return
        busy = true
        message = ""
        fun fail(error: String) {
            if (!active) return
            busy = false
            message = error
        }
        model.call(method, *args, onError = ::fail, onNoReply = { fail(noReply) }, failureIsCurrent = { active }) { result ->
            if (active) {
                busy = false
                read(result)
            }
        }
    }
}
