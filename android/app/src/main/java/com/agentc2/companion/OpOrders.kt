package com.agentc2.companion

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.util.UUID

@Composable
internal fun OpOrders(model: CompanionModel) {
    if (!model.supports("oporder:list")) {
        Text("OpOrders · available on desktop")
        return
    }
    var shown by remember(model.address) { mutableStateOf(false) }
    Action("OpOrders", model.connected) { shown = true }
    if (!shown) return

    val editor = remember(model.address) { OpOrderEditor(model) }
    val hosts = model.bootstrap.optJSONObject("settings")?.optJSONArray("hosts").rows()
        .filter { it.optBoolean("enabled", true) }.mapNotNull { host ->
            val id = (host.opt("id") as? String)?.takeIf(String::isNotBlank) ?: return@mapNotNull null
            val name = host.optString("name", id).ifBlank { id }
            id to if (name == id) id else "$name ($id)"
        }.toMap()
    val enabled = model.connected && !editor.busy
    val canPreview = model.supports("oporder:preview")
    val canEnroll = model.supports("oporder:enroll")
    val close: () -> Unit = {
        if (!editor.busy) {
            editor.clearReview()
            shown = false
        }
    }
    LaunchedEffect(model.connected) { editor.connectionChanged() }
    DisposableEffect(editor) { onDispose { editor.active = false } }

    Dialog(onDismissRequest = close, properties = DialogProperties(usePlatformDefaultWidth = false,
        dismissOnClickOutside = false)) {
        Surface(Modifier.fillMaxSize().safeDrawingPadding().imePadding()) {
            Column(Modifier.padding(horizontal = 16.dp)) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically) {
                    Text("Project OpOrders", style = MaterialTheme.typography.headlineSmall)
                    Action("Close", !editor.busy, close)
                }
                Column(Modifier.weight(1f).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (!model.connected) Text("Reconnect to read the latest enrollment state.")
                    if (editor.busy) Text("Working…")
                    if (editor.message.isNotBlank()) Text(editor.message, color = MaterialTheme.colorScheme.primary)
                    Text("Review project guidance and MCP configuration before enabling sync on a Git worktree.")
                    if (!canPreview || !canEnroll) Text("Preview and enrollment are available on desktop.")
                    val order = editor.draft
                    val id = order?.optString("id").orEmpty()
                    val choices = editor.orders.associate { item ->
                        val hostId = item.optString("hostId")
                        val state = if (item.optBoolean("enabled")) "Syncing" else "Paused"
                        val repository = item.optString("repository")
                        item.optString("id") to "$state · ${hosts[hostId] ?: hostId} · $repository"
                    }
                    ChoiceMenu("OpOrder", id, choices, enabled) { selected ->
                        editor.select(editor.orders.find { it.optString("id") == selected })
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Action("Add OpOrder", enabled && canPreview && hosts.isNotEmpty()) {
                            editor.create(hosts.keys.first())
                        }
                        Action("Reload orders", enabled) { editor.reload() }
                    }
                    if (order != null) {
                        val hostId = order.optString("hostId")
                        val host = hosts[hostId] ?: hostId
                        val repository = order.optString("repository")
                        OpOrderFields(editor, order, hosts, enabled && canPreview)
                        Action("Preview remote changes", enabled && canPreview && hostId in hosts && repository.isNotBlank()) {
                            editor.preview()
                        }
                        val reviewed = editor.review
                        reviewed?.let { OpOrderPreview(it.response) }
                        key(reviewed) {
                            val apply = if (order.optBoolean("enabled")) "Apply update" else "Apply and enable sync"
                            val revision = reviewed?.response?.optString("revision").orEmpty()
                            Confirm(apply, "Apply the reviewed changes and enable sync?\n\n$host · $repository\n\nRevision $revision",
                                enabled && canEnroll && reviewed?.ready == true && hostId in hosts) { editor.apply() }
                        }
                        val saved = editor.orders.find { it.optString("id") == id }
                        if (saved != null && model.supports("oporder:save")) {
                            val savedHost = saved.optString("hostId")
                            val target = "${hosts[savedHost] ?: savedHost} · ${saved.optString("repository")}"
                            if (saved.optBoolean("enabled")) {
                                Confirm("Pause sync", "Pause future sync for $target?", enabled) { editor.change(saved, false) }
                            }
                            Confirm("Remove OpOrder", "Remove enrollment for $target? Remote files stay in place.", enabled) {
                                editor.change(saved, true)
                            }
                        }
                    }
                    Spacer(Modifier.height(12.dp))
                }
            }
        }
    }
}

@Composable
private fun OpOrderFields(editor: OpOrderEditor, order: JSONObject, hosts: Map<String, String>, enabled: Boolean) {
    ChoiceMenu("Project host", order.optString("hostId"), hosts, enabled) { editor.edit("hostId", it) }
    OrderField("Remote Git worktree root", order.optString("repository"), enabled) { editor.edit("repository", it) }
    OrderField("Shared instructions", order.optString("instructions"), enabled) { editor.edit("instructions", it) }
    val overrides = order.optJSONObject("overrides")
    mapOf("claude" to "Claude", "antigravity" to "Antigravity", "codex" to "Codex").forEach { (key, name) ->
        OrderField("$name override", overrides?.optString(key).orEmpty(), enabled) { editor.override(key, it) }
    }
    Text("Use shared instructions for Codex. Preview reports any unsupported provider overrides.")
    OrderField("MCP servers (JSON array)", editor.mcp, enabled, editor::editMcp)
    Text("Provide remote environment variable names for credentials.")
}

