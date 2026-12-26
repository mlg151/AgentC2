package com.agentc2.companion

import android.text.format.Formatter
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONArray
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

private enum class HostPanel(val title: String) { Configuration("Hosts & presets"), Health("Host health") }

@Composable
internal fun HostTools(model: CompanionModel) {
    var shown by remember(model.address) { mutableStateOf<HostPanel?>(null) }
    HostPanel.entries.forEach { panel -> Action(panel.title) { shown = panel } }
    val panel = shown ?: return
    key(model.address, model.connected, panel) {
        val status = remember { HostReadings(model) }
        LaunchedEffect(status) { if (model.connected) status.refresh(panel) }
        DisposableEffect(status) { onDispose { status.active = false } }
        val settings = model.bootstrap.optJSONObject("settings")
        val configured = settings?.optJSONArray("hosts").rows().hostsBy("id")
        val inventory = model.inventory.optJSONArray("hosts").rows().hostsBy("id")
        val ids = if (panel == HostPanel.Health) configured.keys + inventory.keys + status.samples.keys else configured.keys
        val defaults = settings?.optJSONObject("roe")?.optJSONObject("hostDefaults")
        Dialog(onDismissRequest = { shown = null }, properties = DialogProperties(usePlatformDefaultWidth = false,
            dismissOnClickOutside = false)) {
            Surface(Modifier.fillMaxSize().safeDrawingPadding()) {
                Column(Modifier.padding(horizontal = 16.dp)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically) {
                        Text(panel.title, Modifier.weight(1f), style = MaterialTheme.typography.headlineSmall)
                        Action("Close") { shown = null }
                    }
                    if (panel == HostPanel.Configuration) Text("Edit hosts and presets on the desktop.")
                    Action(if (panel == HostPanel.Health) "Refresh readings" else "Refresh configuration",
                        model.connected && !status.loading) { status.refresh(panel) }
                    if (!model.connected) Text("Reconnect to refresh host information.")
                    else if (status.loading) Text("Reading host measurements…")
                    if (status.message.isNotBlank()) Text(status.message, color = MaterialTheme.colorScheme.primary)
                    LazyColumn(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(8.dp),
                        contentPadding = PaddingValues(vertical = 8.dp)) {
                        if (ids.isEmpty()) item { Text("No hosts reported.") }
                        items(ids.toList()) { id ->
                            val host = configured[id]
                            val roster = inventory[id]
                            val sample = status.samples[id]
                            val name = hostLabel(id, host, roster, sample)
                            val enabled = host?.optBoolean("enabled", true) != false
                            val connected = (roster?.opt("connected") as? Boolean) ?: (sample?.opt("connected") as? Boolean)
                            Card(Modifier.fillMaxWidth()) {
                                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    Text(name, style = MaterialTheme.typography.titleMedium)
                                    Text(when {
                                        !enabled -> "Disabled"
                                        !model.connected -> "Desktop disconnected"
                                        connected == true -> "Connected"
                                        connected == false -> "Unavailable"
                                        else -> "Connection status unavailable"
                                    })
                                    if (panel == HostPanel.Health) HostMeasurements(sample, enabled && model.connected)
                                    else if (host != null) ConfiguredHost(host, defaults?.optString(id).orEmpty())
                                }
                            }
                        }
                        if (panel == HostPanel.Configuration) {
                            item { Text("Launch presets", style = MaterialTheme.typography.titleMedium) }
                            val presets = settings?.optJSONArray("presets").rows()
                            if (presets.isEmpty()) item { Text("No presets available on this phone.") }
                            items(presets) { preset -> PresetSummary(preset, configured) }
                        }
                    }
                }
            }
        }
    }
}

private fun List<JSONObject>.hostsBy(field: String): Map<String, JSONObject> = mapNotNull { row ->
    val id = (row.opt(field) as? String)?.takeIf(String::isNotBlank) ?: return@mapNotNull null
    id to row
}.toMap()

private fun hostLabel(id: String, vararg sources: JSONObject?): String {
    val name = sources.firstNotNullOfOrNull { (it?.opt("name") as? String)?.takeIf(String::isNotBlank) } ?: id
    return if (id == name) name else "$name ($id)"
}

