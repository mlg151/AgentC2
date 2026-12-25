package com.agentc2.companion

import android.app.Application
import android.content.Intent
import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.*
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.*
import okhttp3.*
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

internal class CompanionModel(app: Application) : AndroidViewModel(app) {
    val keys = Pairings(app)
    var address by mutableStateOf(keys.prefs.getString("origin", "").orEmpty())
    var paired by mutableStateOf(false)
    var connected by mutableStateOf(false)
    var status by mutableStateOf("")
    var tab by mutableStateOf("Sessions")
    var query by mutableStateOf("")
    var pins by mutableStateOf(false)
    var bootstrap by mutableStateOf(JSONObject())
    var inventory by mutableStateOf(JSONObject())
    var commander by mutableStateOf(JSONObject())
    var selected by mutableStateOf<JSONObject?>(null)
    var handle by mutableStateOf("")
    var control by mutableStateOf(false)
    var transcript by mutableStateOf("")
    var requests by mutableStateOf(emptyList<JSONObject>())
    var turn by mutableStateOf("")
    var detail by mutableStateOf("")
    var review by mutableStateOf("")
    var reviewSection by mutableStateOf("Command Deck")
    var busy by mutableStateOf(false)
    var alert by mutableStateOf("")
    var monitoring by mutableStateOf(keys.prefs.contains("monitor"))
    val drafts = mutableStateMapOf<String, String>()
    private var sequence = 0L
    private var vt = TerminalScreen()
    private var gateway: Gateway? = null
    private var socket: WebSocket? = null
    private var epoch = 0
    private var view = 0
    private var retry = 1000L
    private val callbacks = mutableMapOf<String, (Any?) -> Unit>()
    private val main = Handler(Looper.getMainLooper())
    private val receipts = app.getSharedPreferences("unresolved-chat", Application.MODE_PRIVATE)
    private var receipt by mutableStateOf("")
    val current get() = selected?.optString("key").orEmpty()
    val chat get() = selected?.optString("transport") == "chat"
    val sessions get() = inventory.optJSONArray("sessions").rows()
    val inbox get() = (inventory.optJSONArray("attention") ?: bootstrap.optJSONArray("attention")).rows().filterNot { it.optBoolean("acknowledged") }
    val pending get() = commander.optJSONArray("directives").rows().filter { it.optString("state") == "pending" }
    val proposals get() = commander.optJSONArray("automations").rows().filter { it.optString("state") == "proposed" }
    val draftKey get() = address + "/" + current + "/" + selected?.optString("chatSessionId").orEmpty()
    private var refreshing = 0
    private var lastChatPage = 0L
    val unresolved get() = receipt.isNotEmpty()
    fun supports(method: String) = bootstrap.optJSONArray("capabilities")?.let { list ->
        (0 until list.length()).any { list.optString(it) == method }
    } ?: false

