package com.agentc2.companion

import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.lifecycle.ViewModelProvider
import org.json.JSONArray
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w360dp-h760dp-xxhdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class NativeScreenTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    private fun capture(name: String) {
        val root = compose.activity.window.decorView
        compose.waitForIdle()
        val image = android.graphics.Bitmap.createBitmap(root.width, root.height, android.graphics.Bitmap.Config.ARGB_8888)
        compose.runOnIdle { root.draw(android.graphics.Canvas(image)) }
        val directory = java.io.File("build/reports/native").apply { mkdirs() }
        java.io.File(directory, "$name.png").outputStream().use {
            image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)
        }
    }

    @Test fun sessionToolsShowOnlyAdvertisedActionsAndKeepObserversReadOnly() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        compose.runOnIdle {
            model.paired = true
            model.selected = obj("id" to "hq-0123456789ab", "key" to "build/tmux:hq-0123456789ab", "hostId" to "build",
                "hostName" to "Build", "title" to "alpha", "worktreeOperation" to "1".repeat(32))
            model.handle = "read-only"
            model.bootstrap = obj("settings" to obj("hosts" to JSONArray().put(obj("id" to "build", "name" to "Build", "kind" to "ssh"))),
                "capabilities" to JSONArray(listOf("sitrep:preview", "sitrep:launch", "sitrep:cancel",
                    "flash:list", "flash:decide", "diff:files")))
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Flash Traffic").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("Send SitRep").performScrollTo().performClick()
        compose.onNodeWithText("Review handoff").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("Launch recipient").assertDoesNotExist()
        compose.onNodeWithText("Cancel handoff").performScrollTo().performClick()
        compose.onNodeWithText("Review handoff").assertDoesNotExist()
        compose.runOnIdle { model.bootstrap = obj() }
        compose.onNodeWithText("Flash Traffic").assertDoesNotExist()
        compose.onNodeWithText("Send SitRep").assertDoesNotExist()
    }

    @Test fun notificationChoosesThePendingAutomationAndRejectsChangedGenerations() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val state = obj("revision" to "revision-a", "config" to obj("authority" to "gated"),
            "status" to "idle", "automations" to JSONArray().put(
            obj("id" to "event-1", "generation" to "a", "state" to "proposed", "title" to "Schedule daily report",
                "rationale" to "Send the build status to the morning shift.")))
        compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("centcom:state")))
            model.tab = "CENTCOM"
            model.alert = "event-1:a"
            model.receive(obj("event" to "centcom:updated", "value" to state))
        }
        compose.onNodeWithText("apply").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("Schedule daily report").assertIsDisplayed()
        compose.onNodeWithText("Review evidence").performScrollTo().performClick()
        compose.onNodeWithText("Hide evidence").performClick()
        capture("automation")
        compose.onNodeWithText("Confirm").assertDoesNotExist()
        compose.onNodeWithText("apply").performClick()
        compose.onNodeWithText("Confirm").assertIsDisplayed()
        compose.runOnIdle {
            model.alert = "event-1:old"
            model.receive(obj("event" to "centcom:updated", "value" to obj("revision" to "revision-b",
                "automations" to state.getJSONArray("automations"))))
        }
        compose.onNodeWithText("Confirm").assertDoesNotExist()
        compose.onNodeWithText("Review changed or resolved. Check the current list.").assertExists()
    }

    @Test fun opensReviewsWithoutTakingControlOrSendingDecisions() {
        capture("pairing")
        compose.onNode(hasSetTextAction()).performTextReplacement("http://example.com")
        compose.onNodeWithText("Connect").performClick()
        compose.onNodeWithText("Use a private Tailscale address or pairing link.").assertExists()
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        compose.runOnIdle {
            model.status = ""
            model.address = "https://fixture.ts.net:443"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("alerts:stream", "centcom:state")))
            model.inventory = obj("sessions" to JSONArray(listOf("build", "docs").map { host ->
                obj("key" to "$host/tmux:alpha", "title" to "alpha", "hostName" to host, "provider" to "codex",
                    "state" to "live", "cwd" to "/project")
            }))
            model.commander = obj("revision" to "review-1", "status" to "idle", "config" to obj("authority" to "gated"),
                "directives" to JSONArray().put(obj("id" to "review", "state" to "pending",
                    "summary" to "Run the release checks", "rationale" to "Verify the candidate before review.",
                    "params" to obj("operation" to "unit.send", "input" to obj("key" to "build/tmux:alpha", "text" to "npm test")))))
            model.paired = true
        }
        compose.onAllNodesWithText("alpha").assertCountEquals(2)
        capture("sessions")
        compose.onNode(hasSetTextAction()).performTextReplacement("docs")
        compose.onAllNodesWithText("alpha").assertCountEquals(1)
        compose.onNodeWithText("Attention").performClick()
        compose.onNodeWithText("Enable live alerts").assertIsDisplayed()
        compose.onNodeWithText("CENTCOM").performClick()
        compose.onNodeWithText("Directives").performClick()
        compose.onNodeWithText("build/tmux:alpha").assertExists()
        compose.onNodeWithText("npm test").assertExists()
        compose.onNodeWithText("approve").performScrollTo()
        capture("directive")
        compose.onNodeWithText("approve").performClick()
        compose.onNodeWithText("Confirm").assertExists()
        compose.runOnIdle { model.commander = obj("revision" to "review-2", "directives" to JSONArray()) }
        compose.onNodeWithText("Confirm").assertDoesNotExist()
        compose.onNodeWithText("No Directives").assertExists()
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Hosts & presets").assertExists()
        compose.onNodeWithText("Sessions").performClick()
        compose.onAllNodesWithText("alpha").assertCountEquals(1)
    }
}
