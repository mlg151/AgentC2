package com.agentc2.companion

import android.Manifest
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.util.Base64
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.viewModels
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import kotlinx.coroutines.*
import org.json.JSONArray
import org.json.JSONObject

class MainActivity : ComponentActivity() {
    private val model by viewModels<CompanionModel>()
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) model.route(intent)
        setContent {
            MaterialTheme(colorScheme = darkColorScheme(primary = Color(0xff67dfd0), background = Color(0xff09121c))) {
                Surface(Modifier.fillMaxSize().safeDrawingPadding().imePadding()) { Companion(model) }
            }
        }
    }
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        model.route(intent)
    }
    override fun onStart() {
        super.onStart()
        model.enterForeground()
    }

    override fun onStop() {
        model.leaveForeground()
        super.onStop()
    }

    override fun onResume() {
        super.onResume()
        model.refreshMonitoring()
        if (model.connected) model.refresh()
    }
}

@Composable
internal fun Action(label: String, enabled: Boolean = true, click: () -> Unit) {
    OutlinedButton(onClick = click, enabled = enabled, modifier = Modifier.heightIn(min = 48.dp)) { Text(label) }
}

@Composable
internal fun <T> ActionStrip(items: List<T>, label: (T) -> String, enabled: Boolean = true, select: (T) -> Unit) {
    Row(Modifier.horizontalScroll(rememberScrollState())) {
        items.forEach { item -> Action(label(item), enabled) { select(item) } }
    }
}

@Composable
internal fun Confirm(label: String, message: String, enabled: Boolean = true, submit: () -> Unit) {
    var shown by remember(message) { mutableStateOf(false) }
    Action(label, enabled) { shown = true }
    if (shown) AlertDialog(onDismissRequest = { shown = false }, title = { Text(label) },
        text = { SelectionContainer { Text(message, Modifier.verticalScroll(rememberScrollState())) } },
        dismissButton = { Action("Cancel") { shown = false } },
        confirmButton = { Button(enabled = enabled, onClick = { shown = false; submit() }) { Text("Confirm") } })
}

@Composable
internal fun Field(label: String, value: String, update: (String) -> Unit) {
    OutlinedTextField(value, update, label = { Text(label) }, modifier = Modifier.fillMaxWidth(), maxLines = 4)
}

@Composable
internal fun ChoiceMenu(label: String, value: String, choices: Map<String, String>, enabled: Boolean,
    select: (String) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        Action("$label · ${choices[value] ?: "Choose"}", enabled && choices.isNotEmpty()) { open = true }
        DropdownMenu(open, { open = false }) {
            choices.forEach { (id, name) ->
                DropdownMenuItem(text = { Text(name) }, onClick = {
                    open = false
                    select(id)
                }, enabled = enabled)
            }
        }
    }
}

@Composable
private fun Companion(m: CompanionModel) {
    val holder = rememberSaveableStateHolder()
    Column(Modifier.fillMaxSize().padding(horizontal = 12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        if (m.status.isNotEmpty()) Text(m.status, color = MaterialTheme.colorScheme.primary, maxLines = 3)
        if (!m.paired) {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("AgentC2", style = MaterialTheme.typography.headlineMedium)
                Text("In Remote access on your desktop, choose Pair device. Paste the invitation here while connected to Tailscale.")
                Field("Desktop address or pairing link", m.address) { m.address = it }
                Button(onClick = { m.connect() }, modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) { Text("Connect") }
                m.keys.prefs.getStringSet("origins", null).orEmpty().forEach { Action(it) { m.address = it } }
            }
            return@Column
        }
        val selected = m.selected
        if (selected != null) {
            BackHandler { m.detach() }
            holder.SaveableStateProvider("session." + m.draftKey) { Session(m, selected) }
            return@Column
        }
        LaunchedEffect(m.connected) {
            while (m.connected) {
                delay(12000)
                m.refreshRoster()
            }
        }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text(m.tab, style = MaterialTheme.typography.headlineSmall)
            Action("Refresh", m.connected) { m.refresh() }
        }
        holder.SaveableStateProvider(m.address + "/" + m.tab) {
            val scroll = rememberScrollState()
            LaunchedEffect(m.alert, m.review) {
                if (m.tab == "CENTCOM" && (m.checkingReviewAlert || m.review.isNotEmpty())) scroll.scrollTo(0)
            }
            Column(Modifier.weight(1f).fillMaxWidth().verticalScroll(scroll),
                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                when (m.tab) {
                    "Sessions" -> Roster(m)
                    "Attention" -> Inbox(m)
                    "CENTCOM" -> Commander(m)
                    else -> Tools(m)
                }
            }
        }
        NavigationBar {
            listOf("Sessions", "Attention", "CENTCOM", "Tools").forEachIndexed { index, name ->
                val count = when (index) { 1 -> m.inbox.size; 2 -> m.pending.size + m.proposals.size; else -> 0 }
                NavigationBarItem(m.tab == name, { m.tab = name }, icon = {
                    Text(if (count > 0) count.toString() else listOf("▤", "◇", "◎", "⚙")[index])
                }, label = { Text(name, fontSize = 11.sp) })
            }
        }
    }
}

