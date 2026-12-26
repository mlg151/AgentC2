package com.agentc2.companion

import android.os.SystemClock
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONArray
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

private val flashId = Regex("[a-f0-9]{32}")

private fun JSONObject.flashTarget(): String {
    val id = optString("hostId")
    val name = optString("hostName", id).ifBlank { id }
    val host = if (name == id) id else "$name ($id)"
    return "$host / ${optString("name")}"
}

private data class FlashRequest(val row: JSONObject, val deadline: Double) {
    fun pending(wallTime: Long = System.currentTimeMillis(), elapsedTime: Long = SystemClock.elapsedRealtime()) =
        row.optString("state") == "pending" && row.optBoolean("connected") &&
            row.optDouble("expiresAt") * 1000 > wallTime && deadline > elapsedTime
}

private fun JSONArray?.flashRequests(): List<FlashRequest> {
    val timeOffset = System.currentTimeMillis() - SystemClock.elapsedRealtime()
    return rows().filter {
        it.optString("provider") == "claude" && flashId.matches(it.optString("id")) &&
            it.optString("hostId").isNotBlank() && it.optString("name").isNotBlank()
    }.map { FlashRequest(it, it.optDouble("expiresAt") * 1000 - timeOffset) }
}

private fun JSONObject.matchesFlash(session: JSONObject) =
    optString("hostId") == session.optString("hostId") && optString("name") == session.optString("id")

