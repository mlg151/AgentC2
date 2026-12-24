package com.agentc2.companion

import android.app.Notification
import android.app.NotificationManager
import android.content.Intent
import org.robolectric.Robolectric
import org.robolectric.Shadows.shadowOf
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [29, 33, 36])
class NativeProtocolTest {
    private val origin = "https://desk.tail.ts.net:443"
    private val model by lazy { CompanionModel(RuntimeEnvironment.getApplication()) }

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
        snapshot("review-3", "failure-4")
        assertEquals(3, active().single().id)
        snapshot("review-3")
        assertEquals(3, active().single().id)
        snapshot()
        assertTrue(active().isEmpty())
        snapshot("completion-5")
        assertEquals(1, active().size)
        service.onStartCommand(Intent().setAction("stop"), 0, 1)
        assertTrue(manager.activeNotifications.isEmpty())
        controller.destroy()
    }

    @Test fun previewsRequireSameTailnetHostAndIsolatedPort() {
        assertNotNull(previewUri(origin, "https://desk.tail.ts.net:8443/path"))
        listOf("http://desk.tail.ts.net:8443", "https://other.ts.net:8443", origin, "https://desk.tail.ts.net",
            "https://user@desk.tail.ts.net:8443", "javascript:alert(1)").forEach { assertNull(previewUri(origin, it)) }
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
}