@Composable
private fun Roster(m: CompanionModel) {
    Field("Search sessions, hosts or projects", m.query) { m.query = it }
    var launch by rememberSaveable { mutableStateOf(false) }
    var cleanupTarget by remember(m.address) { mutableStateOf<JSONObject?>(null) }
    cleanupTarget?.let { target -> HistoryCleanupDialog(m, target) { cleanupTarget = null } }
    Row {
        Action(if (m.pins) "All sessions" else "Pinned only") { m.pins = !m.pins }
        Action("New session") { launch = !launch }
    }
    m.launchReview?.let { launchId ->
        key(launchId) {
            if (!m.launchBusy) Text("Check the session roster for the previous launch before starting another.")
            Confirm("Clear launch review", "Confirm that you reviewed the roster and the previous launch outcome.",
                m.connected && !m.launchBusy) { m.clearLaunchReview(launchId) }
        }
    }
    if (launch) Launch(m)
    val metadata = m.bootstrap.optJSONObject("metadata")
    val sessions = m.sessions.filter { row ->
        val tags = metadata?.optJSONObject(row.optString("key"))
        (!m.pins || tags?.optBoolean("pinned") == true) &&
            (listOf("title", "id", "provider", "hostName", "hostId", "cwd").any { row.optString(it).contains(m.query, true) }
                || tags?.optString("project")?.contains(m.query, true) == true)
    }
    if (sessions.isEmpty()) Text(if (m.pins || m.query.isNotEmpty()) "No matches. Clear the filters to see all sessions." else "No live sessions.")
    sessions.forEach { row ->
        val sessionKey = row.optString("key")
        val pinned = metadata?.optJSONObject(sessionKey)?.optBoolean("pinned") == true
        key(sessionKey) {
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(12.dp)) {
                    Text(row.optString("title", sessionKey), style = MaterialTheme.typography.titleMedium)
                    Text(listOf("hostName", "provider", "state").joinToString(" · ") { row.optString(it) })
                    Text(row.optString("cwd"), maxLines = 2)
                    Row {
                        Action("Open", m.canObserve(row)) { m.open(row) }
                        Action(if (pinned) "Unpin" else "Pin") { m.call("session:pin", sessionKey, !pinned) { m.refresh() } }
                    }
                    if (row.optBoolean("canResume")) Launch(m, row)
                    if (m.supportsHistoryCleanup() && isSavedHistory(row)) {
                        Action("Clean up this history", m.connected) { cleanupTarget = row }
                    }
                }
            }
        }
    }
}

private val launchProviders = listOf("terminal", "codex", "claude", "antigravity", "opencode")

private class LaunchOptions(settings: JSONObject?, row: JSONObject?, selectedHost: String, preset: String,
    profileOverride: String) {
    val hosts = settings?.optJSONArray("hosts").rows().filter { it.optBoolean("enabled", true) }
    val host = row?.optString("hostId") ?: selectedHost.ifEmpty { hosts.firstOrNull()?.optString("id").orEmpty() }
    val hostRecord = hosts.find { it.optString("id") == host }
    private val hostName = hostRecord?.optString("name").orEmpty().ifEmpty { host }
    val hostLabel = if (hostName == host) host else "$hostName ($host)"
    val profiles = listOf("gated", "provider-default", "full")
    val presets = settings?.optJSONArray("presets").rows().filter { item ->
        val route = item.optString("hostId")
        route.isBlank() || hosts.any { it.optString("id") == route }
    }
    val chosen = presets.find { it.optString("id") == preset }
    private val hostDefault = settings?.optJSONObject("roe")?.optJSONObject("hostDefaults")?.optString(host)
    val profile = listOf(profileOverride, row?.optString("roeProfile"), chosen?.optString("roeProfile"), hostDefault)
        .firstOrNull { it in profiles } ?: when {
        chosen == null -> "gated"
        chosen.optBoolean("fullPermissions", true) -> "full"
        else -> "provider-default"
    }
}

@Composable
private fun Launch(m: CompanionModel, row: JSONObject? = null) {
    var selectedHost by rememberSaveable { mutableStateOf("") }
    var selectedProvider by rememberSaveable { mutableStateOf("terminal") }
    val provider = row?.optString("provider") ?: selectedProvider
    var transport by rememberSaveable { mutableStateOf("terminal") }
    var cwd by rememberSaveable { mutableStateOf(row?.optString("cwd").orEmpty()) }
    var profileOverride by rememberSaveable { mutableStateOf("") }
    var model by rememberSaveable { mutableStateOf("") }
    var preset by rememberSaveable { mutableStateOf("") }
    var title by rememberSaveable { mutableStateOf(row?.optString("title").orEmpty()) }
    val options = LaunchOptions(m.bootstrap.optJSONObject("settings"), row, selectedHost, preset, profileOverride)
    val chosen = options.chosen
    fun clearPreset() {
        if (preset.isNotEmpty()) cwd = ""
        preset = ""
        profileOverride = ""
        transport = "terminal"
        model = ""
    }
    if (row == null) {
        ActionStrip(options.hosts, { it.optString("name") }) { item ->
            val target = item.optString("id")
            if (target != options.host) {
                selectedHost = target
                clearPreset()
                cwd = ""
            }
        }
        ActionStrip(launchProviders, { it }) { clearPreset(); selectedProvider = it }
        if (options.presets.isNotEmpty()) {
            ActionStrip(options.presets, { it.optString("name") }) { item ->
                clearPreset()
                preset = item.optString("id")
                item.optString("hostId").takeIf(String::isNotBlank)?.let { selectedHost = it }
                selectedProvider = item.optString("provider")
                cwd = item.optString("cwd")
            }
            if (chosen != null) Action("Clear preset") { clearPreset() }
        }
    }
    Field("Title", title) { title = it.take(100) }
    Field("Working directory", cwd) { cwd = it }
    val agent = provider != "terminal"
    val requiresTerminal = chosen?.optBoolean("requiresTerminal") == true
    val mode = when {
        !agent || requiresTerminal -> "terminal"
        row != null -> row.optString("transport", "terminal")
        else -> transport
    }
    val modelId = model.trim()
    if (agent) {
        ActionStrip(options.profiles, { it }) { profileOverride = it }
        if (row == null && !requiresTerminal && m.supports("chat:open")) {
            Action(if (mode == "chat") "Use terminal" else "Use chat") { transport = if (mode == "chat") "terminal" else "chat" }
        }
        if (mode == "chat") Field("Launch model (optional)", model) { model = it.take(200) }
    }
    val review = LaunchReview(row, chosen, options.host, options.hostLabel, provider, title, cwd, preset,
        options.profile, mode, modelId)
    ConfirmLaunch(m, review, options.hostRecord != null)
}