@Composable
internal fun FlashQueue(model: CompanionModel) {
    if (!model.supports("flash:list")) {
        Text("Flash Traffic · available on desktop")
        return
    }
    var shown by remember(model.address) { mutableStateOf(false) }
    Action("Flash Traffic", model.connected) { shown = true }
    if (!shown) return
    key(model.address, model.connected) {
        val queue = remember { FlashQueueState(model) }
        DisposableEffect(queue) { onDispose { queue.active = false } }
        LaunchedEffect(queue) { if (model.connected) queue.refresh() }
        Dialog(onDismissRequest = { shown = false }, properties = DialogProperties(
            usePlatformDefaultWidth = false, dismissOnClickOutside = false)) {
            Surface(Modifier.fillMaxSize().safeDrawingPadding()) {
                Column(Modifier.padding(horizontal = 16.dp)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically) {
                        Text("Flash Traffic", style = MaterialTheme.typography.headlineSmall)
                        Action("Close") { shown = false }
                    }
                    Action("Refresh requests", model.connected && !queue.loading) { queue.refresh() }
                    if (!model.connected) Text("Reconnect to review permission requests.")
                    else if (queue.loading) Text("Refreshing permission requests…")
                    else if (queue.message.isNotBlank()) Text(queue.message, color = MaterialTheme.colorScheme.primary)
                    else if (queue.requests.isEmpty()) Text("No verified requests. Check inferred prompts in their terminal.")
                    LazyColumn(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp),
                        contentPadding = PaddingValues(vertical = 8.dp)) {
                        items(queue.requests) { item ->
                            val request = item.row
                            val terminal = queue.terminals.singleOrNull { request.matchesFlash(it) }
                            val canOpen = model.connected && !queue.loading && item.pending() && terminal != null
                            Card(Modifier.fillMaxWidth()) {
                                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    FlashEvidence(item)
                                    if (item.pending() && !queue.loading && terminal == null) {
                                        Text("The requesting terminal is unavailable. Refresh requests to check again.")
                                    }
                                    Action("Observe ${request.flashTarget()}", canOpen) {
                                        if (terminal != null && item.pending() && model.canObserve(terminal)) {
                                            shown = false
                                            model.open(terminal)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun FlashEvidence(item: FlashRequest) {
    val request = item.row
    val date = remember { DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT) }
    Text(request.flashTarget(), style = MaterialTheme.typography.titleMedium)
    val state = when {
        !request.optBoolean("connected") -> "Disconnected"
        request.optString("state") == "pending" && !item.pending() -> "Expired"
        else -> request.optString("state").replaceFirstChar(Char::uppercaseChar)
    }
    val branch = (request.opt("branch") as? String)?.takeIf(String::isNotBlank)
    Text(listOfNotNull("Claude", request.optString("tool"), state, branch).joinToString(" · "))
    (request.opt("expiresAt") as? Number)?.let { expiry ->
        Text("Expires ${date.format(Date((expiry.toDouble() * 1000).toLong()))}")
    }
    SelectionContainer { Text(request.optString("action"), fontFamily = FontFamily.Monospace) }
}

private class FlashQueueState(private val model: CompanionModel) {
    var active = true
    var loading by mutableStateOf(false)
        private set
    var message by mutableStateOf("")
        private set
    var requests by mutableStateOf(emptyList<FlashRequest>())
        private set
    var terminals by mutableStateOf(emptyList<JSONObject>())
        private set

    fun refresh() {
        if (loading || !model.connected) return
        fun current() = active && model.connected
        fun fail(error: String) {
            if (current()) {
                loading = false
                message = error
            }
        }
        message = ""
        loading = true
        terminals = emptyList()
        model.call("flash:list", onError = ::fail, onNoReply = { fail("No reply for Flash Traffic.") },
            failureIsCurrent = ::current) list@{ result ->
            if (!current()) return@list
            val rows = result as? JSONArray
            if (rows == null) {
                fail("Could not read the permission requests.")
                return@list
            }
            val wallTime = System.currentTimeMillis()
            val elapsedTime = SystemClock.elapsedRealtime()
            requests = rows.flashRequests().sortedWith(compareByDescending<FlashRequest> { it.pending(wallTime, elapsedTime) }
                .thenByDescending { it.row.optDouble("createdAt", 0.0) })
            if (requests.none { it.pending(wallTime, elapsedTime) }) {
                loading = false
                return@list
            }
            model.call("inventory", onError = ::fail, onNoReply = { fail("Could not verify the requesting terminals.") },
                failureIsCurrent = ::current) { inventory ->
                if (current()) {
                    val reported = (inventory as? JSONObject)?.optJSONArray("sessions")
                    if (reported == null) fail("Could not verify the requesting terminals.")
                    else {
                        terminals = reported.rows().filter { row -> row.optBoolean("canAttach") && row.optBoolean("managed") &&
                            !row.optBoolean("stale") && row.optString("provider") == "claude" && row.optString("transport") != "chat" }
                        loading = false
                    }
                }
            }
        }
    }
}

@Composable
internal fun TerminalFlashTraffic(model: CompanionModel, session: JSONObject) {
    val handle = model.handle
    var requests by remember(handle) { mutableStateOf<List<FlashRequest>?>(null) }
    var loading by remember(handle) { mutableStateOf(false) }
    fun current() = handle.isNotEmpty() && model.handle == handle && model.connected
    Action("Flash Traffic", current() && !model.busy && !loading) {
        requests = null
        loading = true
        model.call("flash:list", failureIsCurrent = ::current, onError = { loading = false },
            onNoReply = { loading = false }) { rows ->
            if (current()) {
                loading = false
                requests = (rows as? JSONArray).flashRequests().filter { it.row.matchesFlash(session) && it.row.optString("state") == "pending" }
            }
        }
    }
    if (loading) Text("Refreshing permission requests…")
    if (requests?.isEmpty() == true) Text("No pending requests for this terminal.")
    requests.orEmpty().forEach { item ->
        val request = item.row
        FlashEvidence(item)
        if (!model.control) Text("Take control to respond.")
        val id = request.optString("id")
        val evidence = "${request.flashTarget()}\n\nClaude · ${request.optString("tool")}\n${request.optString("action")}"
        key(handle, id) {
            Row {
                for ((label, decision) in listOf("Deny" to "deny", "Approve once" to "allow")) {
                    val enabled = current() && model.control && !model.busy && model.supports("flash:decide") && item.pending()
                    Confirm(label, evidence, enabled) {
                        requests = null
                        if (current() && model.control && !model.busy && model.supports("flash:decide") && item.pending()) {
                            model.busy = true
                            val input = obj("hostId" to session.optString("hostId"), "name" to session.optString("id"),
                                "id" to id, "decision" to decision)
                            model.call("flash:decide", input, failureIsCurrent = ::current,
                                onNoReply = { if (current()) model.status = "Decision outcome unknown. Refresh Flash Traffic." }) {
                                if (current()) {
                                    model.busy = false
                                    model.status = "Decision submitted. Refresh Flash Traffic to verify."
                                }
                            }
                        } else model.status = "Permission request or terminal control changed. Refresh Flash Traffic."
                    }
                }
            }
        }
    }
}
