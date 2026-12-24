package com.agentc2.companion

import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import java.io.File
import org.json.JSONObject

@RunWith(RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [29, 33, 35])
class MainActivityTest {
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