private class LaunchReview(
    val row: JSONObject?, val chosen: JSONObject?, val host: String, val hostLabel: String,
    val provider: String, val title: String, val cwd: String, val preset: String,
    val profile: String, val mode: String, val modelId: String
) {
    val agent = provider != "terminal"
    val resume = (row?.opt("providerSessionId") as? String)?.takeIf(String::isNotBlank)
    val effectiveDirectory = cwd.ifEmpty { chosen?.optString("cwd").orEmpty() }
    val input = obj("title" to title, "presetId" to preset.ifBlank { null }, "hostId" to host, "provider" to provider, "cwd" to cwd, "conversationId" to resume,
        "roeProfile" to if (agent) profile else null, "transport" to mode,
        "model" to modelId.takeIf { mode == "chat" && it.isNotEmpty() })
    private val permissions = when (profile) {
        "full" -> "Full permissions · Provider can act without confirmation"
        "provider-default" -> "Provider default permissions"
        else -> "Gated permissions"
    }
    private val interaction = if (mode == "chat") "Structured chat" else "Terminal"
    val summary = buildString {
        appendLine("$hostLabel · $provider · $interaction")
        appendLine("Working directory · ${effectiveDirectory.ifEmpty { "Host home directory" }}")
        if (agent) appendLine(permissions)
        if (title.isNotBlank()) appendLine("Title · $title")
        chosen?.let { appendLine("Preset · ${it.optString("name")}") }
        if (mode == "chat" && modelId.isNotEmpty()) appendLine("Model · $modelId")
        if (row != null) append("Conversation · ${row.optString("title", resume.orEmpty())}")
    }.trimEnd()
    val invalidDirectory = effectiveDirectory.isNotEmpty() && !effectiveDirectory.startsWith("/")
    val invalidModel = mode == "chat" && modelId.any { it.isWhitespace() || it.isISOControl() }
    val unavailableGated = agent && profile == "gated" &&
        (provider == "opencode" || (provider == "antigravity" && mode != "chat") || chosen?.optBoolean("gatedUnavailable") == true)
}

@Composable
private fun ConfirmLaunch(m: CompanionModel, review: LaunchReview, hostAvailable: Boolean) = with(review) {
    Text(summary)
    when {
        invalidDirectory -> Text("Enter an absolute working directory or leave it blank.")
        invalidModel -> Text("Use a model ID without spaces or control characters.")
        unavailableGated -> Text("This provider or preset cannot enforce gated permissions in this mode.")
        row != null && resume == null -> Text("The original provider conversation is unavailable.")
    }
    val canLaunch = m.connected && !m.busy && !m.launchBusy && m.launchReview == null &&
        hostAvailable && provider in launchProviders && (preset.isEmpty() || chosen != null) &&
        (row == null || (!row.optBoolean("stale") && resume != null)) &&
        (mode == "terminal" || (mode == "chat" && m.supports("chat:open"))) &&
        !invalidDirectory && !invalidModel && !unavailableGated
    key(input.toString()) {
        Confirm(if (row == null) "Start" else "Resume", summary, canLaunch) { m.startLaunch(input) }
    }
}

@Composable
private fun Inbox(m: CompanionModel) {
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        if (it) m.monitor(true) else m.status = "Notifications disabled. Your inbox still works."
    }
    if (m.monitoring) {
        Text("Last sync · " + m.keys.prefs.getString("sync." + m.address, "Connecting"))
        Action("Stop monitoring") { m.monitor(false) }
    } else if (m.supports("alerts:stream")) {
        Action("Enable live alerts") {
            if (Build.VERSION.SDK_INT >= 33) permission.launch(Manifest.permission.POST_NOTIFICATIONS) else m.monitor(true)
        }
    } else Text("This desktop does not offer live alerts.")
    val reviews = m.pending.size + m.proposals.size
    if (reviews > 0 && m.supports("centcom:state")) {
        Action("Open CENTCOM reviews · $reviews", m.connected) { m.openReviewQueue() }
    }
    if (m.inbox.isEmpty()) Text("No pending items.")
    m.inbox.forEach { item ->
        Text(item.optString("kind") + " · " + item.optString("confidence"))
        Text(item.optString("sessionKey") + " · " + item.optString("createdAt"))
        val row = m.attentionSession(item)
        Row {
            Action("Open", row != null) { m.open(row) }
            Action("Acknowledge") { m.call("acknowledge", item.optString("id")) { m.refresh() } }
        }
        HorizontalDivider()
    }
}

