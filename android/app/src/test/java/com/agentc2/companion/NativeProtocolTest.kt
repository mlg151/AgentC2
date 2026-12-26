package com.agentc2.companion

import android.app.Notification
import android.app.NotificationManager
import android.content.Intent
import android.app.Service
import android.os.Looper
import okhttp3.Request
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.android.controller.ServiceController
import org.robolectric.annotation.Config
import java.util.concurrent.TimeUnit

// Exercise the actual request/response callbacks without opening a socket
// or provisioning a credential on a test machine.
internal class TestSocket(private val accept: (String) -> Boolean = { true }) : WebSocket {
    val sent = mutableListOf<JSONObject>()
    override fun request() = Request.Builder().url("https://fixture.invalid/").build()
    override fun queueSize() = 0L
    override fun send(text: String): Boolean {
        val request = JSONObject(text)
        return accept(request.getString("method")) && sent.add(request)
    }
    override fun send(bytes: ByteString) = error("Unexpected binary request")
    override fun close(code: Int, reason: String?) = true
    override fun cancel() {}

    fun reply(client: CompanionModel, method: String, result: Any) {
        val request = sent.removeAt(sent.indexOfFirst { it.getString("method") == method })
        client.receive(obj("id" to request.getString("id"), "result" to result))
    }
}

internal fun attachSocket(client: CompanionModel, accept: (String) -> Boolean = { true }): TestSocket {
    val wire = TestSocket(accept)
    CompanionModel::class.java.getDeclaredField("socket").apply {
        isAccessible = true
        set(client, wire)
    }
    client.address = "https://desk.tail.ts.net:443"
    client.connected = true
    return wire
}

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [29, 33, 36])
class NativeProtocolTest {
    private val origin = "https://desk.tail.ts.net:443"
    private val model by lazy { CompanionModel(RuntimeEnvironment.getApplication()) }

    @Test fun pendingChatReceiptSurvivesClientRestartWithoutReplay() {
        val row = obj("key" to "desk/tmux:build", "hostId" to "desk", "transport" to "chat",
            "chatSessionId" to "build-chat")
        fun open(client: CompanionModel): TestSocket {
            val wire = attachSocket(client)
            client.open(row)
            wire.reply(client, "chat:open", "handle")
            wire.reply(client, "chat:ready", obj("state" to obj("canControl" to false)))
            client.submit("prompt", obj())
            assertTrue(wire.sent.isEmpty())
            client.take()
            wire.reply(client, "chat:take", obj("canControl" to true))
            return wire
        }
        val wire = open(model)
        model.submit("prompt", obj("text" to "fixture"))
        val command = wire.sent.single().getJSONArray("args").getJSONObject(1)
        val id = command.getString("commandId")
        assertTrue(model.unresolved)
        model.detach()
        val restored = CompanionModel(RuntimeEnvironment.getApplication())
        val next = open(restored)
        assertTrue(restored.unresolved)
        restored.submit("prompt", obj())
        assertTrue(next.sent.isEmpty())
        for ((session, state) in listOf("wrong" to "completed", "build-chat" to "accepted", "build-chat" to "completed")) {
            restored.checkReceipt()
            assertEquals(id, next.sent.single().getJSONArray("args").getString(1))
            next.reply(restored, "chat:receipt", obj("commandId" to id, "sessionId" to session, "state" to state))
            assertEquals(session != "build-chat" || state != "completed", restored.unresolved)
        }
        assertFalse(restored.busy)
        assertTrue(next.sent.isEmpty())
    }

    @Test fun terminalObserverRejectsOldHandlesAndResynchronizesAfterAGap() {
        val wire = attachSocket(model)
        val row = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build")
        model.open(row)
        model.detach()
        wire.reply(model, "terminal:open", "old")
        assertEquals("old", wire.sent.single().getJSONArray("args").getString(0))
        wire.reply(model, "terminal:close", obj())
        model.open(row)
        wire.reply(model, "terminal:open", "new")
        wire.reply(model, "terminal:ready", obj("sequence" to 3, "text" to "ready",
            "state" to obj("cols" to 100, "rows" to 40)))
        assertEquals("ready", model.transcript)
        assertFalse(model.control)
        model.receive(obj("event" to "terminal:data", "value" to obj("id" to "new", "sequence" to 5)))
        wire.reply(model, "terminal:ready", obj("sequence" to 5, "text" to "recovered"))
        assertEquals("recovered", model.transcript)
        model.take()
        wire.reply(model, "terminal:take", obj("canControl" to true))
        assertTrue(model.control)
        model.detach()
        assertFalse(model.control)
        assertEquals("terminal:close", wire.sent.single().getString("method"))
    }

