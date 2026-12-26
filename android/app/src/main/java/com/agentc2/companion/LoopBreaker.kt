package com.agentc2.companion

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONObject

private val loopFaultId = Regex("[a-f0-9]{32}")
private val settledFaults = setOf("review", "failed", "interrupted")

private data class LoopFault(val row: JSONObject) {
    val id get() = row.optString("id")
    val sessionKey get() = row.optString("sessionKey")
    val status get() = row.optString("status")
    val summary get() = "${row.optString("label")} · ${row.optInt("count")} failures · $status"
    val evidence get() = row.optString("detail")
}

private fun Any?.loopFault(): LoopFault? {
    val row = this as? JSONObject ?: return null
    return LoopFault(row).takeIf { loopFaultId.matches(it.id) && it.sessionKey.isNotBlank() }
}

private fun JSONObject.faultTerminalLabel(): String {
    val hostId = optString("hostId")
    val name = optString("hostName", hostId).ifBlank { hostId }
    val host = if (name == hostId) hostId else "$name ($hostId)"
    return "$host / ${optString("id")}"
}

@Composable
internal fun FaultQueue(model: CompanionModel) {
    val reported = model.inventory.optJSONArray("faults")
    if (!model.supports("loop:review") && reported == null) {
        Text("Faults · available on desktop")
        return
    }
    var shown by remember(model.address) { mutableStateOf(false) }
    Action("Faults", model.connected) {
        shown = true
        model.refresh()
    }
    if (!shown) return
    val faults = reported.rows().mapNotNull { it.loopFault() }
    val terminals = model.sessions.filter { row -> row.optBoolean("canAttach") && row.optBoolean("managed") &&
        row.optString("provider") == "claude" && row.optString("transport") != "chat" && model.canObserve(row) }
        .groupBy { it.optString("key") }
    Dialog(onDismissRequest = { shown = false }, properties = DialogProperties(usePlatformDefaultWidth = false,
        dismissOnClickOutside = false)) {
        Surface(Modifier.fillMaxSize().safeDrawingPadding()) {
            Column(Modifier.padding(horizontal = 16.dp)) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically) {
                    Text("Loop Breaker faults", Modifier.weight(1f), style = MaterialTheme.typography.headlineSmall)
                    Action("Close") { shown = false }
                }
                Action("Refresh faults", model.connected) { model.refresh() }
                if (!model.connected) Text("Reconnect to refresh terminal faults.")
                else if (faults.isEmpty()) Text("No current confirmed faults.")
                LazyColumn(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp),
                    contentPadding = PaddingValues(vertical = 8.dp)) {
                    items(faults) { fault ->
                        val row = terminals[fault.sessionKey]?.singleOrNull()
                        val target = row?.faultTerminalLabel() ?: fault.sessionKey
                        Card(Modifier.fillMaxWidth()) {
                            Column(Modifier.padding(12.dp)) {
                                Text(target, style = MaterialTheme.typography.titleMedium)
                                FaultEvidence(fault)
                                if (row == null) Text("The terminal for this fault is unavailable.")
                                Action("Observe $target", row != null) {
                                    if (row != null && model.canObserve(row)) {
                                        shown = false
                                        model.open(row)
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
private fun FaultEvidence(fault: LoopFault) {
    Text(fault.summary)
    SelectionContainer { Text(fault.evidence) }
    val outcome = fault.row.optString("result")
    if (outcome.isNotBlank()) Text(outcome)
}

@Composable
internal fun TerminalLoopBreaker(model: CompanionModel, session: JSONObject) {
    val handle = model.handle
    val sessionKey = session.optString("key")
    val name = session.optString("id")
    val host = session.optString("hostId")
    val target = session.faultTerminalLabel()
    var reviewed by remember(handle, sessionKey) { mutableStateOf<LoopFault?>(null) }
    var message by remember(handle, sessionKey) { mutableStateOf("") }
    fun current() = handle.isNotBlank() && model.handle == handle && model.current == sessionKey && model.connected
    fun ready(method: String) = current() && model.control && !model.busy && model.supports(method)
    fun submit(method: String, fault: LoopFault? = null) {
        if (!ready(method) || (fault != null && reviewed !== fault)) return
        reviewed = null
        message = ""
        model.busy = true
        val args = if (fault == null) arrayOf(name, host) else arrayOf(name, host, fault.id)
        model.call(method, *args, failureIsCurrent = ::current,
            onNoReply = { if (current()) message = "Outcome unknown. Review the current fault before acting again." }) { result ->
            if (current()) {
                model.busy = false
                val returned = result.loopFault()
                val empty = result == null || result == JSONObject.NULL
                when {
                    method == "loop:reset" && empty -> message = "Fault reset."
                    method == "loop:review" && empty -> message = "No current confirmed fault for this terminal."
                    returned == null || returned.sessionKey != sessionKey || (fault != null && returned.id != fault.id) ->
                        message = "Could not verify this terminal's fault. Review it again."
                    else -> reviewed = returned
                }
                model.refresh()
            }
        }
    }

    Text("Loop Breaker", style = MaterialTheme.typography.titleMedium)
    if (!model.control) Text("Take control to review this fault.")
    Confirm("Review current fault", "Review the latest verified Claude hook evidence for $target.\n\n" +
        "The desktop applies the configured auto-interrupt policy when it finds a new fault.", ready("loop:review")) {
        submit("loop:review")
    }
    if (message.isNotBlank()) Text(message, color = MaterialTheme.colorScheme.primary)
    reviewed?.let { fault ->
        FaultEvidence(fault)
        key(fault) {
            val scope = "$target\n\n${fault.summary}\n${fault.evidence}"
            if (model.supports("loop:interrupt")) {
                Confirm("Interrupt reviewed pane", "Send one Ctrl+C to the reviewed Claude pane?\n\n$scope",
                    ready("loop:interrupt") && fault.status in setOf("review", "failed")) {
                    submit("loop:interrupt", fault)
                }
            }
            if (model.supports("loop:reset")) {
                Confirm("Reset reviewed fault", "Clear the fault and its failure streak?\n\n$scope",
                    ready("loop:reset") && fault.status in settledFaults) { submit("loop:reset", fault) }
            }
        }
    }
}