internal fun readAttachment(open: () -> java.io.InputStream?) = runCatching {
    open()?.use { input -> input.readBounded(750001) }
}.getOrNull()

internal fun CompanionModel.uploadPng(id: String, key: String, bytes: ByteArray?) {
    if (bytes == null || bytes.size > 750000 || !bytes.take(8).toByteArray().contentEquals(byteArrayOf(-119,80,78,71,13,10,26,10))) {
        status = "Choose a PNG up to 750 KB."
    } else if (id == handle && control) {
        call("image:upload", id, Base64.encodeToString(bytes, Base64.NO_WRAP)) { path ->
            if (path is String && id == handle && control) drafts[key] = drafts[key].orEmpty() + " '" + path.replace("'", "'\\''") + "'"
        }
    }
}

internal fun CompanionModel.canResize(viewport: IntSize) =
    control && connected && handle.isNotEmpty() && viewport != IntSize.Zero

@Composable
private fun Session(m: CompanionModel, row: JSONObject) {
    val key = m.draftKey
    val draft = m.drafts[key].orEmpty()
    val id = m.handle
    var extra by rememberSaveable { mutableStateOf(false) }
    var rename by rememberSaveable { mutableStateOf(row.optString("title")) }
    var model by rememberSaveable { mutableStateOf("") }
    var terminalViewport by remember { mutableStateOf(IntSize.Zero) }
    val terminalStyle = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 13.sp, lineHeight = 16.sp)
    val terminalText = rememberTextMeasurer()
    val cellWidth = terminalText.measure("M", style = terminalStyle).size.width.coerceAtLeast(1)
    val cellHeight = with(LocalDensity.current) { terminalStyle.lineHeight.roundToPx().coerceAtLeast(1) }
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val image = rememberLauncherForActivityResult(ActivityResultContracts.GetContent()) { uri ->
        if (uri != null) scope.launch {
            val bytes = withContext(Dispatchers.IO) { readAttachment { context.contentResolver.openInputStream(uri) } }
            m.uploadPng(id, key, bytes)
        }
    }
    Column(Modifier.fillMaxSize()) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text(row.optString("title") + "\n" + row.optString("hostName"), Modifier.weight(1f), maxLines = 2)
            Action("Detach") { m.detach() }
            Action("Tools") { extra = !extra }
        }
        if (extra) Column(Modifier.heightIn(max = 235.dp).verticalScroll(rememberScrollState())) {
            Field("Session title", rename) { rename = it }
            Row(Modifier.horizontalScroll(rememberScrollState())) {
                Action("Rename") { m.call("session:rename", m.current, rename) { m.refresh() } }
                if (!m.chat) {
                    Action("History") { m.call("terminal:history", id) { m.detail = (it as? JSONObject)?.optString("text").orEmpty() } }
                    Action("Resize", m.canResize(terminalViewport)) {
                        m.resizeTerminal(terminalViewport.width / cellWidth, terminalViewport.height / cellHeight)
                    }
                    Action("PNG", m.control && m.supports("image:upload")) { image.launch("image/png") }
                }
                Action("Interrupt", m.control) {
                    if (m.chat) m.submit("interrupt", JSONObject())
                    else m.call("interrupt", row.optString("id"), row.optString("hostId"))
                }
            }
            if (row.optBoolean("canStop")) {
                HorizontalDivider()
                if (m.stopNeedsRefresh) Action("Refresh session state") { m.refreshAfterStop() }
                else Action("Stop", m.canReviewStop) { m.reviewStop() }
            }
            if (m.chat) {
                Field("Model", model) { model = it }
                Action("Set model", m.control) { m.submit("model", obj("model" to model)) }
            }
            SessionTools(m, row)
            if (m.detail.isNotBlank()) SelectionContainer { Text(m.detail) }
        }
        val scroll = rememberScrollState()
        LaunchedEffect(m.transcript) { if (scroll.maxValue - scroll.value < 180) scroll.scrollTo(scroll.maxValue) }
        Box(Modifier.weight(1f).fillMaxWidth().onSizeChanged { terminalViewport = it }) {
            SelectionContainer(Modifier.fillMaxSize().verticalScroll(scroll)) {
                if (m.chat) Text(remember(m.transcript) { chatText(m.transcript) }) else Text(m.transcript, Modifier.horizontalScroll(rememberScrollState()),
                    style = terminalStyle, softWrap = false)
            }
        }
        if (id.isNotEmpty() && m.unresolved) {
            Action("Check command receipt", m.connected && !m.busy) { m.checkReceipt() }
            m.receiptToClear?.let { receipt ->
                key(receipt) {
                    Confirm(
                        "Clear uncertain receipt",
                        "Check the conversation and provider history first. The original action may already have run."
                    ) { m.clearUncertainReceipt(receipt) }
                }
            }
        }
        if (!m.control) {
            Text("Observer · " + if (id.isEmpty()) "Opening…" else "read only")
            Button(onClick = { m.take() }, enabled = m.connected && id.isNotEmpty(), modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) { Text("Take control") }
        } else {
            if (!m.chat && extra) Row(Modifier.horizontalScroll(rememberScrollState())) {
                mapOf("Esc" to "\u001b", "Tab" to "\t", "Ctrl+C" to "\u0003", "↑" to "\u001b[A", "↓" to "\u001b[B",
                    "←" to "\u001b[D", "→" to "\u001b[C", "Enter" to "\r").forEach { (name, bytes) ->
                    Action(name) { m.call("terminal:write", id, bytes) }
                }
            }
            m.requests.firstOrNull()?.let { request ->
                key(request.optString("requestId")) { ReviewRequest(m, request) }
            }
            Row(Modifier.fillMaxWidth()) {
                OutlinedTextField(draft, { m.drafts[key] = it }, Modifier.weight(1f), maxLines = 4, label = { Text("Message") })
                val steer = m.chat && m.turn.isNotEmpty()
                val canSend = if (m.chat) !m.busy && !m.unresolved else m.canSendTerminalDraft
                Action(if (steer) "Steer" else "Send", draft.isNotBlank() && canSend) {
                    if (m.chat) m.submit(if (steer) "steer" else "send", obj("text" to draft, "expectedTurnId" to m.turn.ifEmpty { null }))
                    else m.sendTerminalDraft()
                }
            }
        }
        m.stopReview?.let { review ->
            AlertDialog(onDismissRequest = m::cancelStop, title = { Text("Stop session?") },
                text = {
                    Text("Stop ${review.title} on ${review.hostName}? This ends the managed session and its running processes.",
                        Modifier.verticalScroll(rememberScrollState()))
                },
                dismissButton = {
                    val focus = remember { FocusRequester() }
                    val inputMode = LocalInputModeManager.current.inputMode
                    OutlinedButton(onClick = m::cancelStop, modifier = Modifier.heightIn(min = 48.dp).focusRequester(focus)) {
                        Text("Cancel")
                    }
                    LaunchedEffect(inputMode) { if (inputMode == InputMode.Keyboard) focus.requestFocus() }
                },
                confirmButton = {
                    Button(onClick = { m.confirmStop(review) }, enabled = m.canReviewStop,
                        modifier = Modifier.heightIn(min = 48.dp),
                        colors = ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error)) {
                        Text("Stop session")
                    }
                })
        }
    }
}