    @Test fun lateTerminalWriteErrorsDoNotUnlockAnotherTerminalOrRetryInput() {
        val wire = attachSocket(model)
        fun control(host: String, handle: String) {
            model.open(obj("id" to "build", "hostId" to host, "key" to "$host/tmux:build"))
            wire.reply(model, "terminal:open", handle)
            wire.reply(model, "terminal:ready", obj("sequence" to 1, "text" to "ready", "state" to obj("canControl" to false)))
            model.take()
            wire.reply(model, "terminal:take", obj("canControl" to true))
        }
        fun send(text: String): JSONObject {
            model.drafts[model.draftKey] = text
            model.sendTerminalDraft()
            return wire.sent.last { it.getString("method") == "terminal:write" }
        }
        control("old", "old-handle")
        val old = send("First draft")
        control("current", "current-handle")
        val current = send("Current draft")
        assertEquals("current-handle", current.getJSONArray("args").getString(0))
        model.receive(obj("id" to old.getString("id"), "error" to "Old view closed"))
        assertFalse(model.canSendTerminalDraft)
        assertEquals("", model.status)
        model.sendTerminalDraft()
        assertEquals(2, wire.sent.count { it.getString("method") == "terminal:write" })

        shadowOf(Looper.getMainLooper()).idleFor(45, TimeUnit.SECONDS)
        assertTrue(model.canSendTerminalDraft)
        assertEquals("Current draft", model.drafts[model.draftKey])
        assertTrue(model.status.contains("Check the outcome before trying again"))
        assertEquals(2, wire.sent.count { it.getString("method") == "terminal:write" })

        val rejected = send("Reviewed replacement draft")
        model.receive(obj("id" to rejected.getString("id"), "error" to "Take control of this session first"))
        assertTrue(model.canSendTerminalDraft)
        assertEquals("Reviewed replacement draft", model.drafts[model.draftKey])
    }

    @Test fun terminalStopKeepsTheLegacyRequestShapeForOlderDesktops() {
        val wire = attachSocket(model)
        model.bootstrap = obj("capabilities" to JSONArray().put("stop"))
        model.open(obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build", "canStop" to true))
        wire.reply(model, "terminal:open", "view")
        wire.reply(model, "terminal:ready", obj("state" to obj("canControl" to false)))
        model.take()
        wire.reply(model, "terminal:take", obj("canControl" to true))
        model.reviewStop()
        model.confirmStop(requireNotNull(model.stopReview))
        val request = wire.sent.single()
        assertEquals("stop", request.getString("method"))
        assertEquals(JSONArray(listOf("build", "desk")).toString(), request.getJSONArray("args").toString())
    }

    @Test fun failedObserverOpenReturnsToTheRosterWithoutRepeatingTheRequest() {
        val wire = attachSocket(model)
        val row = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build", "canAttach" to true)
        model.open(row)
        val rejected = wire.sent.removeAt(0)
        model.receive(obj("id" to rejected.getString("id"), "error" to "The selected terminal has ended."))
        assertEquals("", model.current)
        assertEquals("The selected terminal has ended.", model.status)
        assertTrue(wire.sent.isEmpty())

        model.open(row)
        shadowOf(Looper.getMainLooper()).idleFor(45, TimeUnit.SECONDS)
        assertEquals("", model.current)
        assertTrue(model.status.contains("No reply for terminal:open"))
        assertEquals(listOf("terminal:open"), wire.sent.map { it.optString("method") })
    }

    @Test fun inventoryRefreshDoesNotReplaceAnInFlightObserverOpen() {
        val wire = attachSocket(model)
        val row = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build", "canAttach" to true)
        model.open(row)
        model.refresh()
        wire.reply(model, "inventory", obj("sessions" to JSONArray().put(row)))
        assertEquals(1, wire.sent.count { it.optString("method") == "terminal:open" })
        wire.reply(model, "terminal:open", "current")
        assertEquals("current", model.handle)
        assertTrue(wire.sent.none { it.optString("method") == "terminal:close" })
    }

    @Test fun anOldOpenErrorDoesNotInterruptTheCurrentObserver() {
        val wire = attachSocket(model)
        val first = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build", "canAttach" to true)
        val second = obj("id" to "qa", "hostId" to "desk", "key" to "desk/tmux:qa", "canAttach" to true)
        model.open(first)
        val old = wire.sent.removeAt(0)
        model.open(second)
        model.receive(obj("id" to old.getString("id"), "error" to "Old terminal ended"))
        assertEquals("desk/tmux:qa", model.current)
        assertFalse(model.status.contains("Old terminal ended"))
        wire.reply(model, "terminal:open", "current")
        assertEquals("current", model.handle)

        first.put("canAttach", false)
        model.open(first)
        assertEquals("current", model.handle)
        assertTrue(wire.sent.none { it.optString("method") == "terminal:open" || it.optString("method") == "terminal:close" })
    }

    @Test fun reconnectRefusesASameNameReplacementAndKeepsTheOriginalDraft() {
        val wire = attachSocket(model)
        val original = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build",
            "transport" to "terminal", "canAttach" to true, "terminalGeneration" to "a".repeat(64))
        val replacement = JSONObject(original.toString()).put("terminalGeneration", "b".repeat(64))
        model.open(original)
        wire.reply(model, "terminal:open", "old-view")
        val oldDraftKey = model.draftKey
        model.drafts[oldDraftKey] = "only for the original build"
        model.leaveForeground()

        val reconnected = attachSocket(model)
        model.refresh()
        reconnected.reply(model, "inventory", obj("sessions" to JSONArray().put(replacement)))
        assertEquals("", model.current)
        assertEquals("The session changed while offline.", model.status)
        assertTrue(reconnected.sent.none { it.optString("method") == "terminal:open" })
        assertEquals("only for the original build", model.drafts[oldDraftKey])

        model.open(replacement)
        val request = reconnected.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
        assertEquals("b".repeat(64), request.getString(4))
        assertFalse(model.drafts.containsKey(model.draftKey))

        reconnected.reply(model, "terminal:open", "reviewed-replacement")
        val currentDraftKey = model.draftKey
        model.drafts[currentDraftKey] = "reviewed replacement draft"
        model.leaveForeground()
        val sameSession = attachSocket(model)
        model.refresh()
        sameSession.reply(model, "inventory", obj("sessions" to JSONArray().put(JSONObject(replacement.toString()))))
        val reopened = sameSession.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
        assertEquals("b".repeat(64), reopened.getString(4))
        assertEquals(currentDraftKey, model.draftKey)
        assertEquals("reviewed replacement draft", model.drafts[model.draftKey])
    }