    fun connect(input: String = address) {
        val policy = ConnectionPolicy.parse(input) ?: run { status = "Use a private Tailscale address or pairing link."; return }
        val next = Gateway(keys, policy)
        val attempt = ++epoch
        socket?.cancel()
        socket = null
        callbacks.clear()
        connected = false
        status = "Connecting…"
        viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) { next.pair() }
                if (attempt != epoch) return@launch
                gateway = next
                address = next.origin
                socket = next.socket(object : WebSocketListener() {
                    override fun onMessage(webSocket: WebSocket, text: String) {
                        val packet = runCatching { JSONObject(text) }.getOrNull() ?: return
                        main.post { if (attempt == epoch) receive(packet) }
                    }
                    override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
                        main.post { if (attempt == epoch) lost(response?.code == 401) }
                    }
                    override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                        webSocket.close(1000, null)
                        main.post { if (attempt == epoch) lost(code == 4001 || code == 4003) }
                    }
                })
            } catch (_: Exception) {
                if (attempt == epoch) status = "Check Tailscale and the desktop. A fresh pairing link may be needed."
            }
        }
    }

    private fun lost(revoked: Boolean) {
        val attempt = ++epoch
        connected = false
        control = false
        view++
        handle = ""
        callbacks.clear()
        busy = false
        if (revoked) {
            keys.forget(address)
            if (keys.prefs.getString("monitor", null) == address) monitor(false)
            detach()
            paired = false
            drafts.clear()
            bootstrap = JSONObject()
            inventory = JSONObject()
            commander = JSONObject()
            alert = ""
            review = ""
            reviewSection = "Command Deck"
            status = "Device disconnected. Pair again from Remote access."
        } else {
            status = "Offline. Reconnecting without repeating any commands."
            main.postDelayed({ if (attempt == epoch) connect() }, retry)
            retry = (retry * 2).coerceAtMost(30000L)
        }
    }

    fun logout() {
        viewModelScope.launch {
            try {
                withContext(Dispatchers.IO) { gateway?.logout() }
                socket?.cancel()
                lost(true)
            } catch (_: Exception) { status = "Logout failed. Revoke this device on the desktop." }
        }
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
        monitoring = enable
    }

    fun call(method: String, vararg args: Any?, then: (Any?) -> Unit = {}) {
        val id = UUID.randomUUID().toString()
        val request = obj("id" to id, "method" to method, "args" to JSONArray(args.toList()))
        if (!connected || socket?.send(request.toString()) != true) {
            busy = false
            status = "Offline. No request sent."
            return
        }
        callbacks[id] = then
        main.postDelayed({
            if (callbacks.remove(id) != null) {
                busy = false
                status = "No reply for $method. Check the outcome before trying again."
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
                status = ""
                bootstrap = value
                refresh()
            }
            "state:updated", "session:pinned", "sessions:deleted" -> refresh()
            "centcom:updated" -> updateCommander(value)
            "terminal:data" -> if (value.optString("id") == handle && handle.isNotEmpty()) {
                val next = value.optLong("sequence")
                if (next == sequence + 1) {
                    sequence = next
                    vt.write(value.optString("data"))
                    transcript = vt.render()
                } else if (next > sequence) ready()
            }
            "terminal:state", "chat:state" -> if (handle.isNotEmpty() && value.optString("id") == handle) control = value.optBoolean("canControl")
            "terminal:exit" -> if (value.optString("id") == handle) { detach(); refresh() }
            "chat:events" -> if (value.optString("id") == handle && handle.isNotEmpty()) page(value)
            else -> {
                val callback = callbacks.remove(packet.optString("id")) ?: return
                if (packet.has("error")) {
                    status = packet.optString("error").take(500)
                    busy = false
                } else callback(packet.opt("result"))
            }
        }
    }

    fun refresh() {
        if (!connected) return
        val currentRefresh = ++refreshing
        call("state") { if (currentRefresh == refreshing && it is JSONObject) bootstrap = it }
        call("inventory") { result ->
            if (currentRefresh != refreshing) return@call
            if (result is JSONObject) inventory = result
            if (selected != null && handle.isEmpty()) {
                val fresh = sessions.find { it.optString("key") == current }
                if (fresh != null && fresh.optString("chatSessionId") == selected?.optString("chatSessionId")) open(fresh)
                else { detach(); status = "The session changed while offline." }
            }
            if (tab == "Attention" && alert.isNotEmpty()) {
                val item = inbox.find { alert == it.optString("id") + ":" + it.optString("generation") }
                val row = sessions.find { it.optString("key") == item?.optString("sessionKey") }
                if (row != null && item?.optString("generation") == alert.substringAfterLast(':')) open(row)
                else if (alert != "summary") status = "This item changed. Review the current inbox."
                alert = ""
            }
        }
        if (supports("centcom:state")) call("centcom:state") { result ->
            if (currentRefresh != refreshing) return@call
            if (result is JSONObject) updateCommander(result)
        }
    }

    private fun updateCommander(state: JSONObject) {
        commander = state
        if (tab != "CENTCOM" || alert.isEmpty()) return
        fun matches(record: JSONObject) =
            record.optString("id") + ":" + record.optString("generation") == alert
        val directive = pending.singleOrNull(::matches)
        val proposal = proposals.singleOrNull(::matches)
        val target = listOfNotNull(directive, proposal).singleOrNull()
        review = target?.optString("id").orEmpty()
        reviewSection = if (target != null && proposal != null) "Automations" else "Directives"
        if (target == null) status = "Review changed or resolved. Check the current list."
        alert = ""
    }

    fun route(intent: Intent) {
        val target = intent.getStringExtra("origin") ?: return
        // Notification intents never supply a new pairing, grant or command.
        if (target !in keys.prefs.getStringSet("origins", emptySet()).orEmpty() || target != address) return
        val pendingAlert = intent.getStringExtra("alert").orEmpty()
        if (pendingAlert.isEmpty()) {
            if (connected) refresh() else connect(target)
            return
        }
        detach()
        review = ""
        reviewSection = "Command Deck"
        alert = pendingAlert
        tab = if (intent.getStringExtra("kind") == "review") "CENTCOM" else "Attention"
        if (connected) refresh() else connect(target)
    }

    fun detach() {
        view++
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
        sequence = 0
    }

    fun open(row: JSONObject) {
        detach()
        selected = row
        val version = view
        val host = row.optString("hostId")
        val channel = if (chat) "chat" else "terminal"
        val args = if (chat) arrayOf(row.optString("chatSessionId"), host) else arrayOf(row.optString("id"), 80, 24, host)
        call("$channel:open", *args) { id ->
            if (id !is String) return@call
            if (version != view) call("$channel:close", id)
            else { handle = id; receipt = receipts.getString(draftKey, "").orEmpty(); ready() }
        }
    }

    private fun ready() {
        val id = handle
        val args = if (chat) arrayOf<Any>(id, sequence) else arrayOf(id)
        call(if (chat) "chat:ready" else "terminal:ready", *args) { packet ->
            if (handle != id || packet !is JSONObject) return@call
            val state = packet.optJSONObject("state")
            control = state?.optBoolean("canControl") == true
            if (chat) page(packet) else {
                if (packet.optLong("sequence") < sequence) return@call
                sequence = packet.optLong("sequence")
                vt = TerminalScreen(state?.optInt("cols")?.coerceIn(20, 400) ?: 80, state?.optInt("rows")?.coerceIn(3, 150) ?: 24)
                vt.write(packet.optString("text"))
                transcript = vt.render()
            }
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
        val commandId = UUID.randomUUID().toString()
        val command = obj("protocolVersion" to 1, "commandId" to commandId, "operation" to operation,
            "sessionId" to selected?.optString("chatSessionId"), "payload" to payload)
        busy = true
        val key = draftKey
        receipt = commandId
        if (!receipts.edit().putString(key, commandId).commit()) {
            busy = false
            receipt = ""
            status = "Unable to save the command ID. Nothing was sent."
            return
        }
        call("chat:submit", handle, command) { settle(key, commandId, it) }
    }

    fun checkReceipt() {
        val key = draftKey
        val id = receipt
        call("chat:receipt", handle, id) { settle(key, id, it) }
    }

    private fun settle(key: String, id: String, response: Any?) {
        if (key == draftKey) busy = false
        val result = response as? JSONObject ?: return
        if (result.optString("commandId") != id || receipts.getString(key, "") != id ||
            !key.endsWith("/" + result.optString("sessionId"))) return
        val state = result.optString("state")
        if (state == "completed" || state == "failed") {
            receipts.edit().remove(key).apply()
            if (key == draftKey) receipt = ""
        }
        if (key == draftKey) status = if (result.isNull("error")) state else result.optString("error")
    }

    override fun onCleared() {
        epoch++
        main.removeCallbacksAndMessages(null)
        socket?.close(1000, "Detached")
    }
}