private fun CompanionModel.command(action: String, vararg args: Any) {
    if (!connected || busy) return
    busy = true
    call("centcom:$action", *args, onError = { refresh() }, onNoReply = ::refresh) {
        if (it is JSONObject) commander = it
        busy = false
        refresh()
    }
}

@Composable
private fun CommanderHeader(state: JSONObject, cfg: JSONObject?, section: String, select: (String) -> Unit) {
    val cost = if (state.optBoolean("costKnown")) "USD " + state.optDouble("costUsd") else "Cost unknown"
    Text(listOf(state.optString("status"), cfg?.optString("authority").orEmpty(), cost)
        .filter(String::isNotBlank).joinToString(" · "))
    listOf("Command Deck", "Directives", "Automations", "Configuration & ROE").chunked(2).forEach { pair ->
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            pair.forEach { name ->
                val size = Modifier.weight(1f).heightIn(min = 48.dp)
                val padding = PaddingValues(horizontal = 6.dp, vertical = 4.dp)
                if (section == name) Button({ select(name) }, size, contentPadding = padding) { Text(name) }
                else OutlinedButton({ select(name) }, size, contentPadding = padding) { Text(name) }
            }
        }
    }
}

@Composable
private fun Commander(m: CompanionModel) {
    if (!m.supports("centcom:state")) {
        Text("Live CENTCOM is unavailable on this desktop.")
        return
    }
    val state = m.commander
    val cfg = state.optJSONObject("config")
    val paused = state.optBoolean("paused")
    var section by rememberSaveable(m.review, m.reviewSection) { mutableStateOf(m.reviewSection) }
    var prompt by rememberSaveable { mutableStateOf("") }
    var configurationDraft by rememberSaveable(m.address) { mutableStateOf<String?>(null) }
    var configurationBaseline by rememberSaveable(m.address) { mutableStateOf<String?>(null) }
    if (m.checkingReviewAlert) {
        Text(if (m.checkingReviewSummary) "Checking current CENTCOM reviews…" else "Checking the current CENTCOM review…")
        return
    }
    fun clearConfigurationDraft() {
        configurationDraft = null
        configurationBaseline = null
    }
    CommanderHeader(state, cfg, section) { section = it }
    when (section) {
        "Command Deck" -> {
            (state.opt("error") as? String)?.takeIf(String::isNotBlank)?.let {
                Text(it, color = MaterialTheme.colorScheme.error)
            }
            (state.opt("lastMessage") as? String)?.takeIf(String::isNotBlank)?.let {
                SelectionContainer { Text(chatText(it)) }
            }
            Field("Commander message", prompt) { prompt = it }
            Action("Quick prompt · Fleet status") { prompt = "Summarize the current fleet and pending decisions." }
            val action = if (state.isNull("session")) "start" else "submit"
            Action(if (action == "start") "Initialize commander" else "Send", !m.busy && prompt.isNotBlank()) { m.command(action, prompt) }
            Row(Modifier.horizontalScroll(rememberScrollState())) {
                Action(if (paused) "Resume" else "Pause") { m.command("pause", !paused) }
                Action("Interrupt") { m.command("interrupt") }
                Confirm("Reset", "Stop and retire this commander?") { m.command("reset") }
            }
            CommanderOutcomes(state.optJSONObject("outcomes"))
        }
        "Configuration & ROE" -> {
            if (cfg == null) {
                Text("Waiting for commander configuration.")
            } else {
                val current = cfg.toString()
                val formatted = cfg.toString(2)
                val edit = configurationDraft ?: formatted
                val edited = configurationDraft != null
                fun baselineMatches() = configurationBaseline == current
                val conflict = edited && !baselineMatches()
                Field("Commander configuration", edit) {
                    if (it == formatted) clearConfigurationDraft()
                    else {
                        if (configurationDraft == null) configurationBaseline = current
                        configurationDraft = it
                    }
                }
                if (conflict) Text("Commander configuration changed on the desktop. Your draft is still here.",
                    color = MaterialTheme.colorScheme.error)
                if (edited) Confirm("Use desktop configuration", "Replace your draft with the current desktop configuration?", !m.busy) {
                    clearConfigurationDraft()
                }
                key(current, m.connected) {
                    Confirm("Save configuration", edit, edited && !conflict && m.connected && !m.busy) {
                        val origin = m.address
                        fun currentReview() = origin == m.address && m.connected && configurationDraft == edit &&
                            baselineMatches() && m.commander.optJSONObject("config")?.toString() == current
                        if (!currentReview()) return@Confirm
                        val proposed = runCatching { JSONObject(edit) }.getOrElse {
                            m.status = "Invalid configuration."
                            return@Confirm
                        }
                        m.busy = true
                        m.call("centcom:state") verify@{ result ->
                            if (!currentReview()) { m.busy = false; return@verify }
                            val stateRead = result as? JSONObject
                            val verified = stateRead?.optJSONObject("config")
                            if (verified == null) {
                                m.busy = false
                                m.status = "Could not verify the current commander configuration."
                                return@verify
                            }
                            m.commander = stateRead
                            if (verified.toString() != current) { m.busy = false; return@verify }
                            val reviewed = (stateRead.opt("configRevision") as? String)?.takeIf(String::isNotBlank)
                            val args = if (reviewed == null) arrayOf(proposed) else arrayOf(proposed, reviewed)
                            m.call("centcom:configure", *args, onError = { m.refresh() }) { saved ->
                                m.busy = false
                                if (saved is JSONObject && saved.optJSONObject("config") != null) {
                                    if (configurationDraft == edit) clearConfigurationDraft()
                                    m.commander = saved
                                } else m.status = "Could not verify the saved configuration. Refresh before saving again."
                                m.refresh()
                            }
                        }
                    }
                }
            }
        }
        else -> CommanderDecisions(m, section)
    }
}

