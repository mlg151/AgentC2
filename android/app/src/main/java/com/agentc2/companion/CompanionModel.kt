package com.agentc2.companion

import android.app.Application
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.*
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.SavedStateHandle
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.*
import okhttp3.*
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID
import kotlin.random.Random

private val sessionIdentityFields = listOf("key", "hostId", "id", "transport", "chatSessionId", "terminalGeneration")

internal data class SessionStopReview(val handle: String, val id: String, val hostId: String, val title: String, val hostName: String)

internal class CompanionModel(
    app: Application,
    savedState: SavedStateHandle? = null,
    private val gatewayFor: (DeviceCredentials, ConnectionPolicy) -> Gateway
) : AndroidViewModel(app) {
    constructor(app: Application) : this(app, null, { keys, policy -> Gateway(keys, policy, app) })
    constructor(app: Application, savedState: SavedStateHandle) : this(app, savedState, { keys, policy -> Gateway(keys, policy, app) })

    private val restoredScreen = savedState?.get<Bundle>("companion-screen")
    private var restoredSession = restoredScreen?.getBundle("session")
    val keys = Pairings(app)
    var address by mutableStateOf(keys.prefs.getString("origin", null).orEmpty())
    var paired by mutableStateOf(false)
    var connected by mutableStateOf(false)
    var status by mutableStateOf("")
    var tab by mutableStateOf(restoredScreen?.getString("tab") ?: "Sessions")
    var query by mutableStateOf(restoredScreen?.getString("query").orEmpty())
    var pins by mutableStateOf(restoredScreen?.getBoolean("pins") == true)
    var bootstrap by mutableStateOf(JSONObject())
    var inventory by mutableStateOf(JSONObject())
    var commander by mutableStateOf(JSONObject())
    var selected by mutableStateOf<JSONObject?>(null)
    var handle by mutableStateOf("")
    private var hasControl by mutableStateOf(false)
    var control: Boolean
        get() = hasControl
        set(value) {
            hasControl = value
            if (!value) stopReview = null
        }
    var stopReview by mutableStateOf<SessionStopReview?>(null)
        private set
    private var stoppingTerminal by mutableStateOf(false)
    var stopNeedsRefresh by mutableStateOf(false)
        private set
    private fun stoppableSession() = selected?.takeIf { session ->
        connected && control && handle.isNotEmpty() && !busy && !unresolved && !stoppingTerminal &&
            !stopNeedsRefresh && session.optBoolean("canStop") && !session.optBoolean("stale")
    }
    val canReviewStop get() = stoppableSession() != null
    var transcript by mutableStateOf("")
    var requests by mutableStateOf(emptyList<JSONObject>())
    var turn by mutableStateOf("")
    var detail by mutableStateOf("")
    var review by mutableStateOf("")
    var reviewSection by mutableStateOf("Command Deck")
    private var notificationReview by mutableStateOf("")
    var busy by mutableStateOf(false)
    var alert by mutableStateOf("")
    private var monitoredOrigin by mutableStateOf(keys.prefs.getString("monitor", null))
    val monitoring get() = ConnectionPolicy.parse(address)?.origin?.let { origin ->
        monitoredOrigin?.let { ConnectionPolicy.parse(it)?.origin } == origin
    } == true
    val drafts = mutableStateMapOf<String, String>().apply {
        restoredScreen?.getBundle("drafts")?.let { savedDrafts ->
            savedDrafts.keySet().forEach { key -> savedDrafts.getString(key)?.let { put(key, it) } }
        }
    }
    private var sequence = 0L
    private var vt = TerminalScreen()
    private var terminalSize = 80 to 24
    private var terminalSnapshotReady by mutableStateOf(false)
    private var writingTerminalDraft by mutableStateOf(false)
    val canSendTerminalDraft get() = connected && control && !chat && handle.isNotEmpty() &&
        terminalSnapshotReady && !writingTerminalDraft && !busy
    private var gateway: Gateway? = null
    private var socket: WebSocket? = null
    private var epoch = 0
    private var view = 0
    private var openingView = false
    private var retry = 1000L
    private var retryTask: Runnable? = null
    private var pairing: Job? = null
    private var foreground = true
    private data class Reply(
        val success: (Any?) -> Unit,
        val failure: ((String) -> Unit)?,
        val failureIsCurrent: (() -> Boolean)?
    )
    private val callbacks = mutableMapOf<String, Reply>()
    private val main = Handler(Looper.getMainLooper())
    private val receipts = app.getSharedPreferences("unresolved-chat", Application.MODE_PRIVATE)
    private val launchReceipts = app.getSharedPreferences("unresolved-launch", Application.MODE_PRIVATE)
    private val pendingLaunches = mutableStateMapOf<String, String>().apply {
        launchReceipts.all.forEach { (origin, id) -> if (id is String) put(origin, id) }
    }
    private var writingLaunchReview by mutableStateOf(false)
    private var launchRunning by mutableStateOf(false)
    val launchBusy get() = writingLaunchReview || launchRunning
    val launchReview get() = ConnectionPolicy.parse(address)?.origin?.let { pendingLaunches[it] }
    private var receipt by mutableStateOf("")
    private var forgettableReceipt by mutableStateOf("")
    private var submittedDraft: Pair<String, String>? = null
    val receiptToClear get() = forgettableReceipt.takeIf {
        it.isNotEmpty() && connected && handle.isNotEmpty() && !busy
    }?.let { matchingReceipt(it) }
    val current get() = selected?.optString("key").orEmpty()
    val chat get() = selected?.optString("transport") == "chat"
    val sessions get() = inventory.optJSONArray("sessions").rows()
    val inbox get() = (inventory.optJSONArray("attention") ?: bootstrap.optJSONArray("attention")).rows().filterNot { it.optBoolean("acknowledged") }
    val pending get() = commander.optJSONArray("directives").rows().filter { it.optString("state") == "pending" }
    val proposals get() = commander.optJSONArray("automations").rows().filter { it.optString("state") == "proposed" }
    val checkingReviewAlert get() = tab == "CENTCOM" && alert.isNotEmpty()
    val checkingReviewSummary get() = checkingReviewAlert && alert == ALERT_SUMMARY
    val draftKey get(): String {
        val key = address + "/" + current + "/" + selected?.optString("chatSessionId").orEmpty()
        val generation = (selected?.opt("terminalGeneration") as? String).orEmpty()
        return if (generation.isEmpty()) key else "$key/$generation"
    }
    private var refreshing = 0
    private var lastChatPage = 0L
    val unresolved get() = receipt.isNotEmpty()
    fun supports(method: String) = bootstrap.optJSONArray("capabilities")?.let { list ->
        (0 until list.length()).any { list.optString(it) == method }
    } ?: false

    init {
        savedState?.setSavedStateProvider("companion-screen", ::saveScreen)
    }

    private fun saveScreen(): Bundle = Bundle().apply {
        putString("tab", tab)
        putString("query", query.take(512))
        putBoolean("pins", pins)
        putBundle("session", selected?.let { row ->
            Bundle().apply {
                putString("origin", ConnectionPolicy.parse(address)?.origin)
                for (field in sessionIdentityFields) {
                    putString(field, row.optString(field))
                }
            }
        } ?: restoredSession)
        putBundle("drafts", Bundle().apply {
            // Saved instance state travels in an Android Bundle. Preserve the
            // open draft first and cap the total across sessions.
            var remaining = 225_000
            for ((key, value) in drafts.entries.sortedBy { it.key != draftKey }) {
                val size = key.length + value.length
                if (value.isNotEmpty() && size <= remaining) {
                    putString(key, value)
                    remaining -= size
                }
            }
        })
    }

    private val currentOrigin get() = gateway?.origin ?: ConnectionPolicy.parse(address)?.origin

    // All control callbacks return to the main thread. Ignore results queued
    // before a disconnect, even when reconnecting to the same desktop.
    private fun ifCurrent(attempt: Int, apply: () -> Unit) {
        if (attempt == epoch) apply()
    }

    fun connect(input: String = address) {
        val policy = ConnectionPolicy.parse(input) ?: run { status = "Use a private Tailscale address or pairing link."; return }
        val previousOrigin = currentOrigin
        disconnectControl()
        gateway = null
        if (previousOrigin != policy.origin) clearDesktop()
        address = input
        retry = 1000
        val next = gatewayFor(keys, policy)
        val attempt = epoch
        status = "Connecting…"
        pairing = viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) { next.pair() }
                ifCurrent(attempt) {
                    gateway = next
                    address = next.origin
                    if (foreground) openControl(next)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (offline: VpnRequired) {
                ifCurrent(attempt) { status = offline.message }
            } catch (_: Exception) {
                ifCurrent(attempt) { status = "Check Tailscale and the desktop. A fresh pairing link may be needed." }
            }
        }
    }

    private fun openControl(next: Gateway) {
        val attempt = ++epoch
        status = "Connecting…"
        val listener = CompanionSocketListener(
            message = { text ->
                val packet = runCatching { JSONObject(text) }.getOrNull()
                if (packet != null) main.post { ifCurrent(attempt) { receive(packet) } }
            },
            disconnected = { revoked ->
                main.post { ifCurrent(attempt) { lost(next, revoked) } }
            }
        )
        try {
            socket = next.socket(listener)
        } catch (offline: VpnRequired) {
            lost(next, false)
            if (foreground) status = offline.message
        } catch (_: Exception) {
            lost(next, false)
        }
    }

    private fun disconnectControl() {
        epoch++
        pairing?.cancel()
        pairing = null
        retryTask?.let(main::removeCallbacks)
        retryTask = null
        socket?.cancel()
        socket = null
        connected = false
        control = false
        view++
        openingView = false
        handle = ""
        terminalSnapshotReady = false
        writingTerminalDraft = false
        stoppingTerminal = false
        stopNeedsRefresh = false
        forgettableReceipt = ""
        callbacks.clear()
        launchRunning = false
        busy = false
    }

    private fun clearDesktop() {
        detach()
        paired = false
        bootstrap = JSONObject()
        inventory = JSONObject()
        commander = JSONObject()
        alert = ""
        clearReviewFocus()
    }

    private fun clearReviewFocus() {
        review = ""
        reviewSection = "Command Deck"
        notificationReview = ""
    }

    private fun forgetDesktop(origin: String) {
        gateway = null
        if (keys.prefs.getString("monitor", null)?.let { ConnectionPolicy.parse(it)?.origin } == origin) monitor(false)
        clearDesktop()
        drafts.keys.removeAll { it.startsWith("$origin/") }
        status = "Device disconnected. Pair again from Remote access."
    }

    private fun lost(next: Gateway, revoked: Boolean) {
        disconnectControl()
        if (revoked) {
            forgetDesktop(next.origin)
        } else if (foreground) {
            status = "Offline. Reconnecting without repeating any commands."
            val attempt = epoch
            val task = Runnable {
                retryTask = null
                ifCurrent(attempt) { openControl(next) }
            }
            retryTask = task
            main.postDelayed(task, retry + Random.nextLong(retry / 4 + 1))
            retry = (retry * 2).coerceAtMost(30000L)
        }
    }

    fun enterForeground() {
        foreground = true
        if (socket != null || retryTask != null || pairing?.isActive == true) return
        val current = gateway
        if (current != null) {
            openControl(current)
        } else {
            val saved = ConnectionPolicy.parse(address)?.origin ?: return
            if (keys.hasCredential(saved)) connect(saved)
        }
    }

    fun leaveForeground() {
        foreground = false
        disconnectControl()
    }

    fun logout(): Job? {
        val current = gateway ?: return null
        return viewModelScope.launch {
            try {
                val revoked = withContext(Dispatchers.IO) { current.logout() }
                if (revoked && gateway === current) {
                    disconnectControl()
                    forgetDesktop(current.origin)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (gateway === current) status = "Logout failed. Revoke this device on the desktop."
            }
        }
    }

    fun refreshMonitoring() {
        monitoredOrigin = keys.prefs.getString("monitor", null)
    }

    fun monitor(enable: Boolean) {
        val context = getApplication<Application>()
        val service = Intent(context, AlertService::class.java)
        if (enable) {
            keys.prefs.edit().putString("monitor", address).remove("baseline.$address")
                .remove("summary.$address").remove("sync.$address").apply()
            context.startForegroundService(service)
        } else {
            keys.prefs.edit().remove("monitor").apply()
            context.stopService(service)
            context.getSystemService(android.app.NotificationManager::class.java).cancelAll()
        }
        refreshMonitoring()
    }

    fun startLaunch(input: JSONObject) {
        val origin = ConnectionPolicy.parse(address)?.origin ?: return
        if (!connected || busy || launchBusy || pendingLaunches.containsKey(origin)) return
        val attempt = epoch
        val launchId = UUID.randomUUID().toString().replace("-", "")
        val reviewed = JSONObject(input.toString()).put("launchId", launchId)
        writingLaunchReview = true
        viewModelScope.launch {
            if (!saveLaunchReview(origin, launchId)) return@launch
            if (attempt != epoch || !connected || ConnectionPolicy.parse(address)?.origin != origin) {
                clearLaunchReview(origin, launchId)
                return@launch
            }
            launchRunning = true
            call("create", reviewed, onError = { launchRunning = false }, onNoReply = { launchRunning = false }) { result ->
                launchRunning = false
                if ((result as? JSONObject)?.optString("name").isNullOrBlank()) {
                    status = "The desktop did not confirm the launch. Check the session roster."
                } else {
                    clearLaunchReview(origin, launchId)
                }
                refresh()
            }
        }
    }

    fun clearLaunchReview(launchId: String) {
        val origin = ConnectionPolicy.parse(address)?.origin ?: return
        if (!launchRunning) clearLaunchReview(origin, launchId)
    }

    private fun clearLaunchReview(origin: String, launchId: String) {
        if (pendingLaunches[origin] != launchId || writingLaunchReview) return
        writingLaunchReview = true
        viewModelScope.launch { saveLaunchReview(origin, null) }
    }

    private suspend fun saveLaunchReview(origin: String, launchId: String?): Boolean {
        val saved = try {
            withContext(Dispatchers.IO) { launchReceipts.edit().putString(origin, launchId).commit() }
        } finally {
            writingLaunchReview = false
        }
        if (!saved) {
            status = "Could not save the launch review. Check the session roster."
        } else if (launchId == null) {
            pendingLaunches.remove(origin)
        } else {
            pendingLaunches[origin] = launchId
        }
        return saved
    }

    fun call(method: String, vararg args: Any?, onError: ((String) -> Unit)? = null,
        onNoReply: (() -> Unit)? = null, failureIsCurrent: (() -> Boolean)? = null, then: (Any?) -> Unit = {}) {
        val id = UUID.randomUUID().toString()
        val request = obj("id" to id, "method" to method, "args" to JSONArray(args.toList()))
        if (!connected || socket?.send(request.toString()) != true) {
            busy = false
            status = "Offline. No request sent."
            onNoReply?.invoke()
            return
        }
        callbacks[id] = Reply(then, onError, failureIsCurrent)
        main.postDelayed({
            val pending = callbacks.remove(id)
            if (pending != null && pending.failureIsCurrent?.invoke() != false) {
                busy = false
                status = "No reply for $method. Check the outcome before trying again."
                onNoReply?.invoke()
            }
        }, 45000)
    }

    internal fun receive(packet: JSONObject) {
        val value = packet.optJSONObject("value") ?: JSONObject()
        when (packet.optString("event")) {
            "connected" -> {
                retry = 1000
                paired = true
                connected = true
                gateway?.let { keys.prefs.edit().putString("origin", it.origin).apply() }
                status = ""
                bootstrap = value
                refresh()
            }
            "state:updated", "session:pinned", "sessions:deleted" -> refresh()
            "centcom:updated" -> commander = value
            "terminal:data" -> if (value.optString("id") == handle && handle.isNotEmpty()) {
                val next = value.optLong("sequence")
                if (next == sequence + 1) {
                    sequence = next
                    vt.write(value.optString("data"))
                    transcript = vt.render()
                } else if (next > sequence) ready()
            }
            "terminal:state", "chat:state" -> if (handle.isNotEmpty() && value.optString("id") == handle) {
                control = value.optBoolean("canControl")
                if (packet.optString("event") == "terminal:state") {
                    val current = reportedTerminalSize(value)
                    if (current != terminalSize) {
                        terminalSize = current
                        ready()
                    }
                }
            }
            "terminal:exit" -> if (value.optString("id") == handle) { detach(); refresh() }
            "chat:events" -> if (value.optString("id") == handle && handle.isNotEmpty()) page(value)
            else -> {
                val callback = callbacks.remove(packet.optString("id")) ?: return
                if (packet.has("error")) {
                    if (callback.failureIsCurrent?.invoke() == false) return
                    val error = packet.optString("error").take(500)
                    status = error
                    busy = false
                    callback.failure?.invoke(error)
                } else callback.success(packet.opt("result"))
            }
        }
    }

    fun refreshRoster() {
        if (selected == null) refresh()
    }

    fun refresh() {
        if (!connected) return
        val currentRefresh = ++refreshing
        call("state") { if (currentRefresh == refreshing && it is JSONObject) bootstrap = it }
        call("inventory") { result ->
            if (currentRefresh != refreshing || result !is JSONObject) return@call
            inventory = result
            val remembered = restoredSession
            val previous = selected
            if (remembered != null) {
                restoredSession = null
                val origin = ConnectionPolicy.parse(address)?.origin
                if (origin != null && origin == remembered.getString("origin") && alert.isEmpty()) {
                    val row = sessions.singleOrNull { candidate ->
                        canObserve(candidate) && sessionIdentityFields
                            .all { field -> candidate.optString(field) == remembered.getString(field).orEmpty() }
                    }
                    if (row != null) open(row) else status = "The session changed while offline."
                }
            } else if (previous != null && handle.isEmpty() && !openingView) {
                val fresh = sessions.singleOrNull { candidate ->
                    canObserve(candidate) && sessionIdentityFields.all { field ->
                        candidate.optString(field) == previous.optString(field)
                    }
                }
                if (fresh != null) open(fresh)
                else { detach(); status = "The session changed while offline." }
            }
            if (tab == "Attention" && alert.isNotEmpty()) {
                if (alert != ALERT_SUMMARY) {
                    val item = inbox.singleOrNull { alert == it.optString("id") + ":" + it.optString("generation") }
                    val row = item?.let { attentionSession(it, requireIdentity = true) }
                    if (row == null) status = "The session for this alert needs a fresh review. Check the current inbox."
                    else {
                        status = ""
                        open(row)
                    }
                }
                alert = ""
            }
        }
        if (supports("centcom:state")) call("centcom:state") { result ->
            if (currentRefresh != refreshing || result !is JSONObject) return@call
            commander = result
            if (checkingReviewAlert) resolveReviewAlert()
        }
    }

    private fun reviewIdentity(record: JSONObject): String? {
        val id = (record.opt("id") as? String)?.takeIf(String::isNotBlank) ?: return null
        val generation = (record.opt("generation") as? String)?.takeIf(String::isNotBlank) ?: return null
        return "$id:$generation"
    }

    fun openedFromNotification(record: JSONObject, section: String) =
        notificationReview.isNotEmpty() && section == reviewSection && reviewIdentity(record) == notificationReview

    private fun resolveReviewAlert() {
        if (checkingReviewSummary) {
            val hasDirectives = pending.isNotEmpty()
            val hasProposals = proposals.isNotEmpty()
            reviewSection = if (!hasDirectives && hasProposals) "Automations" else "Directives"
            if (!hasDirectives && !hasProposals) status = "No pending CENTCOM reviews."
            alert = ""
            return
        }
        fun matches(record: JSONObject) = reviewIdentity(record) == alert
        val directive = pending.singleOrNull(::matches)
        val proposal = proposals.singleOrNull(::matches)
        val target = listOfNotNull(directive, proposal).singleOrNull()
        review = target?.optString("id").orEmpty()
        reviewSection = if (target != null && proposal != null) "Automations" else "Directives"
        notificationReview = if (target == null) "" else alert
        if (target == null) status = "Review changed or resolved. Check the current list."
        alert = ""
    }

    fun openReviewQueue() {
        if (!connected || !supports("centcom:state")) return
        clearReviewFocus()
        status = ""
        alert = ALERT_SUMMARY
        tab = "CENTCOM"
        refresh()
    }

    fun route(intent: Intent) {
        val target = intent.getStringExtra("origin")?.let { ConnectionPolicy.parse(it)?.origin } ?: return
        // Notification intents never supply a new pairing, grant or command.
        if (!keys.knows(target)) return
        val switching = target != currentOrigin
        val pendingAlert = intent.getStringExtra("alert").orEmpty()
        if (pendingAlert.isEmpty()) {
            if (!switching) {
                if (connected) refresh() else if (foreground) enterForeground()
            }
            return
        }
        if (switching && !keys.hasCredential(target)) {
            status = "Pair with the desktop that sent this alert."
            return
        }
        val kind = intent.getStringExtra("kind")
        val reviewAlert = kind == "review" || (kind == REVIEW_SUMMARY_KIND && pendingAlert == ALERT_SUMMARY)
        if (reviewAlert) status = ""
        if (switching) connect(target) else detach()
        clearReviewFocus()
        alert = pendingAlert
        tab = if (reviewAlert) "CENTCOM" else "Attention"
        if (!switching) {
            if (connected) refresh() else if (foreground) enterForeground()
        }
    }

    fun detach() {
        view++
        openingView = false
        restoredSession = null
        if (handle.isNotEmpty() && connected) call(if (chat) "chat:close" else "terminal:close", handle)
        handle = ""
        selected = null
        transcript = ""
        detail = ""
        lastChatPage = 0L
        control = false
        requests = emptyList()
        turn = ""
        busy = false
        receipt = ""
        forgettableReceipt = ""
        sequence = 0
        terminalSize = 80 to 24
        terminalSnapshotReady = false
        writingTerminalDraft = false
        stoppingTerminal = false
        stopNeedsRefresh = false
    }

    fun canObserve(row: JSONObject): Boolean =
        connected && !row.optBoolean("stale") && row.optBoolean("canAttach", true)

    fun attentionSession(item: JSONObject, requireIdentity: Boolean = false): JSONObject? {
        val key = (item.opt("sessionKey") as? String)?.takeIf(String::isNotBlank) ?: return null
        val row = sessions.singleOrNull { it.optString("key") == key && canObserve(it) } ?: return null
        if (item.isNull("sessionIdentity")) return row.takeUnless { requireIdentity }
        val identity = item.optJSONObject("sessionIdentity") ?: return null
        val transport = identity.optString("transport")
        if (transport != row.optString("transport", "terminal")) return null
        val field = when (transport) {
            "terminal" -> "terminalGeneration"
            "chat" -> "chatSessionId"
            else -> return null
        }
        val expected = (identity.opt(field) as? String)?.takeIf(String::isNotBlank) ?: return null
        return row.takeIf { it.opt(field) == expected }
    }

    fun open(row: JSONObject?, beforeOpen: () -> Unit = {}) {
        if (row == null || !canObserve(row)) {
            status = "This session is unavailable to observe."
            return
        }
        beforeOpen()
        detach()
        selected = row
        val version = view
        val host = row.optString("hostId")
        val channel = if (chat) "chat" else "terminal"
        val args = if (chat) arrayOf(row.optString("chatSessionId"), host) else {
            val terminal = arrayOf(row.optString("id"), 80, 24, host)
            val generation = row.opt("terminalGeneration") as? String
            if (generation.isNullOrEmpty()) terminal else terminal + generation
        }
        openingView = true
        call("$channel:open", *args, onError = { detach() }, onNoReply = { detach() },
            failureIsCurrent = { version == view }) { id ->
            if (version != view) {
                if (id is String && id.isNotBlank()) call("$channel:close", id)
            } else if (id is String && id.isNotBlank()) {
                openingView = false
                handle = id
                receipt = receipts.getString(draftKey, null).orEmpty()
                ready()
            } else {
                detach()
                status = "The desktop did not return a session view."
            }
        }
    }

    private fun ready() {
        val id = handle
        val version = view
        val chatView = chat
        val args = if (chatView) arrayOf<Any>(id, sequence) else arrayOf(id)
        if (!chatView) terminalSnapshotReady = false
        call(if (chatView) "chat:ready" else "terminal:ready", *args,
            failureIsCurrent = { view == version && handle == id }) { packet ->
            if (view != version || handle != id || packet !is JSONObject) return@call
            if (!chatView && packet.optLong("sequence") < sequence) return@call
            val state = packet.optJSONObject("state")
            control = state?.optBoolean("canControl") == true
            if (chatView) page(packet) else {
                sequence = packet.optLong("sequence")
                terminalSize = reportedTerminalSize(state)
                vt = TerminalScreen(terminalSize.first, terminalSize.second)
                vt.write(packet.optString("text"))
                transcript = vt.render()
                terminalSnapshotReady = true
            }
        }
    }

    private fun reportedTerminalSize(state: JSONObject?): Pair<Int, Int> {
        val columns = state?.optInt("cols")?.takeIf { it > 0 }?.coerceIn(20, 400) ?: terminalSize.first
        val lines = state?.optInt("rows")?.takeIf { it > 0 }?.coerceIn(3, 150) ?: terminalSize.second
        return columns to lines
    }

    fun resizeTerminal(columns: Int, lines: Int) {
        if (connected && control && handle.isNotEmpty() && !chat) {
            call("terminal:resize", handle, columns.coerceIn(20, 400), lines.coerceIn(3, 150))
        }
    }

    fun reviewStop() {
        val session = stoppableSession() ?: return
        val id = session.optString("id")
        val host = session.optString("hostId")
        stopReview = SessionStopReview(handle, id, host, session.optString("title").ifBlank { id },
            session.optString("hostName").ifBlank { host })
    }

    fun cancelStop() { stopReview = null }

    fun confirmStop(review: SessionStopReview) {
        if (stopReview !== review || !canReviewStop || handle != review.handle) return
        stopReview = null
        if (chat) {
            submit("stop", JSONObject())
            return
        }

        val version = view
        val bound = supports("terminal:stop")
        val args = if (bound) arrayOf(review.handle) else arrayOf(review.id, review.hostId)
        fun isCurrent() = view == version && handle == review.handle
        fun refreshRequired() {
            stoppingTerminal = false
            stopNeedsRefresh = true
        }
        stoppingTerminal = true
        call(if (bound) "terminal:stop" else "stop", *args, onError = { refreshRequired() },
            onNoReply = ::refreshRequired, failureIsCurrent = ::isCurrent) {
            if (!isCurrent()) return@call
            detach()
            refresh()
        }
    }

    fun refreshAfterStop() {
        if (!stopNeedsRefresh) return
        detach()
        refresh()
    }

    fun sendTerminalDraft() {
        if (!canSendTerminalDraft) return
        val id = handle
        val version = view
        val key = draftKey
        val draft = drafts[key]?.takeIf { it.isNotBlank() } ?: return
        fun isCurrent() = view == version && handle == id

        writingTerminalDraft = true
        call("terminal:write", id, vt.paste(draft) + "\r", onError = { writingTerminalDraft = false },
            onNoReply = { writingTerminalDraft = false }, failureIsCurrent = ::isCurrent) {
            if (!isCurrent()) return@call
            writingTerminalDraft = false
            if (drafts[key] == draft) drafts.remove(key)
        }
    }

    internal fun page(value: JSONObject) {
        if (value.optLong("cursor") < lastChatPage) return
        lastChatPage = value.optLong("cursor")
        if (value.optBoolean("truncated")) status = "Older chat events have expired."
        val text = StringBuilder(transcript)
        value.optJSONArray("events").rows().forEach { event ->
            val next = event.optLong("sequence")
            if (next <= sequence) return@forEach
            val data = event.optJSONObject("data") ?: return@forEach
            sequence = next
            when (event.optString("type")) {
                "message.completed" -> text.appendLine(data.optString("role")).appendLine(data.optString("text"))
                "tool.started" -> text.appendLine(data.optString("name")).appendLine(data.optString("input"))
                "tool.completed" -> text.appendLine(data.optString("output"))
                "error" -> text.appendLine(data.optString("message"))
            }
        }
        sequence = maxOf(sequence, lastChatPage)
        transcript = text.takeLast(500000).toString()
        turn = value.optJSONObject("session")?.optString("activeTurnId", "").orEmpty()
        requests = value.optJSONArray("pendingRequests").rows()
        if (value.optBoolean("hasMore")) ready()
    }

    fun take() {
        val id = handle
        call(if (chat) "chat:take" else "terminal:take", id) { state ->
            if (handle == id) control = (state as? JSONObject)?.optBoolean("canControl") == true
        }
    }

    fun submit(operation: String, payload: JSONObject) {
        if (!connected || !control || busy || unresolved || handle.isEmpty()) return
        val sessionId = (selected?.opt("chatSessionId") as? String)?.takeIf(String::isNotBlank) ?: return
        val commandId = UUID.randomUUID().toString()
        val command = obj("protocolVersion" to 1, "commandId" to commandId, "operation" to operation,
            "sessionId" to sessionId, "payload" to payload)
        busy = true
        val key = draftKey
        receipt = commandId
        forgettableReceipt = ""
        if (!receipts.edit().putString(key, commandId).commit()) {
            busy = false
            receipt = ""
            status = "Unable to save the command ID. Nothing was sent."
            return
        }
        if (operation == "send" || operation == "steer") {
            submittedDraft = commandId to payload.optString("text")
        }
        call("chat:submit", handle, command) { settle(key, commandId, it) }
    }

    private fun matchingReceipt(id: String) = receipt.takeIf { it == id }
    private fun currentReceipt(key: String, id: String) = key == draftKey && matchingReceipt(id) != null

    fun checkReceipt() {
        val key = draftKey
        val id = receipt
        val viewedHandle = handle
        if (!connected || viewedHandle.isEmpty() || id.isEmpty() || busy) return
        forgettableReceipt = ""
        busy = true
        call("chat:receipt", viewedHandle, id, onError = { error ->
            if (error == "Command receipt is unavailable; do not automatically resubmit" &&
                handle == viewedHandle && currentReceipt(key, id)
            ) forgettableReceipt = id
        }) { settle(key, id, it, inspected = true) }
    }

    fun clearUncertainReceipt(expectedId: String) {
        if (receiptToClear != expectedId) return
        val key = draftKey
        if (receipts.getString(key, null) != expectedId) return
        if (!receipts.edit().remove(key).commit()) {
            status = "Could not clear the saved receipt."
            return
        }
        receipt = ""
        forgettableReceipt = ""
        if (submittedDraft?.first == expectedId) submittedDraft = null
        status = "Receipt cleared. Check the conversation before repeating the action."
    }

    private fun settle(key: String, id: String, response: Any?, inspected: Boolean = false) {
        if (key == draftKey) busy = false
        val result = response as? JSONObject ?: return
        if (result.optString("commandId") != id || receipts.getString(key, "") != id ||
            !key.endsWith("/" + result.optString("sessionId"))) return
        val state = result.optString("state")
        if (state == "completed" || state == "failed") {
            receipts.edit().remove(key).apply()
            val submitted = submittedDraft
            if (submitted?.first == id) {
                if (state == "completed" && drafts[key] == submitted.second) drafts.remove(key)
                submittedDraft = null
            }
            if (key == draftKey) {
                receipt = ""
                forgettableReceipt = ""
            }
        } else if (state == "unknown" && inspected && currentReceipt(key, id)) {
            forgettableReceipt = id
        }
        if (key == draftKey) status = if (result.isNull("error")) state else result.optString("error")
    }

    override fun onCleared() {
        leaveForeground()
        main.removeCallbacksAndMessages(null)
    }
}