private fun permissionLabel(value: String): String? = when (value) {
    "gated" -> "Gated"
    "full" -> "Full permissions"
    "provider-default" -> "Provider default"
    else -> null
}

@Composable
private fun ConfiguredHost(host: JSONObject, profile: String) {
    if (host.optString("kind") == "local") Text("Local desktop")
    else {
        val target = host.optString("target")
        val port = host.optInt("port")
        if (target.isNotBlank()) Text(if (port in 1..65535) "$target · port $port" else target)
    }
    permissionLabel(profile)?.let { Text("Default permissions · $it") }
}

@Composable
private fun PresetSummary(preset: JSONObject, hosts: Map<String, JSONObject>) {
    val hostId = (preset.opt("hostId") as? String).orEmpty()
    val scope = if (hostId.isBlank()) "Host selected at launch" else hostLabel(hostId, hosts[hostId])
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(preset.optString("name", preset.optString("id")), style = MaterialTheme.typography.titleSmall)
            Text("${preset.optString("provider")} · $scope")
            val cwd = preset.optString("cwd")
            if (cwd.isNotBlank()) Text("Working directory · $cwd")
            permissionLabel(preset.optString("roeProfile"))?.let { Text("Preset permissions · $it") }
            if (preset.optBoolean("requiresTerminal")) Text("Terminal required")
            if (preset.optBoolean("attentionHooks")) Text("Attention hooks enabled")
        }
    }
}

@Composable
private fun HostMeasurements(sample: JSONObject?, available: Boolean) {
    if (!available) return
    val error = sample?.optString("error").orEmpty()
    if (sample == null || !sample.optBoolean("connected")) {
        Text(error.ifBlank { "Resource measurements unavailable" })
        return
    }
    val context = LocalContext.current
    fun size(value: Any?) = (value as? Number)?.toLong()?.takeIf { it >= 0 }?.let {
        Formatter.formatShortFileSize(context, it)
    }
    fun memory(value: JSONObject): String? {
        val used = size(value.opt("memoryUsed")) ?: return null
        val total = size(value.opt("memoryTotal")) ?: return null
        return "$used of $total used"
    }
    val cpu = sample.optDouble("cpuPercent")
    if (cpu in 0.0..100.0) Text("CPU · ${"%.1f".format(cpu)}%")
    memory(sample)?.let { Text("Memory · $it") }
    sample.optJSONArray("disks").rows().forEach { disk ->
        val free = size(disk.opt("free"))
        val capacity = size(disk.opt("total"))
        if (free != null && capacity != null) Text("Storage ${disk.optString("path")} · $free of $capacity free")
    }
    val latency = sample.optDouble("sshRoundTripMs")
    if (latency.isFinite() && latency >= 0) Text("SSH round trip · ${"%.1f".format(latency)} ms")
    val channels = sample.optInt("activeChannels", -1)
    if (channels >= 0) Text("Active channels · $channels")
    sample.optJSONObject("gpu")?.optJSONArray("devices").rows().forEach { device ->
        memory(device)?.let { Text("GPU ${device.optString("name")} · $it") }
    }
    val sampledAt = sample.optLong("sampledAt")
    if (sampledAt > 0) Text("Sampled ${DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(sampledAt))}")
    if (error.isNotBlank()) Text(error)
}

private class HostReadings(private val model: CompanionModel) {
    var active = true
    var loading by mutableStateOf(false)
        private set
    var message by mutableStateOf("")
        private set
    var samples by mutableStateOf(emptyMap<String, JSONObject>())
        private set

    fun refresh(panel: HostPanel) {
        if (!active || !model.connected || loading) return
        model.refresh()
        if (panel != HostPanel.Health) return
        fun current() = active && model.connected
        fun fail(error: String) {
            if (current()) {
                loading = false
                message = error
            }
        }
        loading = true
        message = ""
        samples = emptyMap()
        model.call("health", onError = ::fail, failureIsCurrent = ::current,
            onNoReply = { fail("No reply for the host readings.") }) { result ->
            if (current()) {
                if (result is JSONArray) {
                    samples = result.rows().hostsBy("hostId")
                    loading = false
                } else fail("Could not read the host measurements.")
            }
        }
    }
}