@Composable
private fun CommanderDecisions(m: CompanionModel, section: String) {
    val state = m.commander
    val revision = state.optString("revision")
    val directives = section == "Directives"
    val canDecide = m.connected && !m.busy && revision.isNotEmpty()
    val list = state.optJSONArray(if (directives) "directives" else "automations").rows()
    if (list.isEmpty()) Text("No $section")
    list.sortedByDescending { m.openedFromNotification(it, section) }.forEach { record ->
        val id = record.optString("id")
        val evidence = record.toString(2)
        val stage = record.optString("state", record.optString("status"))
        val input = record.optJSONObject("params")?.optJSONObject("input")
        val targetKey = input?.optString("key").orEmpty()
        val title = record.optString(if (directives) "summary" else "title").ifBlank {
            record.optString("kind").ifBlank { "Review request" }
        }
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (m.openedFromNotification(record, section)) Text("Opened from notification")
                Text(stage, style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.primary)
                Text(title, style = MaterialTheme.typography.titleMedium)
                record.optString("rationale").takeIf(String::isNotBlank)?.let { Text(it) }
                if (targetKey.isNotBlank()) Text(targetKey)
                input?.optString("text")?.takeIf(String::isNotBlank)?.let {
                    SelectionContainer { Text(it, fontFamily = FontFamily.Monospace) }
                }
                var expanded by rememberSaveable(id, revision) { mutableStateOf(false) }
                Action(if (expanded) "Hide evidence" else "Review evidence") { expanded = !expanded }
                if (expanded) SelectionContainer { Text(evidence, fontFamily = FontFamily.Monospace) }
                if (stage in listOf("pending", "proposed")) {
                    val confirmation = listOf(title, targetKey, evidence).filter(String::isNotBlank).joinToString("\n\n")
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        val actions = if (directives) listOf("deny", "approve") else listOf("dismiss", "apply")
                        actions.forEach { action ->
                            key(revision, id, action) {
                                Confirm(action, confirmation, canDecide) {
                                    m.command(if (directives) "decide-directive" else "apply-automation", id, action, revision)
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if (directives && m.pending.size > 1) {
        val ids = JSONArray(m.pending.map { it.optString("id") })
        listOf("approve", "deny").forEach { decision ->
            key(revision, decision) {
                Confirm("$decision reviewed set", JSONArray(m.pending).toString(2), canDecide) {
                    m.command("decide-all-directives", decision, ids, revision)
                }
            }
        }
    }
}

@Composable
private fun CommanderOutcomes(page: JSONObject?) {
    val entries = page?.optJSONArray("entries")?.rows() ?: return
    Text("Recent outcomes", style = MaterialTheme.typography.titleMedium)
    if (entries.isEmpty()) Text("No recorded outcomes.")
    entries.asReversed().forEach { entry ->
        val status = entry.optString("status", "Unknown").replaceFirstChar(Char::uppercaseChar)
        val collection = entry.optString("collection")
        val message = (entry.opt("message") as? String)
            ?: (entry.optJSONObject("record")?.opt("summary") as? String)
            ?: (entry.optJSONObject("result")?.opt("message") as? String)
        Card(Modifier.fillMaxWidth()) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(listOf(status, collection).filter(String::isNotBlank).joinToString(" · "),
                    style = MaterialTheme.typography.titleSmall)
                (entry.opt("kind") as? String)?.let { Text(it) }
                message?.takeIf(String::isNotBlank)?.let { SelectionContainer { Text(it) } }
                val reference = listOfNotNull(entry.opt("serverId") as? String, entry.opt("recordedAt") as? String)
                    .filter(String::isNotBlank).joinToString(" · ")
                if (reference.isNotBlank()) SelectionContainer {
                    Text(reference, style = MaterialTheme.typography.bodySmall)
                }
            }
        }
    }
    if (page.optBoolean("hasMore")) Text("More outcomes are available on the desktop.")
    if (page.optBoolean("truncated")) Text("Earlier outcomes are no longer retained.")
}

@Composable
private fun Tools(m: CompanionModel) {
    Text(m.address)
    HostTools(m)
    Overwatch(m)
    HistorySearch(m)
    FaultQueue(m)
    HistoryCleanupAction(m)
    OpOrders(m)
    FlashQueue(m)
    ScheduledRuns(m)
    if (m.supports("specops:list")) Action("SPECOPS", m.connected) {
        m.call("specops:list") { m.detail = if (it is JSONObject) it.toString(2) else it.toString() }
    } else Text("SPECOPS · available on desktop")
    Exercises(m)
    if (m.detail.isNotBlank()) SelectionContainer { Text(m.detail) }
    Confirm("Forget this device", "Revoke this phone on " + m.address + "?") { m.logout() }
}

@Composable
private fun HistorySearch(m: CompanionModel) {
    if (!m.supports("terminal:search")) {
        Text("History search · available on desktop")
        return
    }
    val origin = m.address
    val connected = m.connected
    val terminals = m.sessions.filter { row ->
        row.optString("transport") == "terminal" && row.optBoolean("canAttach") &&
            !row.optBoolean("stale") && row.optString("key").isNotBlank()
    }.distinctBy { it.optString("key") }.take(200).associateBy { it.optString("key") }
    val keys = terminals.keys.toList()
    val targets = terminals.mapValues { (_, row) -> row.optString("terminalGeneration") }
    var query by rememberSaveable(origin) { mutableStateOf("") }
    var response by remember(origin, connected, targets) { mutableStateOf<JSONObject?>(null) }
    var error by remember(origin, connected, targets) { mutableStateOf("") }
    var searching by remember(origin, connected, targets) { mutableStateOf(false) }
    var revision by remember(origin, connected, targets) { mutableIntStateOf(0) }
    Field("Search retained history", query) {
        query = it
        revision++
        response = null
        error = ""
        searching = false
    }
    Action(if (searching) "Searching…" else "Search",
        connected && !searching && keys.isNotEmpty() && query.trim().length in 3..200) {
        val submitted = ++revision
        response = null
        error = ""
        searching = true
        fun fail(message: String) {
            if (submitted == revision) {
                error = message
                searching = false
            }
        }
        m.call("terminal:search", query.trim(), JSONArray(keys), onError = ::fail,
            onNoReply = { fail("No reply for history search.") }) { result ->
            if (submitted == revision) {
                response = result as? JSONObject
                if (response == null) error = "Could not read history search results."
                searching = false
            }
        }
    }
    if (error.isNotEmpty()) Text(error)
    response?.let { result ->
        val matches = result.optJSONArray("matches").rows().filter { match ->
            targets[match.optString("key")] == match.optString("terminalGeneration")
        }
        val searched = result.optInt("searched")
        val matchLabel = if (matches.size == 1) "1 match" else "${matches.size} matches"
        val searchLabel = if (searched == 1) "1 terminal searched" else "$searched terminals searched"
        Text("$matchLabel · $searchLabel")
        if (result.optBoolean("truncated")) Text("Results are limited.")
        if ((result.optJSONArray("errors")?.length() ?: 0) > 0) {
            Text("Some terminal histories were unavailable.")
        }
        matches.forEach { match ->
            val row = terminals.getValue(match.optString("key"))
            val title = row.optString("title", row.optString("id"))
            val host = row.optString("hostName", row.optString("hostId"))
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text("$title · $host · line ${match.optInt("line")}", style = MaterialTheme.typography.titleSmall)
                    SelectionContainer { Text(match.optString("excerpt"), fontFamily = FontFamily.Monospace) }
                    OutlinedButton(onClick = { m.open(row) }, enabled = connected,
                        modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "Observe $title on $host" }) {
                        Text("Observe")
                    }
                }
            }
        }
    }
}