@Composable
private fun OrderField(label: String, value: String, enabled: Boolean, update: (String) -> Unit) {
    OutlinedTextField(value, update, enabled = enabled, label = { Text(label) },
        modifier = Modifier.fillMaxWidth(), maxLines = 6)
}

@Composable
private fun OpOrderPreview(response: JSONObject) {
    Text(if (response.optBoolean("ready")) "Ready to apply" else "Review required",
        style = MaterialTheme.typography.titleMedium)
    response.optJSONArray("unsupported")?.let { items ->
        repeat(items.length()) { index -> Text(items.optString(index), color = MaterialTheme.colorScheme.error) }
    }
    response.optJSONArray("changes").rows().forEach { change ->
        Text("${change.optString("path")} · ${change.optString("status")}")
        (change.opt("reason") as? String)?.takeIf(String::isNotBlank)?.let { Text(it) }
        val diff = change.optString("diff")
        if (diff.isNotBlank()) SelectionContainer { Text(diff) }
    }
}

private data class OpOrderReview(val order: JSONObject, val response: JSONObject) {
    val ready get() = response.optBoolean("ready")
}

private class OpOrderEditor(private val model: CompanionModel) {
    var active = true
    var busy by mutableStateOf(false)
        private set
    var message by mutableStateOf("")
        private set
    var orders by mutableStateOf(emptyList<JSONObject>())
        private set
    var draft by mutableStateOf<JSONObject?>(null)
        private set
    var mcp by mutableStateOf("[]")
        private set
    var review by mutableStateOf<OpOrderReview?>(null)
        private set
    private var connection = 0

    fun connectionChanged() {
        connection++
        busy = false
        review = null
        if (model.connected) reload(keepDraft = true)
    }

    fun reload(keepDraft: Boolean = false) {
        clearReview()
        request("oporder:list") { result -> updateOrders(result as? JSONArray, keepDraft) }
    }

    fun select(order: JSONObject?) {
        clearReview()
        draft = order?.let { JSONObject(it.toString()) }
        mcp = order?.optJSONArray("mcp")?.toString(2) ?: "[]"
        message = ""
    }

    fun create(host: String) = select(obj("version" to 1, "id" to UUID.randomUUID().toString(), "hostId" to host,
        "repository" to "", "enabled" to false, "instructions" to "", "mcp" to JSONArray(),
        "overrides" to obj("codex" to "", "claude" to "", "antigravity" to "")))

    fun edit(field: String, value: Any) {
        clearReview()
        draft = draft?.let { JSONObject(it.toString()).put(field, value) }
        message = ""
    }

    fun override(provider: String, value: String) {
        val overrides = draft?.optJSONObject("overrides") ?: return
        edit("overrides", JSONObject(overrides.toString()).put(provider, value))
    }

    fun editMcp(value: String) {
        clearReview()
        mcp = value
        message = ""
    }

    fun clearReview() {
        val cancel = review?.ready == true
        review = null
        if (cancel && model.connected && model.supports("oporder:cancel")) {
            model.call("oporder:cancel", failureIsCurrent = { false })
        }
    }

    fun preview() {
        clearReview()
        val order = draft?.let { JSONObject(it.toString()) } ?: return
        try {
            order.put("mcp", JSONArray(mcp))
        } catch (_: JSONException) {
            message = "MCP servers must be a JSON array."
            return
        }
        request("oporder:preview", order) { result ->
            val response = result as? JSONObject
            if (response == null || response.optString("repository") != order.optString("repository") ||
                response.optJSONArray("changes") == null || response.optJSONArray("unsupported") == null ||
                (response.optBoolean("ready") && !response.optString("revision").matches(Regex("[a-f0-9]{64}")))) {
                message = "The preview did not match this checkout or had an invalid revision."
            } else review = OpOrderReview(order, response)
        }
    }

    fun apply() {
        val approved = review?.takeIf { it.ready } ?: return
        review = null
        request("oporder:enroll", approved.order, approved.response.getString("revision")) {
            finish(it, "OpOrder applied.")
        }
    }

    fun change(saved: JSONObject, remove: Boolean) {
        clearReview()
        request("oporder:save", saved, remove) { finish(it, if (remove) "OpOrder removed." else "Sync paused.") }
    }

    private fun finish(result: Any?, success: String) {
        if (updateOrders((result as? JSONObject)?.optJSONArray("opOrders"), keepDraft = false)) {
            message = success
            model.refresh()
        }
    }

    private fun updateOrders(rows: JSONArray?, keepDraft: Boolean): Boolean {
        if (rows == null) {
            message = "Could not verify the OpOrders. Reload to check the saved state."
            return false
        }
        orders = rows.rows()
        if (draft == null || !keepDraft) {
            select(orders.find { it.optString("id") == draft?.optString("id") } ?: orders.firstOrNull())
        }
        return true
    }

    private fun request(method: String, vararg args: Any, done: (Any?) -> Unit) {
        if (!active || !model.connected || busy) return
        val submitted = connection
        fun current() = active && model.connected && submitted == connection
        fun fail(error: String) {
            if (current()) {
                busy = false
                message = error
            }
        }
        busy = true
        message = ""
        model.call(method, *args, onError = ::fail, onNoReply = { fail("No reply. Reload orders to check the outcome.") },
            failureIsCurrent = ::current) { result ->
            if (current()) {
                busy = false
                done(result)
            }
        }
    }
}