    @Test fun monitorRequiresPermissionAndASavedOrigin() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        try {
            assertNull(service.onBind(null))
            assertEquals(Service.START_NOT_STICKY, service.onStartCommand(null, 0, 1))
            model.keys.prefs.edit().putString("monitor", origin).commit()
            shadowOf(manager).setNotificationsEnabled(false)
            assertEquals(Service.START_NOT_STICKY, service.onStartCommand(Intent(), 0, 2))
            assertFalse(model.keys.prefs.contains("monitor"))
            assertTrue(manager.activeNotifications.isEmpty())
        } finally {
            controller.destroy()
        }
    }

    @Test fun monitorStartupPromotesBeforeStoppingWhenTheRequestIsNoLongerValid() {
        for ((savedOrigin, permission, action) in listOf(
            Triple(null, true, null),
            Triple("", true, null),
            Triple(origin, false, null),
            Triple(origin, true, "stop")
        )) {
            val controller = Robolectric.buildService(AlertService::class.java).create()
            val service = controller.get()
            val manager = service.getSystemService(NotificationManager::class.java)
            val lifecycle = shadowOf(service)
            model.keys.prefs.edit().putString("monitor", savedOrigin).commit()
            shadowOf(manager).setNotificationsEnabled(permission)
            try {
                assertEquals(Service.START_NOT_STICKY, service.onStartCommand(Intent().setAction(action), 0, 1))
                assertEquals(1, lifecycle.lastForegroundNotificationId)
                assertNull(lifecycle.lastForegroundNotification)
                assertTrue(lifecycle.isForegroundStopped)
                assertTrue(lifecycle.notificationShouldRemoved)
                assertTrue(lifecycle.isStoppedBySelf)
                assertTrue(manager.activeNotifications.isEmpty())
                assertFalse(model.keys.prefs.contains("monitor"))
            } finally {
                controller.destroy()
            }
        }
    }

    @Test fun monitorReconnectsAndClearsThePreviousDesktopsNotificationsWhenSwitching() {
        val prefs = model.keys.prefs
        val nextOrigin = "https://other.tail.ts.net:443"
        val attempts = mutableListOf<Pair<String, WebSocketListener>>()
        val wire = TestSocket()
        var cancelled = 0
        val socket = object : WebSocket by wire {
            override fun cancel() { cancelled++ }
        }
        val service = AlertService { _, _, policy, listener ->
            listener.bindCredentialRevocation {
                prefs.edit().remove("device.${policy.origin}").apply()
                true
            }
            attempts.add(policy.origin to listener)
            socket
        }
        val controller = ServiceController.of(service, Intent()).create()
        val manager = service.getSystemService(NotificationManager::class.java)
        val main = shadowOf(Looper.getMainLooper())
        val alert = obj("id" to "same-id", "generation" to "v1", "kind" to "review")
        fun start(address: String) {
            prefs.edit().putString("monitor", address).apply()
            assertEquals(Service.START_STICKY, service.onStartCommand(null, 0, 1))
        }
        fun snapshot(listener: WebSocketListener, vararg rows: JSONObject) {
            listener.onMessage(socket, obj("event" to "alerts:snapshot", "items" to JSONArray(rows.toList())).toString())
            main.idle()
        }
        fun alerts() = manager.activeNotifications.filter { it.id != 1 }
        try {
            start(origin)
            start(origin)
            val first = attempts.single().second
            first.onMessage(socket, "invalid JSON")
            first.onMessage(socket, obj("event" to "alerts:snapshot").toString())
            first.onMessage(socket, obj("event" to "inventory:updated", "items" to JSONArray().put(alert)).toString())
            main.idle()
            assertFalse(prefs.contains("baseline.$origin"))
            snapshot(first)
            snapshot(first, alert)
            assertEquals(origin, shadowOf(alerts().single().notification.contentIntent).savedIntent.getStringExtra("origin"))
            first.onFailure(socket, java.io.IOException("lost network"), null)
            main.idle()
            main.idleFor(1000, TimeUnit.MILLISECONDS)
            assertEquals(listOf(origin, origin), attempts.map { it.first })
            snapshot(attempts.last().second, alert)
            assertEquals(1, alerts().size)

            start(nextOrigin)
            assertEquals(nextOrigin, attempts.last().first)
            assertTrue(cancelled > 0)
            assertTrue(alerts().isEmpty())
            first.onFailure(socket, java.io.IOException("late offline event"), null)
            snapshot(first, alert)
            assertTrue(alerts().isEmpty())
            snapshot(attempts.last().second)
            snapshot(attempts.last().second, alert)
            assertEquals(nextOrigin, shadowOf(alerts().single().notification.contentIntent).savedIntent.getStringExtra("origin"))

            prefs.edit().putString("device.$nextOrigin", "fixture").apply()
            attempts.last().second.onClosing(socket, 4001, "revoked")
            main.idle()
            main.idleFor(60, TimeUnit.SECONDS)
            assertEquals(3, attempts.size)
            assertFalse(prefs.contains("device.$nextOrigin"))
            assertFalse(prefs.contains("monitor"))
            assertTrue(manager.activeNotifications.isEmpty())
            assertTrue(wire.sent.isEmpty())
        } finally {
            controller.destroy()
        }
    }

    @Test fun monitorWaitsForVpnAndBackingOffDoesNotCreateAPollingSocket() {
        val prefs = model.keys.prefs
        val address = "http://100.64.0.1:43127"
        val main = shadowOf(Looper.getMainLooper())
        val wire = TestSocket()
        var attempts = 0
        val service = AlertService { _, _, policy, _ ->
            assertEquals(address, policy.origin)
            if (++attempts < 3) throw VpnRequired()
            wire
        }
        val controller = ServiceController.of(service, Intent()).create()
        val manager = service.getSystemService(NotificationManager::class.java)
        try {
            prefs.edit().putString("monitor", address).putString("device.$address", "fixture").apply()
            assertEquals(Service.START_STICKY, service.onStartCommand(null, 0, 1))
            assertEquals("Waiting for Tailscale…", manager.activeNotifications.single().notification.extras.getCharSequence(Notification.EXTRA_TEXT))
            main.idleFor(999, TimeUnit.MILLISECONDS)
            assertEquals(1, attempts)
            main.idleFor(1, TimeUnit.MILLISECONDS)
            assertEquals(2, attempts)
            main.idleFor(1999, TimeUnit.MILLISECONDS)
            assertEquals(2, attempts)
            main.idleFor(1, TimeUnit.MILLISECONDS)
            assertEquals(3, attempts)
            assertEquals("fixture", prefs.getString("device.$address", null))
            assertTrue(wire.sent.isEmpty())
            assertEquals(Service.START_NOT_STICKY, service.onStartCommand(Intent().setAction("stop"), 0, 2))
            main.idleFor(60, TimeUnit.SECONDS)
            assertEquals(3, attempts)
            assertFalse(prefs.contains("monitor"))
        } finally {
            controller.destroy()
        }
    }

    @Test fun reconnectStopsMonitoringIfNotificationPermissionWasRevokedWhileOffline() {
        val prefs = model.keys.prefs
        val main = shadowOf(Looper.getMainLooper())
        val wire = TestSocket()
        var attempts = 0
        lateinit var listener: CompanionSocketListener
        val service = AlertService { _, _, _, incoming ->
            attempts++
            listener = incoming
            wire
        }
        val controller = ServiceController.of(service, Intent()).create()
        val manager = service.getSystemService(NotificationManager::class.java)
        try {
            prefs.edit().putString("monitor", origin).apply()
            assertEquals(Service.START_STICKY, service.onStartCommand(null, 0, 1))
            assertEquals(1, attempts)
            listener.onFailure(wire, java.io.IOException("lost network"), null)
            main.idle()
            shadowOf(manager).setNotificationsEnabled(false)
            main.idleFor(60, TimeUnit.SECONDS)
            assertEquals("Permission denial must stop the pending reconnect", 1, attempts)
            assertFalse(prefs.contains("monitor"))
            assertTrue(manager.activeNotifications.isEmpty())
            assertTrue(wire.sent.isEmpty())
        } finally {
            controller.destroy()
        }
    }

    @Test fun receiveOnlyServiceReconcilesPrivateAlertsWithoutRepeatingThem() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        shadowOf(manager).setNotificationsEnabled(true)
        fun snapshot(vararg ids: String) {
            val items = JSONArray(ids.map { obj("id" to it, "kind" to it.substringBefore("-"),
                "generation" to "v1", "target" to "sensitive-session", "detail" to "private prompt") })
            service.sync(obj("event" to "alerts:snapshot", "items" to items))
        }
        fun active() = manager.activeNotifications.filter { it.id != 1 }
        snapshot("input-1")
        assertTrue(active().isEmpty())
        for (kind in listOf("review", "completion", "input", "failure")) {
            snapshot("input-1", "$kind-2")
            val entry = active().single()
            assertEquals("$kind-2:v1", entry.tag)
            assertEquals(kind, entry.notification.channelId)
            assertEquals(Notification.VISIBILITY_PRIVATE, entry.notification.visibility)
            assertFalse(entry.notification.extras.toString().contains("sensitive-session"))
            assertFalse(entry.notification.extras.toString().contains("private prompt"))
            assertTrue(entry.notification.actions.isNullOrEmpty())
            val intent = shadowOf(entry.notification.contentIntent).savedIntent
            assertEquals("$kind-2:v1", intent.getStringExtra("alert"))
            assertEquals(kind, intent.getStringExtra("kind"))
            manager.cancel(entry.tag, entry.id)
            snapshot("input-1", "$kind-2")
            assertTrue(active().isEmpty())
        }
        manager.getNotificationChannel("input").let {
            it.importance = NotificationManager.IMPORTANCE_NONE
            manager.createNotificationChannel(it)
        }
        snapshot("review-3", "failure-4")
        assertEquals(3, active().single().id)
        assertEquals("review", active().single().notification.channelId)
        snapshot("failure-4")
        assertEquals(3, active().single().id)
        assertEquals("failure", active().single().notification.channelId)
        snapshot()
        assertTrue(active().isEmpty())
        snapshot("completion-5")
        assertEquals(1, active().size)
        service.onStartCommand(Intent().setAction("stop"), 0, 1)
        assertTrue(manager.activeNotifications.isEmpty())
        controller.destroy()
    }

    @Test fun truncatedAlertSnapshotsDoNotResolveOrRepeatAnOmittedReview() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        shadowOf(manager).setNotificationsEnabled(true)
        val review = obj("id" to "review-1", "kind" to "review", "generation" to "current")
        fun snapshot(truncated: Boolean, vararg rows: JSONObject) {
            service.sync(obj("items" to JSONArray(rows.toList()), "truncated" to truncated))
        }
        fun reviewPosted() = manager.activeNotifications.any { it.tag == "review-1:current" }
        try {
            snapshot(false)
            snapshot(false, review)
            assertTrue(reviewPosted())
            snapshot(true)
            assertTrue(reviewPosted())
            manager.cancel("review-1:current", 2)
            snapshot(true, review)
            assertFalse(reviewPosted())
            snapshot(false)
            snapshot(false, review)
            assertTrue(reviewPosted())
        } finally {
            controller.destroy()
        }
    }

    @Test fun invalidMonitorCredentialStopsTheServiceWithoutRetrying() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val prefs = model.keys.prefs
        prefs.edit().putString("monitor", origin).apply()
        try {
            service.onStartCommand(Intent(), 0, 1)
            assertTrue(shadowOf(service).isStoppedBySelf)
            assertFalse(prefs.contains("monitor"))
        } finally { controller.destroy() }
    }

    @Test fun monitoringIgnoresRevocationOfASupersededCredentialAndStopsOnPermissionLoss() {
        val prefs = model.keys.prefs
        prefs.edit().putString("monitor", origin).putString("device.$origin", "new").apply()
        val attempts = mutableListOf<CompanionSocketListener>()
        val service = AlertService { _, _, _, listener ->
            listener.bindCredentialRevocation { true }
            attempts.add(listener)
            TestSocket()
        }
        val controller = ServiceController.of(service, Intent()).create()
        val manager = service.getSystemService(NotificationManager::class.java)
        try {
            service.onStartCommand(null, 0, 1)
            attempts.single().onClosing(TestSocket(), 4001, "older credential")
            shadowOf(Looper.getMainLooper()).idleFor(2, TimeUnit.SECONDS)
            assertEquals(2, attempts.size)
            assertTrue(prefs.contains("monitor"))
            shadowOf(manager).setNotificationsEnabled(false)
            service.sync(obj("items" to JSONArray()))
            assertTrue(manager.activeNotifications.isEmpty())
            assertFalse(prefs.contains("monitor"))
        } finally { controller.destroy() }
    }

    @Test fun anOrphanSummaryIsRemovedAndMissingTextIsRebuiltFromLiveEvidence() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        fun postEmptyGroup() = manager.notify(3, Notification.Builder(service, "review")
            .setSmallIcon(R.drawable.ic_companion).build())
        try {
            postEmptyGroup()
            service.sync(obj("truncated" to true, "items" to JSONArray()))
            assertTrue(manager.activeNotifications.none { it.id == 3 })
            val rows = JSONArray(listOf("one", "two").map { obj("id" to it, "generation" to "g", "kind" to "review") })
            service.sync(obj("items" to rows))
            postEmptyGroup()
            service.sync(obj("items" to rows))
            val group = manager.activeNotifications.single { it.id == 3 }.notification
            assertEquals("Pending updates · 2", group.extras.getCharSequence(Notification.EXTRA_TEXT))
            service.sync(obj("items" to rows.put(obj("id" to "three", "kind" to "other"))))
            assertTrue(manager.activeNotifications.none { it.id == 2 })
        } finally { controller.destroy() }
    }

    @Test fun summaryPresentationTracksPartialEvidenceAndUnavailableChannels() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        fun snapshot(vararg kinds: String, partial: Boolean = false) {
            service.sync(obj("items" to JSONArray(kinds.mapIndexed { i, kind ->
                obj("id" to i.toString(), "generation" to "1", "kind" to kind)
            }), "truncated" to partial))
        }
        fun group() = manager.activeNotifications.single { it.id == 3 }.notification
        fun destination() = shadowOf(group().contentIntent).savedIntent.getStringExtra("kind")
        try {
            snapshot(partial = true)
            snapshot("review", "review", "review")
            assertEquals(REVIEW_SUMMARY_KIND, destination())
            snapshot("review", "review", "review")
            assertEquals(REVIEW_SUMMARY_KIND, destination())
            snapshot("review", "review", partial = true)
            assertEquals("inbox", destination())
            assertEquals("Pending updates · 2", group().extras.getCharSequence(Notification.EXTRA_TEXT))
            snapshot(partial = true)
            assertEquals("inbox", destination())
            snapshot("review", "review")
            assertEquals(REVIEW_SUMMARY_KIND, destination())
            manager.deleteNotificationChannel("review")
            snapshot("review", "review")
            assertFalse(manager.activeNotifications.any { it.id == 3 })
            snapshot("unknown")
            snapshot("unknown", "monitor")
            assertTrue(manager.activeNotifications.all { it.id == 1 })
        } finally { controller.destroy() }
    }

    @Test fun groupedNotificationsRouteReviewsAndKeepMixedGroupsInTheInbox() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        shadowOf(manager).setNotificationsEnabled(true)
        fun snapshot(vararg alerts: Pair<String, String>) = service.sync(obj("items" to JSONArray(alerts.map { (id, kind) ->
            obj("id" to id, "kind" to kind, "generation" to "v1", "target" to "private-session")
        })))
        fun summary() = manager.activeNotifications.single { it.id != 1 }.notification
        try {
            snapshot()
            snapshot("one" to "review", "two" to "review")
            assertEquals("Pending updates · 2", summary().extras.getCharSequence(Notification.EXTRA_TEXT))
            assertEquals(Notification.VISIBILITY_PRIVATE, summary().visibility)
            assertFalse(summary().extras.toString().contains("private-session"))
            assertTrue(summary().actions.isNullOrEmpty())
            val reviewTap = shadowOf(summary().contentIntent).savedIntent
            assertEquals("summary", reviewTap.getStringExtra("alert"))
            assertEquals("review-summary", reviewTap.getStringExtra("kind"))

            snapshot("two" to "review", "three" to "review", "four" to "input")
            assertEquals("Pending updates · 3", summary().extras.getCharSequence(Notification.EXTRA_TEXT))
            assertEquals("inbox", shadowOf(summary().contentIntent).savedIntent.getStringExtra("kind"))
        } finally {
            controller.destroy()
        }
    }

    @Test fun dismissedSummaryStaysDismissedAcrossReconnectAndResolution() {
        val controller = Robolectric.buildService(AlertService::class.java).create()
        val service = controller.get()
        val manager = service.getSystemService(NotificationManager::class.java)
        shadowOf(manager).setNotificationsEnabled(true)
        fun snapshot(vararg ids: String) = service.sync(obj("items" to JSONArray(ids.map { id ->
            obj("id" to id, "kind" to id.substringBefore('-'), "generation" to "v1")
        })))
        fun summaryPosted() = manager.activeNotifications.any { it.id == 3 }
        try {
            snapshot("input-baseline")
            snapshot("input-baseline", "review-one", "review-two")
            assertTrue(summaryPosted())
            manager.cancel(3)
            snapshot("input-baseline", "review-one", "review-two")
            assertFalse(summaryPosted())
            snapshot("review-one", "review-two")
            assertFalse("Resolving an unrelated baseline alert must not repost a dismissed group", summaryPosted())
            snapshot("review-one")
            assertFalse("Resolving a grouped alert must not repost a dismissed group", summaryPosted())
            snapshot("review-one", "input-new", "review-new")
            val newSummary = manager.activeNotifications.single { it.id == 3 }.notification
            assertEquals("Pending updates · 2", newSummary.extras.getCharSequence(Notification.EXTRA_TEXT))
        } finally {
            controller.destroy()
        }
    }

    @Test fun previewsRequireSameTailnetHostAndIsolatedPort() {
        assertNotNull(previewUri(origin, "https://desk.tail.ts.net:8443/path"))
        listOf("http://desk.tail.ts.net:8443", "https://other.ts.net:8443", origin, "https://desk.tail.ts.net",
            "https://user@desk.tail.ts.net:8443", "https://desk.tail.ts.net:65536",
            "https://desk.tail.ts.net:8443/path\\file", "javascript:alert(1)").forEach { assertNull(previewUri(origin, it)) }
    }

    @Test fun ignoresOtherHandlesAndDuplicateTerminalFrames() {
        model.handle = "active"
        fun frame(id: String, sequence: Int) = model.receive(obj("event" to "terminal:data",
            "value" to obj("id" to id, "sequence" to sequence, "data" to "A")))
        frame("other", 1)
        assertEquals("", model.transcript)
        frame("active", 1)
        frame("active", 1)
        frame("active", 3)
        assertEquals("A", model.transcript)
        assertFalse(model.control)
        model.receive(obj("event" to "terminal:state", "value" to obj("id" to "active", "canControl" to true)))
        assertTrue(model.control)
        model.receive(obj("event" to "terminal:exit", "value" to obj("id" to "active")))
        assertFalse(model.control)
        assertEquals("", model.handle)
    }

    @Test fun terminalGeometryChangesRefreshTheSnapshotForTheCurrentObserver() {
        val wire = attachSocket(model)
        model.open(obj("key" to "desk/tmux:alpha", "hostId" to "desk", "id" to "alpha"))
        wire.reply(model, "terminal:open", "current-terminal")
        wire.reply(model, "terminal:ready", obj("text" to "Before resize", "sequence" to 3,
            "state" to obj("cols" to 80, "rows" to 24, "canControl" to false)))
        fun state(handle: String) = model.receive(obj("event" to "terminal:state", "value" to obj(
            "id" to handle, "cols" to 40, "rows" to 14, "canControl" to false)))
        state("unrelated-terminal")
        assertTrue(wire.sent.isEmpty())
        state("current-terminal")
        state("current-terminal")
        val request = wire.sent.single()
        assertEquals("terminal:ready", request.getString("method"))
        assertEquals("current-terminal", request.getJSONArray("args").getString(0))
        wire.reply(model, "terminal:ready", obj("text" to "After resize", "sequence" to 4,
            "state" to obj("cols" to 40, "rows" to 14, "canControl" to false)))
        assertEquals("After resize", model.transcript)
        assertFalse(model.control)
    }

    @Test fun staleOrForeignChatFramesCannotUndoNewerState() {
        val events = JSONArray()
        for ((index, type) in listOf("message.completed", "tool.started", "tool.completed", "error").withIndex()) {
            events.put(obj("sequence" to index + 1, "type" to type, "data" to obj("text" to "answer",
                "name" to "read", "input" to "file", "output" to "contents", "message" to "unavailable")))
        }
        model.handle = "a"
        val page = obj("id" to "a", "cursor" to 4, "events" to events, "session" to obj("activeTurnId" to "one"),
            "pendingRequests" to JSONArray().put(obj("requestId" to "1")))
        model.receive(obj("event" to "chat:events", "value" to page))
        model.receive(obj("event" to "chat:events", "value" to page))
        model.receive(obj("event" to "chat:events", "value" to obj("id" to "b", "cursor" to 12)))
        model.page(obj("cursor" to 1))
        assertEquals(1, model.requests.size)
        assertEquals("one", model.turn)
        assertEquals(1, model.transcript.lines().count { it == "answer" })
        assertTrue(model.transcript.contains("contents"))
        model.detach()
        assertEquals("", model.transcript)
        assertTrue(model.requests.isEmpty())
    }

    @Test fun intentCannotSelectAnUnknownOriginOrExecuteReview() {
        model.address = origin
        model.handle = "original"
        model.route(Intent())
        model.route(Intent().putExtra("origin", origin).putExtra("alert", "a:b"))
        assertEquals("original", model.handle)
        model.keys.prefs.edit().putStringSet("origins", setOf(origin)).commit()
        model.connected = true
        model.route(Intent().putExtra("origin", origin).putExtra("kind", "review").putExtra("alert", "a:b"))
        assertEquals("CENTCOM", model.tab)
        assertEquals("a:b", model.alert)
        assertEquals("", model.handle)
        assertFalse(model.control)
        assertTrue(model.pending.isEmpty())
        model.receive(obj("event" to "centcom:updated", "value" to obj("directives" to JSONArray()
            .put(obj("state" to "pending")).put(obj("state" to "denied")))))
        assertEquals(1, model.pending.size)
    }

    @Test fun nativeMarkdownKeepsCodeAndUntrustedHtmlAsText() {
        val value = chatText("# Review\n- safe\n~~~\n<b>sample</b>\n~~~\nplain")
        assertEquals("Review\n• safe\n<b>sample</b>\nplain\n", value.text)
        assertEquals(2, value.spanStyles.size)
    }

    @Test fun retainsOnlyBoundedScrollbackAndIgnoresControlPayloads() {
        val screen = TerminalScreen(8, 3)
        screen.write("1234\u001b[s\u001b[3;1Habc\u001b[uXYZ")
        assertTrue(screen.render().startsWith("1234XYZ"))
        screen.write("\u001b[2J\u001b[H\u001b[2B\u001b[2C\u001b[1A\u001b[1D\u001b[2G\u001b[1d1\u00082")
        assertEquals(" 2", screen.render())
        repeat(1700) { screen.write("\r\nrow$it") }
        assertTrue(screen.render().lines().size <= 1503)
        assertFalse(screen.render().contains("row0"))
        screen.write("\u001b[3J\u001b[H\u001b]8;secret\u001b\\done")
        assertEquals("done", screen.render())
    }

    @Test fun handlesSplitControlStringsAccentsWideWrapAndAlternateBuffer() {
        val screen = TerminalScreen(5, 3)
        screen.write("Cafe\u0301\u001b[31m\u001b]title")
        screen.write(" hidden\u0007界\u007f")
        assertEquals("Cafe\u0301\n界", screen.render())
        screen.write("\u001b[?47h1\r\n2\r\n3\r\n4")
        assertEquals("2\n3\n4", screen.render())
        screen.write("\u001b[?47l\u001b[?25h\u001b[1;2f\u001b[1K")
        assertEquals("  fe\u0301\n界", screen.render())
        screen.write("\u001b[H\u001b[0J\u001b[?1047h한😀\u001b[?1047l")
        assertEquals("", screen.render())
        screen.write("\u001b[?25;2004h")
        assertEquals("\u001b[200~first\rsecond\u001b[201~", screen.paste("first\r\nsecond"))
        screen.write("\u001bc")
        assertEquals("first\rsecond", screen.paste("first\nsecond"))
    }
}