@Composable
private fun Overwatch(m: CompanionModel) {
    if (!m.supports("terminal:previews")) {
        Text("Overwatch · available on desktop")
        return
    }
    val origin = m.address
    var expanded by rememberSaveable(origin) { mutableStateOf(false) }
    Action(if (expanded) "Close Overwatch" else "Overwatch") { expanded = !expanded }
    if (!expanded) return

    val pages = m.sessions.filter { row ->
        row.optString("state") == "live" && row.optString("transport") == "terminal" &&
            !row.optBoolean("stale") && row.optString("key").isNotBlank()
    }.distinctBy { it.optString("key") }.chunked(12)
    if (pages.isEmpty()) {
        Text("No live terminals to preview.")
        return
    }
    var page by rememberSaveable(origin) { mutableIntStateOf(0) }
    var refresh by remember(origin) { mutableIntStateOf(0) }
    val current = page.coerceIn(pages.indices)
    val rows = pages[current]
    val targets = rows.map { it.optString("key") to it.optString("terminalGeneration") }
    val connected = m.connected
    var snapshots by remember(origin, targets, refresh, connected) { mutableStateOf<Map<String, JSONObject>?>(null) }
    var error by remember(origin, targets, refresh, connected) { mutableStateOf("") }
    LaunchedEffect(origin, targets, refresh, connected) {
        if (connected) m.call("terminal:previews", JSONArray(targets.map { it.first }),
            onError = { error = it }, onNoReply = { error = "No reply for terminal snapshots." }) { result ->
            snapshots = (result as? JSONArray).rows().associateBy { it.optString("key") }
        }
    }

    Action("Refresh snapshots", connected) { refresh++ }
    if (pages.size > 1) Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Action("Previous", current > 0) { page = current - 1 }
        Action("Next", current < pages.lastIndex) { page = current + 1 }
    }
    when {
        error.isNotEmpty() -> Text(error)
        !connected -> Text("Reconnect to refresh snapshots.")
        snapshots == null -> Text("Capturing terminal snapshots…")
    }
    rows.forEach { row ->
        val key = row.optString("key")
        val snapshot = snapshots?.get(key)?.takeIf { it.optString("terminalGeneration") == row.optString("terminalGeneration") }
        val title = row.optString("title", row.optString("id"))
        val host = row.optString("hostName", row.optString("hostId"))
        key(key) {
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(title, style = MaterialTheme.typography.titleMedium)
                    Text(host)
                    if (snapshots != null) {
                        if (snapshot == null || snapshot.optBoolean("error")) Text("Snapshot unavailable")
                        else SelectionContainer {
                            Text(snapshot.optString("text"), fontFamily = FontFamily.Monospace,
                                maxLines = 8, overflow = TextOverflow.Ellipsis)
                        }
                    }
                    OutlinedButton(onClick = { m.open(row) }, enabled = connected && row.optBoolean("canAttach", true),
                        modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "Observe $title on $host" }) {
                        Text("Observe")
                    }
                }
            }
        }
    }
}

