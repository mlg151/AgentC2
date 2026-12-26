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
import org.json.JSONArray
import org.json.JSONObject
import java.text.DateFormat
import java.time.Instant
import java.time.format.DateTimeParseException
import java.util.Date

private val retryStatuses = setOf("uncertain", "unknown", "failed")

private fun JSONObject.retryBlocked() = optBoolean("retryBlocked") && optString("status") in retryStatuses

private fun JSONObject.launchIdentity() = (opt("launchId") as? String)?.takeIf(String::isNotBlank)

@Composable
internal fun ScheduledRuns(model: CompanionModel) {
    if (!model.supports("scheduled:runs")) {
        Text("Scheduled jobs · available on desktop")
        return
    }
    var shown by remember(model.address) { mutableStateOf(false) }
    Action("Scheduled jobs", model.connected) { shown = true }
    if (!shown) return
    key(model.address, model.connected) {
        val history = remember { ScheduledHistory(model) }
        DisposableEffect(history) { onDispose { history.active = false } }
        LaunchedEffect(history) { if (model.connected) history.read() }
        val hosts = model.bootstrap.optJSONObject("settings")?.optJSONArray("hosts").rows().associate {
            it.optString("id") to it.optString("name")
        }
        val terminals = model.sessions.filter { it.optBoolean("canAttach") && model.canObserve(it) }
            .groupBy { it.optString("key") }
        val enabled = model.connected && !history.busy
        Dialog(onDismissRequest = { shown = false }, properties = DialogProperties(usePlatformDefaultWidth = false,
            dismissOnClickOutside = false)) {
            Surface(Modifier.fillMaxSize().safeDrawingPadding()) {
                Column(Modifier.padding(horizontal = 16.dp)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically) {
                        Text("Scheduled jobs", Modifier.weight(1f), style = MaterialTheme.typography.headlineSmall)
                        Action("Close") { shown = false }
                    }
                    Text("Edit schedules on the desktop.")
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        Action("Refresh history", enabled) { history.read() }
                        if (model.supports("scheduled:reconcile")) {
                            Action("Reconcile history", enabled) { history.reconcile() }
                        }
                    }
                    if (!model.connected) Text("Reconnect to read scheduled run history.")
                    else if (history.busy) Text("Checking scheduled runs…")
                    else if (history.message.isNotBlank()) Text(history.message, color = MaterialTheme.colorScheme.primary)
                    else if (history.verified && history.runs.isEmpty()) Text("No scheduled runs yet.")
                    LazyColumn(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp),
                        contentPadding = PaddingValues(vertical = 8.dp)) {
                        items(history.runs) { run ->
                            val hostId = run.optString("hostId")
                            val name = hosts[hostId].orEmpty().ifBlank { hostId }
                            val host = if (name == hostId) hostId else "$name ($hostId)"
                            val output = run.optString("sessionKey")
                            val session = terminals[output]?.singleOrNull()?.takeIf { it.optString("hostId") == hostId }
                            Card(Modifier.fillMaxWidth()) {
                                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    RunEvidence(run, host)
                                    if (session != null) Action("Open output · $hostId", enabled) {
                                        if (model.canObserve(session)) {
                                            shown = false
                                            model.open(session)
                                        }
                                    } else Text(if (run.isNull("sessionKey")) "No session output." else "Session output is unavailable on this phone.")
                                    if (run.optBoolean("retryRequested")) Text("Retry queued")
                                    else if (run.retryBlocked()) {
                                        val launch = run.launchIdentity()
                                        if (launch == null) Text("Original launch identity unavailable. Reconcile the history first.")
                                        else if (model.supports("scheduled:retry")) key(run) {
                                            val job = run.optString("jobName")
                                            Confirm("Request retry", "Queue a retry for $job on $host?\n\n" +
                                                "The desktop will use the original launch identity.\n$launch",
                                                enabled && history.verified) { history.retry(run) }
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
private fun RunEvidence(run: JSONObject, host: String) {
    val dates = remember { DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT) }
    val started = run.optString("startedAt")
    val time = remember(started) {
        try { dates.format(Date.from(Instant.parse(started))) } catch (_: DateTimeParseException) { started }
    }
    Text(run.optString("jobName"), style = MaterialTheme.typography.titleMedium)
    val status = run.optString("status").replaceFirstChar(Char::uppercaseChar)
    Text("$host · ${run.optString("provider")} · $status")
    Text("Started $time")
    val exit = (run.opt("exitCode") as? Number)?.let { "Exit code ${it.toInt()}" } ?: "Exit code unavailable"
    val duration = (run.opt("durationMs") as? Number)?.let { "${"%.1f".format(it.toDouble() / 1000)} s" }
        ?: "Duration unavailable"
    Text("$exit · $duration")
    val error = run.optString("error")
    if (error.isNotBlank()) SelectionContainer { Text(error) }
}

private class ScheduledHistory(private val model: CompanionModel) {
    var active = true
    var runs by mutableStateOf(emptyList<JSONObject>())
        private set
    var busy by mutableStateOf(false)
        private set
    var verified by mutableStateOf(false)
        private set
    var message by mutableStateOf("")
        private set

    fun read() = load("scheduled:runs")

    fun reconcile() = load("scheduled:reconcile")

    fun retry(run: JSONObject) {
        if (!verified || runs.none { it === run } || !run.retryBlocked() || run.launchIdentity() == null ||
            run.optBoolean("retryRequested")) return
        load("scheduled:retry", run.getString("id"))
    }

    private fun load(method: String, vararg args: String) {
        if (!active || busy || !model.connected || !model.supports(method)) return
        fun current() = active && model.connected
        fun fail(error: String) {
            if (current()) {
                busy = false
                message = error
            }
        }
        busy = true
        verified = false
        message = ""
        model.call(method, *args, onError = ::fail, failureIsCurrent = ::current,
            onNoReply = { fail("No reply. Refresh history to check the outcome.") }) { result ->
            if (current()) {
                val entries = result as? JSONArray
                if (entries == null) fail("Could not verify the scheduled runs. Refresh history.")
                else {
                    runs = entries.rows().filter { it.optString("id").isNotBlank() && it.optString("hostId").isNotBlank() }
                    busy = false
                    verified = true
                    if (method == "scheduled:reconcile") message = "Scheduled history reconciled."
                }
            }
        }
    }
}
