package com.agentc2.companion

import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Robolectric
import android.os.Bundle
import androidx.lifecycle.ViewModelProvider
import org.json.JSONArray
import java.io.File
import org.json.JSONObject

@RunWith(RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [29, 33, 35])
class MainActivityTest {
    @Test fun onResumeRefreshesAndRestorationBoundsDraftsAcrossSessions() {
        val first = Robolectric.buildActivity(MainActivity::class.java).setup()
        val old = ViewModelProvider(first.get())[CompanionModel::class.java]
        val wire = attachSocket(old)
        old.keys.prefs.edit().putStringSet("origins", setOf(old.address)).apply()
        first.newIntent(android.content.Intent().putExtra("origin", old.address))
        assertEquals(1, wire.sent.count { it.getString("method") == "inventory" })
        first.pause().resume()
        assertEquals(2, wire.sent.count { it.getString("method") == "inventory" })
        old.query = "x".repeat(600)
        old.address = "not a desktop"
        old.selected = obj("key" to "current")
        old.drafts["large"] = "x".repeat(225000)
        old.drafts["empty"] = ""
        old.drafts[old.draftKey] = "keep active draft"
        val key = old.draftKey
        val bundle = Bundle()
        first.pause().saveInstanceState(bundle).stop().destroy()
        val second = Robolectric.buildActivity(MainActivity::class.java).setup(bundle)
        try {
            val restored = ViewModelProvider(second.get())[CompanionModel::class.java]
            assertFalse(restored.pins)
            assertEquals(512, restored.query.length)
            assertEquals(mapOf(key to "keep active draft"), restored.drafts.toMap())
        } finally { second.pause().stop().destroy() }
    }

    @Test fun activityStateRestoresTheDraftAndWaitsForTheExactObserverIdentity() {
        val origin = "https://desk.tail.ts.net:443"
        val app = RuntimeEnvironment.getApplication()
        app.getSharedPreferences("MainActivity", 0).edit().putString("origin", origin).commit()
        val row = obj("key" to "desk/tmux:build", "hostId" to "desk", "transport" to "chat",
            "chatSessionId" to "chat-0123456789abcdef0123456789abcdef")
        val first = Robolectric.buildActivity(MainActivity::class.java).setup()
        val old = ViewModelProvider(first.get())[CompanionModel::class.java]
        attachSocket(old)
        old.tab = "Attention"
        old.query = "build"
        old.pins = true
        old.open(row)
        val draftKey = old.draftKey
        old.drafts[draftKey] = "Review the pending changes"
        app.getSharedPreferences("unresolved-chat", 0).edit().putString(draftKey, "pending-id").commit()
        val bundle = Bundle()
        first.pause().saveInstanceState(bundle).stop().destroy()

        val changedSession = bundle.deepCopy()
        val second = Robolectric.buildActivity(MainActivity::class.java).setup(bundle)
        try {
            val restored = ViewModelProvider(second.get())[CompanionModel::class.java]
            assertEquals("Attention", restored.tab)
            assertEquals("build", restored.query)
            assertTrue(restored.pins)
            assertEquals("Review the pending changes", restored.drafts[draftKey])
            assertNull(restored.selected)
            val wire = attachSocket(restored)
            restored.refresh()
            wire.reply(restored, "inventory", obj("sessions" to JSONArray().put(row)))
            val open = wire.sent.single { it.getString("method") == "chat:open" }.getJSONArray("args")
            assertEquals(row.getString("chatSessionId"), open.getString(0))
            assertEquals("desk", open.getString(1))
            wire.reply(restored, "chat:open", "restored-observer")
            assertTrue(restored.unresolved)
            assertFalse(restored.control)
            assertTrue(wire.sent.none { it.getString("method") == "chat:submit" })
        } finally {
            second.pause().stop().destroy()
        }

        val third = Robolectric.buildActivity(MainActivity::class.java).setup(changedSession)
        try {
            val restored = ViewModelProvider(third.get())[CompanionModel::class.java]
            val wire = attachSocket(restored)
            restored.refresh()
            val replacement = JSONObject(row.toString()).put("chatSessionId", "chat-abcdef0123456789abcdef0123456789")
            wire.reply(restored, "inventory", obj("sessions" to JSONArray().put(replacement)))
            assertNull(restored.selected)
            assertEquals("The session changed while offline.", restored.status)
            assertEquals("Review the pending changes", restored.drafts[draftKey])
            assertTrue(wire.sent.none { it.getString("method") == "chat:open" })
        } finally {
            third.pause().stop().destroy()
        }
    }

    @Test fun oldAddressBookSurvivesWithoutImportingBrowserAuthority() {
        val app = RuntimeEnvironment.getApplication()
        val origin = "https://desktop.tail.ts.net:443"
        app.getSharedPreferences("MainActivity", 0).edit().putString("origin", origin).commit()
        val model = CompanionModel(app)
        assertEquals(origin, model.address)
        assertNull(model.keys.read(origin))
        model.connect("https://untrusted.example")
        assertFalse(model.connected)
        assertFalse(model.paired)
        assertTrue(model.status.contains("Tailscale"))
        model.call("terminal:write", "bad", "input")
        assertTrue(model.status.contains("Offline"))
    }

    @Test fun nativeReadyAndIncrementalOutputUseTheDeployedWireFixture() {
        val fixture = JSONObject(File("../../tests/fixtures/companion-terminal-v1.json").readText())
        val ready = fixture.getJSONObject("readyReply").getJSONObject("result")
        val screen = TerminalScreen(100, 30)
        ready.getString("text").forEach { screen.write(it.toString()) }
        assertTrue(screen.render().contains("HQ_PHONE_OUTPUT"))
        screen.write(fixture.getJSONObject("liveData").getJSONObject("value").getString("data"))
        assertTrue(screen.render().contains("NEXT_OUTPUT"))
        screen.write("\u001b]52;c;PRIVATE\u0007")
        assertFalse(screen.render().contains("PRIVATE"))
    }
}