@Composable
private fun Exercises(m: CompanionModel) {
    val hosts = m.bootstrap.optJSONObject("settings")?.optJSONArray("hosts").rows().filter { host ->
        host.optBoolean("enabled", true) && host.optString("id").isNotBlank() && when (host.optString("kind")) {
            "local" -> m.supports("exercise:local")
            "ssh" -> m.supports("exercise:ssh")
            else -> false
        }
    }
    if (!m.supports("exercise:tool") || hosts.isEmpty()) {
        Text("Exercises · available on desktop")
        return
    }
    var expanded by rememberSaveable(m.address) { mutableStateOf(false) }
    var revision by remember(m.address) { mutableIntStateOf(0) }
    var response by remember(m.address) { mutableStateOf<Pair<String, List<JSONObject>>?>(null) }
    Action("Exercises") {
        expanded = !expanded
        revision++
        response = null
    }
    if (!expanded) return
    Text("Choose an exercise host")
    Row(Modifier.horizontalScroll(rememberScrollState())) {
        hosts.forEach { host ->
            val id = host.optString("id")
            Action(host.optString("name", id), m.connected) {
                val request = ++revision
                response = null
                m.call("exercise:tool", id, "list", JSONObject()) { result ->
                    if (request == revision && result is JSONObject) {
                        response = id to result.optJSONArray("records").rows()
                    }
                }
            }
        }
    }
    response?.let { (id, records) ->
        if (hosts.none { it.optString("id") == id }) return@let
        if (records.isEmpty()) Text("No exercises on this host.")
        records.forEach { exercise ->
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(12.dp)) {
                    Text(exercise.optString("title", "Joint exercise"), style = MaterialTheme.typography.titleMedium)
                    Text(exercise.optString("state"))
                }
            }
        }
    }
}

// InputStream.readNBytes is unavailable on older supported Android releases.
internal fun java.io.InputStream.readBounded(limit: Int): ByteArray {
    val buffer = ByteArray(limit)
    var count = 0
    while (count < limit) {
        val n = read(buffer, count, limit - count)
        if (n <= 0) break
        count += n
    }
    return buffer.copyOf(count)
}
