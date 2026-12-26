package com.agentc2.companion

import androidx.activity.compose.setContent
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.semantics.SemanticsActions
import androidx.lifecycle.ViewModelProvider
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.shadows.ShadowDialog

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w360dp-h760dp-xxhdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class NativeScreenTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    private fun capture(name: String, window: android.view.Window = compose.activity.window) {
        val root = window.decorView
        compose.waitForIdle()
        val image = android.graphics.Bitmap.createBitmap(root.width, root.height, android.graphics.Bitmap.Config.ARGB_8888)
        compose.runOnIdle { root.draw(android.graphics.Canvas(image)) }
        val directory = java.io.File("build/reports/native").apply { mkdirs() }
        java.io.File(directory, "$name.png").outputStream().use {
            image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)
        }
    }

    @Test @Config(sdk = [29])
    fun monitoringOnOlderPhonesDoesNotRequireTheAndroid13PermissionPrompt() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        compose.runOnIdle {
            model.paired = true
            model.tab = "Attention"
            model.bootstrap = obj("capabilities" to JSONArray().put("alerts:stream"))
            attachSocket(model)
        }
        compose.onNodeWithText("Enable live alerts").performScrollTo().performClick()
        compose.onNodeWithText("Stop monitoring").performScrollTo().performClick()
        assertTrue(!model.monitoring)
    }

    private fun pendingConfirmation(): () -> Boolean = requireNotNull(
        compose.onNodeWithText("Confirm").fetchSemanticsNode().config[SemanticsActions.OnClick].action
    )

    @Test fun rosterRefreshStopsOnAttachAndLongOutputDoesNotJumpWhenReadingEarlierLines() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            attachSocket(model)
        }
        compose.waitForIdle()
        compose.mainClock.advanceTimeBy(12500)
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.getString("method") == "inventory" })
            model.selected = obj("id" to "demo", "key" to "desk/tmux:demo")
            model.handle = "observer"
            model.transcript = (1..120).joinToString("\n") { "Earlier line $it" }
        }
        compose.mainClock.advanceTimeBy(12500)
        val output = compose.onNodeWithText("Earlier line 1", substring = true)
        output.performTouchInput { swipeDown() }
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.getString("method") == "inventory" })
            model.transcript += "\nNewest line"
        }
        compose.onNodeWithText("Newest line", substring = true).assertExists()
    }

    @Test fun faultReviewRechecksTheSessionAndRejectsAnOldConfirmationOrUnrelatedResult() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val key = "desk/tmux:pane"
        val session = obj("hostId" to "desk", "key" to key, "id" to "pane", "loopBreaker" to true)
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = session
            model.handle = "observer"
            model.control = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("loop:review", "loop:interrupt", "loop:reset")))
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun review(id: String) {
            tap("Review current fault")
            compose.onNodeWithText("Confirm").performClick()
            compose.runOnIdle { wire.reply(model, "loop:review", obj("id" to id, "sessionKey" to key, "status" to "review")) }
        }
        val first = "a".repeat(32)
        val second = "b".repeat(32)
        tap("Review current fault")
        val stale = pendingConfirmation()
        compose.runOnIdle {
            val bootstrap = model.bootstrap
            model.bootstrap = obj()
            stale()
            model.bootstrap = bootstrap
            assertTrue(wire.sent.isEmpty())
        }
        review(first)
        compose.runOnIdle { model.control = false }
        compose.onNodeWithText("Interrupt reviewed pane").assertIsNotEnabled()
        compose.onNodeWithText("Reset reviewed fault").assertIsNotEnabled()
        compose.runOnIdle { model.control = true }
        tap("Reset reviewed fault")
        val old = pendingConfirmation()
        compose.onNodeWithText("Cancel").performClick()
        review(second)
        compose.runOnIdle { old() }
        assertTrue(wire.sent.none { it.getString("method") == "loop:reset" })
        tap("Reset reviewed fault")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle { wire.reply(model, "loop:reset", obj("id" to first, "sessionKey" to key)) }
        compose.onNodeWithText("Could not verify this terminal's fault.", substring = true).assertExists()
        tap("Review current fault")
        val confirm = pendingConfirmation()
        compose.runOnIdle {
            model.selected = JSONObject(session.toString()).put("key", "another")
            confirm()
            assertTrue(wire.sent.none { it.getString("method") == "loop:review" })
            model.selected = session
        }
        tap("Review current fault")
        compose.runOnIdle {
            attachSocket(model) { model.connected = false; false }
        }
        compose.onNodeWithText("Confirm").performClick()
        compose.onNodeWithText("Outcome unknown.", substring = true).assertDoesNotExist()
    }

    @Test fun flashDecisionsCannotBeIssuedOrReportedOnAReplacementTerminal() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "Approval")
        val request = obj("id" to "b".repeat(32), "hostId" to "build", "hostName" to "Desktop", "name" to "fixture",
            "provider" to "claude", "connected" to true, "state" to "pending", "tool" to "Edit", "action" to "Edit notes",
            "expiresAt" to System.currentTimeMillis() / 1000 + 180)
        compose.runOnIdle { model.bootstrap = obj("capabilities" to JSONArray(listOf("flash:list", "flash:decide"))) }
        compose.onNodeWithText("Tools").performClick()
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun load() {
            tap("Flash Traffic")
            compose.runOnIdle { wire.reply(model, "flash:list", JSONArray().put(request)) }
            compose.onNodeWithText("Desktop (build) / fixture").assertExists()
        }
        load()
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Deny").assertIsNotEnabled()
        compose.runOnIdle { model.connected = true; model.busy = true }
        compose.onNodeWithText("Deny").assertIsNotEnabled()
        compose.runOnIdle { model.busy = false }
        tap("Deny")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            model.handle = "replacement"
            model.busy = false
            wire.reply(model, "flash:decide", obj())
            assertTrue(!model.status.startsWith("Decision submitted"))
        }
        load()
        tap("Approve once")
        compose.runOnIdle {
            attachSocket(model) { model.connected = false; false }
        }
        compose.onNodeWithText("Confirm").performClick()
        assertTrue(!model.status.startsWith("Decision outcome unknown"))
    }

    @Test fun refreshingFlashRequestsRechecksExpirationBeforeObservation() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("flash:list"))
            attachSocket(model)
        }
        compose.onNodeWithText("Flash Traffic").performScrollTo().performClick()
        val request = obj("id" to "b".repeat(32), "hostId" to "desk", "name" to "pane", "provider" to "claude",
            "connected" to true, "state" to "pending", "expiresAt" to System.currentTimeMillis() / 1000 + 180)
        compose.runOnIdle {
            wire.reply(model, "flash:list", JSONArray().put(request))
            wire.reply(model, "inventory", obj("sessions" to JSONArray().put(obj("hostId" to "desk", "id" to "pane",
                "provider" to "claude", "managed" to true, "canAttach" to true))))
        }
        val observe = compose.onNodeWithText("Observe desk / pane")
        observe.assertIsEnabled()
        val click = requireNotNull(observe.fetchSemanticsNode().config[SemanticsActions.OnClick].action)
        compose.runOnIdle {
            model.connected = false
            click()
            model.connected = true
            request.put("expiresAt", 0)
        }
        observe.performClick()
        compose.onNodeWithText("Refresh requests").performClick()
        observe.assertIsNotEnabled()
        assertTrue(wire.sent.none { it.getString("method") == "terminal:open" })
    }

    @Test fun retryRequiresAFreshReadEvenWhenARefreshErrorHasNoMessage() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("scheduled:runs", "scheduled:retry")))
            attachSocket(model)
        }
        compose.onNodeWithText("Scheduled jobs").performScrollTo().performClick()
        compose.runOnIdle {
            wire.reply(model, "scheduled:runs", JSONArray().put(obj("hostId" to "desk", "id" to "run", "status" to "failed",
                "retryBlocked" to true, "launchId" to "original")))
        }
        compose.onNodeWithText("Request retry").assertIsEnabled()
        compose.onNodeWithText("Refresh history").performClick()
        compose.runOnIdle { model.receive(obj("id" to wire.sent.single().getString("id"), "error" to "")) }
        compose.onNodeWithText("Request retry").assertIsNotEnabled()
        compose.onNodeWithText("No scheduled runs yet.").assertDoesNotExist()
    }

    @Test fun removedHostsDisablePreviewAndPreventApplyingAnAlreadyReviewedOrder() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val capabilities = JSONArray(listOf("oporder:list", "oporder:preview", "oporder:enroll", "oporder:save"))
        fun configure(vararg hosts: String) {
            model.bootstrap = obj("settings" to obj("hosts" to JSONArray(hosts.map { obj("id" to it) })), "capabilities" to capabilities)
        }
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            configure()
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("OpOrders")
        compose.runOnIdle {
            ShadowDialog.getLatestDialog().onBackPressed()
            wire.reply(model, "oporder:list", JSONArray().put(obj("id" to "order", "hostId" to "desk", "repository" to "/src")))
        }
        compose.onNodeWithText("Add OpOrder").assertIsNotEnabled()
        compose.onNodeWithText("Preview remote changes").assertIsNotEnabled()
        compose.runOnIdle { configure("desk") }
        tap("Preview remote changes")
        compose.runOnIdle { wire.reply(model, "oporder:preview", obj("ready" to true, "repository" to "/src",
            "revision" to "a".repeat(64), "changes" to JSONArray(), "unsupported" to JSONArray())) }
        compose.onNodeWithText("Apply and enable sync").assertIsEnabled()
        compose.runOnIdle { configure("other") }
        compose.onNodeWithText("Apply and enable sync").assertIsNotEnabled()
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun disappearingCleanupCapabilitiesDisableTheReviewedSelectionUntilTheDialogCloses() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val row = obj("key" to "desk/codex:fixture", "kind" to "conversation", "id" to "fixture",
            "hostId" to "desk", "provider" to "codex")
        val capabilities = JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute"))
        val settings = obj("hosts" to JSONArray().put(obj("id" to "desk")))
        val wire = compose.runOnIdle {
            model.paired = true
            model.inventory = obj("sessions" to JSONArray().put(row))
            model.bootstrap = obj("capabilities" to capabilities, "settings" to settings)
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("Clean up this history")
        tap("Preview selected history")
        compose.runOnIdle {
            ShadowDialog.getLatestDialog().onBackPressed()
            wire.reply(model, "cleanup:preview", obj("token" to "preview", "days" to 30, "allowPinned" to false,
                "hostId" to "desk", "provider" to "codex", "expiresAt" to System.currentTimeMillis() + 60000,
                "items" to JSONArray().put(JSONObject(row.toString()).put("eligible", true).put("title", "Selected item"))))
        }
        tap("Selected item")
        compose.onNodeWithText("Delete selected histories").assertIsEnabled()
        compose.runOnIdle { model.bootstrap = obj("settings" to settings) }
        compose.onNodeWithText("Selected item").assertIsNotEnabled()
        compose.onNodeWithText("Delete selected histories").assertIsNotEnabled()
        compose.runOnIdle { ShadowDialog.getLatestDialog().onBackPressed() }
        compose.onNodeWithText("Selected item").assertDoesNotExist()
        assertTrue(wire.sent.none { it.getString("method") == "cleanup:execute" })
    }

    @Test fun launchRevalidatesAvailableProvidersPresetsAndPermissionsAsSettingsChange() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val capabilities = JSONArray().put("chat:open")
        val preset = obj("id" to "preset", "name" to "Review preset", "cwd" to "/src", "roeProfile" to "gated", "provider" to "codex")
        val settings = obj("hosts" to JSONArray().put(obj("id" to "desk", "name" to "Desktop")), "presets" to JSONArray().put(preset))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("settings" to settings, "capabilities" to capabilities)
            attachSocket(model)
        }
        fun tap(text: String) = compose.onNodeWithText(text).performScrollTo().performClick()
        fun checkBlocked() = compose.onNodeWithText("Start").assertIsNotEnabled()
        tap("New session")
        tap("opencode")
        checkBlocked()
        tap("antigravity")
        checkBlocked()
        tap("Use chat")
        compose.onNodeWithText("Start").assertIsEnabled()
        compose.onNodeWithText("Launch model (optional)").performScrollTo().performTextReplacement("a\u0001b")
        checkBlocked()
        tap("Use terminal")
        tap("Review preset")
        compose.onNodeWithText("Working directory").performScrollTo().performTextReplacement("")
        compose.onNodeWithText("Working directory · /src", substring = true).assertExists()
        compose.runOnIdle { model.busy = true }
        checkBlocked()
        compose.runOnIdle { model.busy = false; model.connected = false }
        checkBlocked()
        compose.runOnIdle {
            model.connected = true
            preset.put("gatedUnavailable", true)
            model.bootstrap = obj("settings" to settings, "capabilities" to capabilities)
        }
        checkBlocked()
        compose.runOnIdle { model.bootstrap = obj("settings" to JSONObject(settings.toString()).put("presets", JSONArray())) }
        checkBlocked()
        tap("New session")
        compose.runOnIdle {
            model.inventory = obj("sessions" to JSONArray(listOf("invalid", "codex", "codex").mapIndexed { index, provider ->
                obj("key" to "desk/$index", "hostId" to "desk", "canResume" to true, "providerSessionId" to "resume",
                    "provider" to provider, "transport" to if (index == 1) "unknown" else "chat")
            }))
        }
        compose.onAllNodesWithText("Resume").assertCountEquals(3).apply {
            for (index in 0..2) get(index).assertIsNotEnabled()
        }
        compose.onAllNodesWithText("Pin")[0].performScrollTo().performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.getString("method") == "session:pin" }.getJSONArray("args")
            assertEquals(true, args.getBoolean(1))
            wire.reply(model, "session:pin", true)
            assertTrue(wire.sent.none { it.getString("method") == "create" })
        }
    }

    @Test fun historyReadsFailClosedOnMalformedResultsAndIgnoreStaleQueriesAndDetachedHosts() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val capabilities = JSONArray(listOf("terminal:search", "terminal:previews", "exercise:tool", "exercise:ssh"))
        fun host(id: String) = obj("kind" to "ssh", "id" to id)
        fun configure(vararg ids: String) {
            model.bootstrap = obj("capabilities" to capabilities, "settings" to obj("hosts" to JSONArray(ids.map(::host))))
        }
        fun row(id: String, attach: Boolean) = obj("key" to id, "id" to id, "state" to "live", "transport" to "terminal", "canAttach" to attach)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.inventory = obj("sessions" to JSONArray(listOf(row("first", true), row("second", false))))
            configure()
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        compose.onNodeWithText("Exercises · available on desktop").assertExists()
        compose.runOnIdle { configure("alpha", "beta") }
        tap("Exercises")
        tap("alpha")
        tap("Exercises")
        reply("exercise:tool", obj())
        tap("Exercises")
        tap("beta")
        reply("exercise:tool", "malformed")
        compose.onNodeWithText("No exercises on this host.").assertDoesNotExist()
        tap("alpha")
        reply("exercise:tool", obj())
        compose.onNodeWithText("No exercises on this host.").assertExists()
        compose.runOnIdle { configure("beta") }
        compose.onNodeWithText("No exercises on this host.").assertDoesNotExist()
        tap("Overwatch")
        reply("terminal:previews", "malformed")
        compose.onAllNodesWithText("Snapshot unavailable").assertCountEquals(2)
        tap("Refresh snapshots")
        reply("terminal:previews", JSONArray().put(obj("key" to "first", "error" to true)))
        compose.onAllNodesWithText("Snapshot unavailable").assertCountEquals(2)
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Reconnect to refresh snapshots.").assertExists()
        compose.onNodeWithText("Search").assertIsNotEnabled()
        compose.runOnIdle { model.connected = true }
        tap("Close Overwatch")
        val input = compose.onNodeWithText("Search retained history")
        input.performScrollTo().performTextReplacement("build")
        tap("Search")
        input.performTextReplacement("latest")
        reply("terminal:search", obj("searched" to 10))
        compose.onNodeWithText("10 terminals searched", substring = true).assertDoesNotExist()
        tap("Search")
        reply("terminal:search", "bad")
        compose.onNodeWithText("Could not read history search results.").assertExists()
        tap("Search")
        reply("terminal:search", obj("searched" to 2))
        compose.onNodeWithText("0 matches · 2 terminals searched").assertExists()
    }

    @Test fun handoffRejectsIncompleteReviewsAndIgnoresLateResultsAfterChangingTerminals() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val row = obj("hostId" to "desk", "id" to "pane", "key" to "desk/tmux:pane",
            "loopBreaker" to true, "worktreeOperation" to "op")
        val capabilities = JSONArray(listOf("sitrep:preview", "sitrep:launch", "sitrep:cancel", "metadata:read"))
        val hosts = JSONArray(listOf(obj("enabled" to false), obj("kind" to "local"), obj("id" to "qa", "kind" to "ssh", "name" to "QA")))
        val wire = compose.runOnIdle {
            model.paired = true
            model.handle = "observer"
            model.selected = row
            model.bootstrap = obj("capabilities" to capabilities)
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun edit(label: String, value: String) = compose.onNodeWithText(label).performScrollTo().performTextReplacement(value)
        fun configure() = compose.runOnIdle { model.bootstrap = obj("capabilities" to capabilities, "settings" to obj("hosts" to hosts)) }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Send SitRep").assertDoesNotExist()
        configure()
        compose.onNodeWithText("Send SitRep").assertDoesNotExist()
        tap("Notes & project")
        compose.runOnIdle {
            model.selected = obj("key" to "other")
            wire.reply(model, "metadata:read", obj("notes" to "stale"))
            model.selected = row
        }
        tap("Notes & project")
        compose.runOnIdle { wire.reply(model, "metadata:read", "malformed") }
        tap("Notes & project")
        compose.runOnIdle { wire.reply(model, "metadata:read", obj()) }
        compose.onNodeWithText("Save notes").assertIsNotEnabled()
        hosts.put(obj("id" to "desk", "name" to "Desktop", "kind" to "ssh"))
        configure()
        tap("Send SitRep")
        edit("Summary", "Summary of changes")
        compose.onNodeWithText("Review handoff").assertIsNotEnabled()
        edit("Objective", "Verify")
        for (response in listOf("malformed", obj(), obj("ready" to true), obj("ready" to true, "id" to "ok"))) {
            tap("Review handoff")
            compose.runOnIdle { wire.reply(model, "sitrep:preview", response) }
            if (response !is JSONObject || !response.has("id")) compose.onNodeWithText("Launch recipient").assertDoesNotExist()
        }
        edit("Summary", "")
        compose.onNodeWithText("Launch recipient").assertIsNotEnabled()
        edit("Summary", "Check")
        edit("Objective", "")
        compose.onNodeWithText("Launch recipient").assertIsNotEnabled()
        edit("Objective", "Continue")
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Launch recipient").assertIsNotEnabled()
        compose.onNodeWithText("Save notes").assertIsNotEnabled()
        compose.runOnIdle { model.connected = true }
        tap("Launch recipient")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            model.handle = "replacement"
            model.busy = false
            wire.reply(model, "sitrep:launch", obj())
            assertTrue(!model.status.contains("Handoff launched"))
        }
        tap("Send SitRep")
        tap("QA")
        hosts.remove(2)
        configure()
        compose.onNodeWithText("Review handoff").assertIsNotEnabled()
        tap("Desktop")
        edit("Objective", "Next")
        edit("Summary", "Review")
        tap("Review handoff")
        compose.runOnIdle {
            model.handle = "last"
            model.busy = false
            wire.reply(model, "sitrep:preview", obj("ready" to true, "id" to "stale"))
        }
        compose.onNodeWithText("Launch recipient").assertDoesNotExist()
        compose.runOnIdle { model.handle = "" }
        tap("Send SitRep")
        compose.onNodeWithText("Review handoff").assertIsNotEnabled()
    }

    @Test fun questionsRequireAnActiveRequestAndControlBeforeSubmitting() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val data = obj("questions" to JSONArray())
        val question = obj("type" to "question.requested", "state" to "pending", "data" to data)
        val wire = compose.runOnIdle {
            model.paired = true
            model.handle = "chat"
            model.selected = obj("key" to "desk/run", "transport" to "chat", "chatSessionId" to "c1")
            model.requests = listOf(obj(), obj("type" to "other", "data" to obj()), question)
            compose.activity.setContent {
                androidx.compose.foundation.layout.Column { model.requests.forEach { ReviewRequest(model, it) } }
            }
            attachSocket(model)
        }
        compose.onNodeWithText("Submit answers").assertIsNotEnabled()
        compose.runOnIdle { model.control = true }
        compose.onNodeWithText("Submit answers").assertIsNotEnabled()
        compose.runOnIdle {
            model.busy = true
            data.put("questions", JSONArray(listOf(obj("id" to "first", "options" to JSONArray(listOf("yes", "no"))), obj("id" to "free"))))
            model.requests = listOf(JSONObject(question.toString()))
        }
        compose.onNodeWithText("Submit answers").assertIsNotEnabled()
        compose.runOnIdle { model.busy = false }
        compose.onAllNodes(isToggleable())[0].performScrollTo().performClick()
        compose.onAllNodes(isToggleable())[1].performScrollTo().performClick()
        compose.onAllNodes(isToggleable())[0].assertIsOff()
        compose.onNodeWithText("Submit answers").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val command = wire.sent.single().getJSONArray("args").getJSONObject(1)
            val answers = command.getJSONObject("payload").getJSONArray("answers")
            assertEquals("no", answers.getJSONObject(0).getJSONArray("answers").getString(0))
            assertEquals(0, answers.getJSONObject(1).getJSONArray("answers").length())
            wire.reply(model, "chat:submit", obj())
        }
        compose.onNodeWithText("Submit answers").assertIsNotEnabled()
    }

    @Test fun cleanupRequiresAnEnabledHostAndValidAgesForBothPreviewModes() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val capabilities = JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute", "cleanup:save-retention"))
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to capabilities)
            attachSocket(model)
        }
        fun tap(text: String) = compose.onNodeWithText(text).performScrollTo().performClick()
        tap("History cleanup")
        compose.onNodeWithText("Choose an enabled host to review history.").assertExists()
        compose.onNodeWithText("Preview old histories").assertIsNotEnabled()
        compose.onNodeWithText("Close").performClick()
        val policy = obj("hostId" to "desk", "provider" to "codex", "days" to 9, "enabled" to true)
        val settings = obj("hosts" to JSONArray(listOf(obj(), obj("id" to 1), obj("id" to " "),
            obj("id" to "desk", "name" to " "))), "cleanup" to JSONArray(listOf(
                obj("hostId" to "desk", "provider" to "claude"), policy)))
        compose.runOnIdle {
            model.bootstrap = obj("capabilities" to capabilities, "settings" to settings)
            wire.sent.clear()
        }
        tap("History cleanup")
        fun setAge(label: String, value: String) = compose.onNodeWithText(label).performScrollTo().performTextReplacement(value)
        for (age in listOf("0", "36501", "", "abc", "123456")) {
            setAge("Minimum age in days", age)
            compose.onNodeWithText("Preview old histories").assertIsNotEnabled()
        }
        setAge("Minimum age in days", "36500")
        compose.onNodeWithText("Preview old histories").assertIsEnabled()
        compose.runOnIdle { policy.put("enabled", false) }
        tap("Automatic retention")
        compose.onNodeWithText("Automatically delete old, unpinned histories").assertIsOff()
        tap("Automatically delete old, unpinned histories")
        for (age in listOf("0", "36501", "")) {
            setAge("Retention age in days", age)
            compose.onNodeWithText("Preview retention / run now").assertIsNotEnabled()
            compose.onNodeWithText("Save retention").assertIsNotEnabled()
        }
        setAge("Retention age in days", "8")
        tap("Preview retention / run now")
        compose.onNodeWithText("Save retention").assertIsNotEnabled()
        compose.runOnIdle {
            val args = wire.sent.single { it.getString("method") == "cleanup:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals(8, args.getInt("days"))
            assertEquals(false, args.getBoolean("allowPinned"))
            wire.reply(model, "cleanup:preview", obj("items" to JSONArray(), "token" to "review",
                "hostId" to "desk", "provider" to "codex", "days" to 8, "allowPinned" to false,
                "expiresAt" to System.currentTimeMillis() + 60000))
        }
        tap("Save retention")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val values = wire.sent.single { it.getString("method") == "cleanup:save-retention" }.getJSONArray("args").getJSONArray(0)
            assertEquals(2, values.length())
            assertEquals(8, values.getJSONObject(1).getInt("days"))
            assertTrue(values.getJSONObject(1).getBoolean("enabled"))
            policy.put("enabled", true)
            wire.reply(model, "cleanup:save-retention", JSONObject(settings.toString()))
            model.bootstrap = obj("settings" to obj("hosts" to JSONArray()), "capabilities" to capabilities)
        }
        compose.onNodeWithText("Choose an enabled host to review history.").assertExists()
        compose.onNodeWithText("Save retention").assertIsNotEnabled()
        compose.runOnIdle { model.bootstrap = obj("settings" to settings) }
        compose.onNodeWithText("History cleanup · available on desktop").assertExists()
    }

    @Test fun targetedHistoryFiltersOutcomesByHostProviderAndExactConversationKey() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val key = "desk/codex:oldnotes"
        val item = obj("kind" to "conversation", "hostId" to "desk", "provider" to "codex", "id" to "oldnotes", "key" to key)
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute")))
            model.inventory = obj("sessions" to JSONArray(listOf(item, obj("kind" to "managed", "key" to "live"))))
            attachSocket(model)
        }
        compose.onNodeWithText("Clean up this history").performScrollTo().performClick()
        fun outcome(key: String, host: String, provider: String, label: String) =
            obj("hostId" to host, "provider" to provider, "key" to key, "status" to label)
        compose.runOnIdle {
            wire.reply(model, "cleanup:state", obj("lastRuns" to obj(), "results" to JSONArray(listOf(
                outcome(key, "desk", "codex", "exact outcome"),
                outcome("other", "desk", "codex", "wrong key"),
                outcome(key, "desk", "claude", "wrong provider"),
                outcome(key, "other", "codex", "wrong host")
            ))))
        }
        compose.onNodeWithText("exact outcome", substring = true).assertExists()
        compose.onNodeWithText("wrong", substring = true).assertDoesNotExist()
        compose.onNodeWithText("Preview selected history").assertIsNotEnabled()
    }

    @Test fun faultQueueRejectsMalformedDetailsAndNonClaudeOrUnmanagedTargets() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        fun terminal() = obj("key" to "desk/tmux:build", "id" to "build", "hostId" to "desk", "hostName" to " ",
            "managed" to true, "canAttach" to true, "provider" to "claude")
        val fault = obj("id" to "a".repeat(32), "sessionKey" to "desk/tmux:build")
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.inventory = obj("faults" to JSONArray(listOf(obj(), obj("id" to "a".repeat(32)), fault)),
                "sessions" to JSONArray(listOf(terminal().put("canAttach", false), terminal().put("managed", false),
                    terminal().put("provider", "codex"), terminal().put("transport", "chat"), terminal().put("stale", true))))
            attachSocket(model)
        }
        compose.onNodeWithText("Faults").performScrollTo().performClick()
        compose.onNodeWithText("Observe desk/tmux:build").assertIsNotEnabled()
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Reconnect to refresh terminal faults.").assertExists()
        compose.onNodeWithText("Close").performClick()
        assertTrue(wire.sent.none { it.getString("method").startsWith("loop:") })
    }

    @Test fun loopReviewRejectsInvalidStateAndDoesNotEnableUnadvertisedActions() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val row = obj("key" to "desk/tmux:build", "id" to "build", "hostId" to "desk", "hostName" to " ",
            "loopBreaker" to true)
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = row
            model.control = true
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        val inspect = compose.onNodeWithText("Review current fault")
        inspect.assertDoesNotExist()
        compose.runOnIdle { model.bootstrap = obj("capabilities" to JSONArray().put("loop:review")) }
        inspect.assertIsNotEnabled()
        compose.runOnIdle { model.handle = "h"; model.connected = false }
        inspect.assertIsNotEnabled()
        compose.runOnIdle { model.connected = true }
        fun review() {
            inspect.performScrollTo().performClick()
            compose.onNodeWithText("Confirm").performClick()
        }
        review()
        compose.runOnIdle {
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(46, java.util.concurrent.TimeUnit.SECONDS)
            wire.sent.clear()
        }
        compose.onNodeWithText("Outcome unknown. Review the current fault before acting again.").assertExists()
        review()
        compose.runOnIdle {
            val id = wire.sent.single().getString("id")
            model.receive(obj("id" to id))
            wire.sent.clear()
        }
        compose.onNodeWithText("No current confirmed fault for this terminal.").assertExists()
        review()
        compose.runOnIdle { wire.reply(model, "loop:review", obj("id" to "bad")) }
        compose.onNodeWithText("Could not verify this terminal's fault.", substring = true).assertExists()
        val fault = obj("sessionKey" to row.getString("key"), "id" to "b".repeat(32), "status" to "pending", "label" to "Pending fault")
        review()
        compose.runOnIdle { wire.reply(model, "loop:review", fault) }
        compose.onNodeWithText("Pending fault", substring = true).assertExists()
        compose.onNodeWithText("Reset reviewed fault").assertDoesNotExist()
        compose.runOnIdle { model.bootstrap = obj("capabilities" to JSONArray(listOf("loop:review", "loop:reset", "loop:interrupt"))) }
        compose.onNodeWithText("Reset reviewed fault").assertIsNotEnabled()
        compose.onNodeWithText("Interrupt reviewed pane").assertIsNotEnabled()
        review()
        compose.runOnIdle {
            model.handle = "new"
            wire.reply(model, "loop:review", fault)
        }
        compose.onNodeWithText("Pending fault", substring = true).assertDoesNotExist()
    }

    @Test fun isolatedPreviewUsesTheSameDesktopAndRejectsLateOrUnlaunchableLinks() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "fixture")
        val app = org.robolectric.Shadows.shadowOf(org.robolectric.RuntimeEnvironment.getApplication())
        fun capabilities(vararg names: String) = compose.runOnIdle {
            model.bootstrap = obj("capabilities" to JSONArray(names.toList()))
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(name: String, value: Any) = compose.runOnIdle { wire.reply(model, name, value) }
        capabilities("tunnel:list")
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Development previews").assertDoesNotExist()
        capabilities("tunnel:list", "tunnel:open", "metadata:read")
        tap("Notes & project")
        reply("metadata:read", false)
        tap("Notes & project")
        reply("metadata:read", obj("notes" to "old"))
        compose.onNodeWithText("Save notes").assertIsNotEnabled()
        capabilities("tunnel:list", "tunnel:open", "metadata:read", "metadata:update")
        val label = "Open http://localhost:8123 in browser"
        val urls = JSONArray().put(obj("url" to "http://localhost:8123"))
        val target = "https://desk.tail.ts.net:8443/"
        tap("Development previews")
        reply("tunnel:list", "invalid")
        compose.onNodeWithText(label).assertDoesNotExist()
        tap("Development previews")
        reply("tunnel:list", urls)
        tap(label)
        reply("tunnel:open", JSONObject.NULL)
        assertEquals("Invalid isolated preview address.", model.status)
        tap(label)
        reply("tunnel:open", target)
        val opened = app.nextStartedActivity
        assertEquals(android.content.Intent.ACTION_VIEW, opened.action)
        assertTrue(opened.hasCategory(android.content.Intent.CATEGORY_BROWSABLE))
        assertEquals(target, opened.dataString)
        app.checkActivities(true)
        try {
            tap(label)
            reply("tunnel:open", target)
            assertEquals("No browser is available.", model.status)
        } finally { app.checkActivities(false) }
        tap(label)
        tap("Development previews")
        tap("Save notes")
        compose.runOnIdle { model.detach() }
        reply("tunnel:open", target)
        reply("tunnel:list", urls)
        reply("metadata:update", true)
        assertEquals(null, app.nextStartedActivity)
        assertTrue(wire.sent.none { it.getString("method") == "inventory" })
    }

    @Test fun unsupportedAlertStreamsAndInterruptedFlashReadsRemainReadOnly() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        compose.runOnIdle {
            model.paired = true
            model.tab = "Attention"
            model.commander = obj("directives" to JSONArray().put(obj("state" to "pending")))
        }
        compose.onNodeWithText("This desktop does not offer live alerts.").assertExists()
        compose.onNodeWithText("Open CENTCOM reviews", substring = true).assertDoesNotExist()
        val wire = openComposerTerminal(model, "fixture")
        compose.runOnIdle { model.bootstrap = obj("capabilities" to JSONArray().put("flash:list")) }
        compose.onNodeWithText("Tools").performClick()
        val flash = compose.onNodeWithText("Flash Traffic")
        flash.performScrollTo().performClick()
        compose.runOnIdle {
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(46, java.util.concurrent.TimeUnit.SECONDS)
            wire.sent.clear()
        }
        flash.assertIsEnabled()
        flash.performScrollTo().performClick()
        compose.runOnIdle {
            model.handle = "other"
            wire.reply(model, "flash:list", JSONArray())
        }
        compose.onNodeWithText("No pending requests for this terminal.").assertDoesNotExist()
        compose.runOnIdle { model.busy = true }
        flash.assertIsNotEnabled()
        compose.runOnIdle { model.busy = false; model.connected = false }
        flash.assertIsNotEnabled()
        compose.runOnIdle { model.connected = true; model.handle = "" }
        flash.assertIsNotEnabled()
    }

    @Test fun savedOrdersCanBeInspectedChangedAndClosedWithoutEnrollment() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("oporder:list"))
            attachSocket(model)
        }
        fun tap(text: String) = compose.onNodeWithText(text).performScrollTo().performClick()
        tap("OpOrders")
        val first = obj("hostId" to "missing", "id" to "one", "enabled" to true, "repository" to "/first")
        val next = obj("hostId" to "desk", "id" to "two", "enabled" to false, "repository" to "/next", "overrides" to obj())
        compose.runOnIdle { wire.reply(model, "oporder:list", JSONArray(listOf(first, next))) }
        compose.onNodeWithText("Preview and enrollment are available on desktop.").assertExists()
        compose.onNodeWithText("Add OpOrder").assertIsNotEnabled()
        tap("OpOrder · Syncing · missing · /first")
        compose.onNodeWithText("Paused · desk · /next").performClick()
        compose.onNodeWithText("Remote Git worktree root").assertTextContains("/next")
        compose.runOnIdle {
            model.bootstrap = obj("capabilities" to JSONArray(listOf("oporder:list", "oporder:preview")),
                "settings" to obj("hosts" to JSONArray(listOf(obj(), obj("id" to 42), obj("id" to " "),
                    obj("id" to "old", "enabled" to false), obj("id" to "desk", "name" to " ")))))
        }
        compose.onNodeWithText("Claude override").performScrollTo().performTextReplacement("Check tests")
        tap("Preview remote changes")
        compose.runOnIdle {
            val request = wire.sent.single().getJSONArray("args").getJSONObject(0)
            assertEquals("Check tests", request.getJSONObject("overrides").getString("claude"))
            wire.reply(model, "oporder:preview", obj("ready" to false, "repository" to "/next",
                "unsupported" to JSONArray().put("Unsupported tool"), "changes" to JSONArray(listOf(
                    obj("reason" to "Conflict"), obj("reason" to 2), obj("reason" to " ")))))
        }
        compose.onNodeWithText("Conflict").assertExists()
        compose.onNodeWithText("Apply and enable sync").assertIsNotEnabled()
        compose.onNodeWithText("Close").performClick()
        compose.onNodeWithText("Project OpOrders").assertDoesNotExist()
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun expiredCleanupSelectionCannotBeConfirmedEvenForPreviouslyEligibleRows() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute")),
                "settings" to obj("hosts" to JSONArray().put(obj("id" to "desk"))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("History cleanup")
        compose.runOnIdle { wire.reply(model, "cleanup:state", obj("results" to JSONArray(), "lastRuns" to obj())) }
        fun preview(items: JSONArray) {
            tap("Preview old histories")
            compose.runOnIdle {
                wire.reply(model, "cleanup:preview", obj("items" to items, "days" to 30, "hostId" to "desk",
                    "provider" to "codex", "allowPinned" to false, "token" to "review", "truncated" to true,
                    "expiresAt" to System.currentTimeMillis() + 5000))
            }
        }
        preview(JSONArray())
        compose.onNodeWithText("No saved histories match this preview.").assertExists()
        fun item(id: String) = obj("id" to id, "key" to "desk/codex:$id", "title" to id, "bytes" to 40)
        preview(JSONArray(listOf(item("absent").put("missing", true).put("eligible", true).put("estimated", true)
            .put("files", JSONArray(listOf("first", "second"))), item("blocked").put("files", JSONArray()))))
        compose.onNodeWithText("Already absent.", substring = true).assertExists()
        compose.onNodeWithText("Ineligible", substring = true).assertExists()
        tap("Review 2 paths")
        tap("Hide reviewed paths")
        tap("absent")
        compose.onNodeWithText("Delete selected histories").assertIsEnabled()
        compose.mainClock.advanceTimeBy(6000)
        compose.onNodeWithText("Preview expired. Request a fresh review.").assertExists()
        compose.onNodeWithText("Delete selected histories").assertIsNotEnabled()
        assertTrue(wire.sent.none { it.getString("method") == "cleanup:execute" })
    }

    @Test fun legacyPresetPermissionsAreVisibleAndInvalidLaunchTargetsCannotStart() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            attachSocket(model)
        }
        fun tap(text: String) = compose.onNodeWithText(text).performScrollTo().performClick()
        tap("New session")
        compose.onNodeWithText("Start").assertIsNotEnabled()
        fun preset(name: String, full: Boolean) = obj("name" to name, "id" to name, "provider" to "codex",
            "fullPermissions" to full, "cwd" to "/work")
        compose.runOnIdle {
            model.bootstrap = obj("capabilities" to JSONArray().put("chat:open"), "settings" to obj(
                "hosts" to JSONArray(listOf(obj("id" to "desk", "name" to "desk"), obj("id" to "old", "enabled" to false))),
                "presets" to JSONArray(listOf(preset("Automatic", true), preset("Default", false),
                    preset("Unknown", true).put("hostId", "missing")))))
        }
        compose.onNodeWithText("Unknown").assertDoesNotExist()
        tap("desk")
        tap("Automatic")
        compose.onNodeWithText("Full permissions ·", substring = true).assertExists()
        tap("Default")
        compose.onNodeWithText("Provider default permissions", substring = true).assertExists()
        compose.onNodeWithText("Working directory").performScrollTo().performTextReplacement("relative")
        compose.onNodeWithText("Enter an absolute working directory or leave it blank.").assertExists()
        compose.onNodeWithText("Start").assertIsNotEnabled()
        tap("Clear preset")
        tap("New session")
        compose.runOnIdle {
            model.inventory = obj("sessions" to JSONArray(listOf(42, " ", "valid").mapIndexed { index, id ->
                obj("key" to "desk/$index", "hostId" to "desk", "canResume" to true,
                    "providerSessionId" to id, "provider" to "codex", "transport" to "bad", "stale" to (index == 2))
            }))
        }
        compose.onAllNodesWithText("The original provider conversation is unavailable.").assertCountEquals(2)
        compose.onAllNodesWithText("Resume").assertCountEquals(3)
        assertTrue(wire.sent.none { it.getString("method") == "create" })
    }

    @Test fun historySearchAndPaginatedSnapshotsRecoverFromReadFailures() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("specops:list", "terminal:search", "terminal:previews")))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        fun timeout() = compose.runOnIdle {
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(46, java.util.concurrent.TimeUnit.SECONDS)
            wire.sent.clear()
        }
        for (value in listOf("unit", obj("name" to "fixture"))) {
            tap("SPECOPS")
            reply("specops:list", value)
            assertEquals(if (value is JSONObject) value.toString(2) else value.toString(), model.detail)
        }
        tap("Overwatch")
        compose.onNodeWithText("No live terminals to preview.").assertExists()
        fun row(i: Int) = obj("key" to "desk/tmux:$i", "hostId" to "desk", "id" to "t$i", "title" to "Title $i",
            "transport" to "terminal", "canAttach" to true, "state" to "live", "terminalGeneration" to "g$i")
        compose.runOnIdle {
            model.inventory = obj("sessions" to JSONArray((0..12).map(::row) + listOf(row(13).put("stale", true),
                row(14).put("key", ""), row(15).put("transport", "chat"), row(16).put("state", "saved").put("canAttach", false))))
        }
        compose.onNodeWithText("Previous").assertIsNotEnabled()
        tap("Next")
        compose.onNodeWithText("Next").assertIsNotEnabled()
        compose.runOnIdle {
            val pages = wire.sent.filter { it.getString("method") == "terminal:previews" }
            assertEquals(listOf(12, 1), pages.map { it.getJSONArray("args").getJSONArray(0).length() })
        }
        timeout()
        compose.onNodeWithText("No reply for terminal snapshots.").assertExists()
        tap("Previous")
        compose.runOnIdle {
            val id = wire.sent.single().getString("id")
            model.receive(obj("id" to id, "error" to "Preview failed"))
        }
        compose.onAllNodesWithText("Preview failed").assertCountEquals(2)
        tap("Close Overwatch")
        val input = compose.onNodeWithText("Search retained history")
        input.performScrollTo().performTextReplacement("x".repeat(201))
        compose.onNodeWithText("Search").assertIsNotEnabled()
        input.performTextReplacement("review")
        tap("Search")
        input.performTextReplacement("current")
        timeout()
        compose.onNodeWithText("No reply for history search.").assertDoesNotExist()
        tap("Search")
        timeout()
        compose.onNodeWithText("No reply for history search.").assertExists()
        tap("Search")
        reply("terminal:search", obj("matches" to JSONArray(), "searched" to 1, "errors" to JSONArray().put("failure")))
        compose.onNodeWithText("Some terminal histories were unavailable.").assertExists()
        compose.onNodeWithText("0 matches · 1 terminal searched").assertExists()
    }

    @Test fun commanderDispatchesReviewedOperationsAndShowsFallbackOutcomes() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "CENTCOM"
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, value: Any) = compose.runOnIdle {
            wire.reply(model, "centcom:$method", value)
            assertTrue(!model.busy)
            assertTrue(wire.sent.any { it.getString("method") == "centcom:state" })
            wire.sent.clear()
        }
        compose.onNodeWithText("Live CENTCOM is unavailable on this desktop.").assertExists()
        compose.runOnIdle {
            model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
            model.commander = obj("error" to "Commander offline", "outcomes" to obj("entries" to JSONArray()))
        }
        compose.onNodeWithText("Commander offline").assertExists()
        compose.onNodeWithText("No recorded outcomes.").assertExists()
        tap("Command Deck")
        tap("Quick prompt · Fleet status")
        tap("Initialize commander")
        val active = obj("session" to obj(), "costKnown" to true, "costUsd" to 1, "error" to " ",
            "lastMessage" to " ", "outcomes" to obj("entries" to JSONArray(listOf(
                obj("record" to obj("summary" to "From record"), "status" to ""),
                obj("record" to obj("summary" to 1), "result" to obj("message" to "From result")),
                obj("result" to obj("message" to 3)), obj(), obj("message" to " ")
            ))))
        reply("start", active)
        compose.onNodeWithText("From record").assertExists()
        compose.onNodeWithText("From result").assertExists()
        compose.onNodeWithText("Commander message").performTextReplacement("Check reviewed work")
        tap("Send")
        reply("submit", true)
        tap("Pause")
        reply("pause", JSONObject(active.toString()).put("paused", true))
        tap("Resume")
        reply("pause", active)
        tap("Interrupt")
        assertTrue(model.busy)
        tap("Pause")
        assertEquals(1, wire.sent.size)
        reply("interrupt", active)
        tap("Reset")
        compose.onNodeWithText("Confirm").performClick()
        reply("reset", obj())
        tap("Configuration & ROE")
        compose.onNodeWithText("Waiting for commander configuration.").assertExists()
        tap("Directives")
        compose.onNodeWithText("No Directives").assertExists()
        compose.runOnIdle {
            model.commander = obj("directives" to JSONArray().put(obj("state" to "pending", "id" to "d",
                "params" to obj("input" to obj("text" to " ")))), "revision" to "")
        }
        compose.onNodeWithText("Review request").assertExists()
        compose.onNodeWithText("approve").assertIsNotEnabled()
        tap("Review evidence")
        tap("Hide evidence")
        tap("Automations")
        compose.runOnIdle {
            model.commander = obj("automations" to JSONArray().put(obj("state" to "proposed", "id" to "p",
                "kind" to "Schedule")), "revision" to "r")
        }
        tap("dismiss")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single().getJSONArray("args")
            assertEquals("p", args.getString(0))
            assertEquals("dismiss", args.getString(1))
            assertEquals("r", args.getString(2))
        }
        reply("apply-automation", obj())
        model.connected = false
        tap("Command Deck")
        tap("Interrupt")
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun configurationSaveRejectsMalformedReadbackAndChangesDuringVerification() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val config = obj("authority" to "gated")
        val baseline = obj("config" to config)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "CENTCOM"
            model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
            model.commander = baseline
            attachSocket(model)
        }
        compose.onNodeWithText("Configuration & ROE").performScrollTo().performClick()
        fun edit(value: String) = compose.onNodeWithText("Commander configuration").performScrollTo().performTextReplacement(value)
        fun save() {
            compose.onNodeWithText("Save configuration").performScrollTo().performClick()
            compose.onNodeWithText("Confirm").performClick()
        }
        edit("{")
        save()
        compose.onNodeWithText("Invalid configuration.").assertExists()
        assertTrue(wire.sent.isEmpty())
        edit(config.toString(2))
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
        edit(obj("authority" to "autonomous").toString())
        for (bad in listOf("bad", obj())) {
            save()
            compose.runOnIdle { wire.reply(model, "centcom:state", bad) }
            compose.onNodeWithText("Could not verify the current commander configuration.").assertExists()
            assertTrue(wire.sent.isEmpty())
        }
        save()
        edit(obj("authority" to "gated", "objective" to "new").toString())
        compose.runOnIdle { wire.reply(model, "centcom:state", baseline) }
        assertTrue(wire.sent.isEmpty())
        for (bad in listOf(JSONObject.NULL, obj())) {
            save()
            compose.runOnIdle {
                wire.reply(model, "centcom:state", baseline)
                assertEquals(1, wire.sent.single().getJSONArray("args").length())
                wire.reply(model, "centcom:configure", bad)
                wire.sent.clear()
            }
            compose.onNodeWithText("Could not verify the saved configuration.", substring = true).assertExists()
        }
        for (revision in listOf(" ", 42)) {
            save()
            compose.runOnIdle {
                wire.reply(model, "centcom:state", obj("config" to config, "configRevision" to revision))
                assertEquals(1, wire.sent.single().getJSONArray("args").length())
            }
            val updated = obj("authority" to "gated", "objective" to "changed $revision").toString()
            edit(updated)
            compose.runOnIdle {
                wire.reply(model, "centcom:configure", baseline)
                wire.sent.clear()
            }
            compose.onNodeWithText("Commander configuration").assertTextContains(updated)
        }
        compose.onNodeWithText("Save configuration").performScrollTo().performClick()
        val stale = pendingConfirmation()
        compose.runOnIdle {
            model.connected = false
            stale()
            assertTrue(wire.sent.isEmpty())
        }
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
        compose.runOnIdle { model.connected = true }
        val sameDraft = obj("authority" to "gated", "objective" to "new review").toString()
        edit(sameDraft)
        save()
        val replacement = obj("authority" to "changed")
        compose.runOnIdle { model.commander = obj("config" to replacement) }
        edit(replacement.toString(2))
        edit(sameDraft)
        compose.runOnIdle {
            wire.reply(model, "centcom:state", baseline)
            assertTrue(wire.sent.isEmpty())
            model.commander = baseline
        }
        edit(config.toString(2))
        edit(sameDraft)
        for (change in listOf("desktop", "missing", "changed")) {
            save()
            compose.runOnIdle {
                val origin = model.address
                when (change) {
                    "desktop" -> model.address = "https://other.tail.ts.net:443"
                    "missing" -> model.commander = obj()
                    else -> model.commander = obj("config" to obj("authority" to "changed"))
                }
                wire.reply(model, "centcom:state", baseline)
                assertTrue(wire.sent.isEmpty())
                model.address = origin
                model.commander = baseline
            }
        }
        save()
        compose.runOnIdle {
            model.connected = false
            wire.reply(model, "centcom:state", baseline)
            assertTrue(wire.sent.isEmpty())
            assertTrue(!model.busy)
        }
    }

    @Test fun scheduledRunsWithoutAUsableSessionOrRetryCapabilityAreReadOnly() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("scheduled:runs"))
            model.inventory = obj("sessions" to JSONArray(listOf(obj(), obj("key" to "k", "hostId" to "desk",
                "canAttach" to true, "stale" to true))))
            attachSocket(model)
        }
        compose.onNodeWithText("Scheduled jobs").performScrollTo().performClick()
        compose.runOnIdle { wire.reply(model, "scheduled:runs", JSONArray()) }
        compose.onNodeWithText("No scheduled runs yet.").assertExists()
        compose.onNodeWithText("Refresh history").performClick()
        compose.runOnIdle {
            wire.reply(model, "scheduled:runs", JSONArray(listOf(
                obj("id" to "1", "hostId" to "desk", "sessionKey" to "k", "status" to "failed",
                    "retryBlocked" to true, "launchId" to "original"),
                obj("id" to "2", "hostId" to "desk", "status" to "")
            )))
        }
        compose.onNodeWithText("Session output is unavailable on this phone.").assertExists()
        compose.onNodeWithText("No session output.").assertExists()
        compose.onNodeWithText("Request retry").assertDoesNotExist()
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun worktreeRequiresAnExactLiveRosterEntryAndShowsAllDiffRepresentations() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        fun row(operation: Any) = obj("key" to "desk/tmux:build", "id" to "build", "hostId" to "desk",
            "worktreeOperation" to operation, "terminalGeneration" to "g")
        val current = row("op")
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("diff:files", "diff:detail")))
            model.selected = row(42)
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        val button = compose.onNodeWithText("Changed files")
        button.assertDoesNotExist()
        compose.runOnIdle { model.selected = row(" ") }
        button.assertDoesNotExist()
        compose.runOnIdle { model.selected = current }
        button.assertIsNotEnabled()
        compose.runOnIdle { model.handle = "fixture" }
        for (invalid in listOf(row("op").put("key", "other"), row("op").put("stale", true), row("other"))) {
            compose.runOnIdle { model.inventory = obj("sessions" to JSONArray().put(invalid)) }
            button.assertIsNotEnabled()
        }
        compose.runOnIdle { model.inventory = obj("sessions" to JSONArray().put(current)) }
        button.performScrollTo().performClick()
        compose.runOnIdle {
            wire.reply(model, "diff:files", JSONArray().put(obj("id" to "a", "path" to "src/file")))
        }
        for ((detail, label) in listOf(
            obj("binary" to true) to "Binary change.",
            obj("large" to true) to "Diff exceeds the desktop's display limit.",
            obj() to "No changes for this file.",
            obj("unstaged" to JSONArray().put(obj("text" to "working"))) to "working",
            obj("staged" to JSONArray().put(obj("text" to "index"))) to "index"
        )) {
            compose.onNodeWithText("src/file").performClick()
            compose.runOnIdle { wire.reply(model, "diff:detail", detail) }
            compose.onNodeWithText(label).assertExists()
        }
    }

    @Test fun flashReadbackRejectsMalformedRequestsAndRequiresAnAttachableTerminal() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("flash:list"))
            attachSocket(model)
        }
        val now = System.currentTimeMillis() / 1000
        fun request() = obj("id" to "a".repeat(32), "hostId" to "desk", "hostName" to " ", "provider" to "claude",
            "name" to "build", "tool" to "Write", "state" to "pending", "connected" to true, "expiresAt" to now + 120)
        fun terminal() = obj("hostId" to "desk", "id" to "build", "provider" to "claude",
            "managed" to true, "canAttach" to true)
        fun reply(method: String, value: Any) = compose.runOnIdle { wire.reply(model, method, value) }
        fun refresh() = compose.onNodeWithText("Refresh requests").performClick()
        compose.onNodeWithText("Flash Traffic").performScrollTo().performClick()
        reply("flash:list", obj())
        compose.onNodeWithText("Could not read the permission requests.").assertExists()
        refresh()
        reply("flash:list", JSONArray(listOf("id", "name", "hostId", "provider").map { request().put(it, " ") }))
        compose.onNodeWithText("No verified requests.", substring = true).assertExists()
        refresh()
        reply("flash:list", JSONArray(listOf(request().put("expiresAt", "bad").put("branch", 12),
            request().put("state", "").put("branch", " ").put("expiresAt", JSONObject.NULL))))
        compose.onNodeWithText("Expired", substring = true).assertExists()
        assertTrue(wire.sent.isEmpty())
        for (bad in listOf("invalid", obj())) {
            refresh()
            reply("flash:list", JSONArray().put(request()))
            reply("inventory", bad)
            compose.onNodeWithText("Could not verify the requesting terminals.").assertExists()
        }
        refresh()
        reply("flash:list", JSONArray().put(request()))
        reply("inventory", obj("sessions" to JSONArray(listOf(terminal().put("canAttach", false),
            terminal().put("managed", false), terminal().put("stale", true), terminal().put("provider", "codex"),
            terminal().put("transport", "chat"), terminal().put("id", "other")))))
        compose.onNodeWithText("Observe desk / build").assertIsNotEnabled()
        refresh()
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Reconnect to review permission requests.").assertExists()
        reply("flash:list", JSONArray().put(request()))
        assertTrue(wire.sent.isEmpty())
        compose.onNodeWithText("Close").performClick()
    }

    @Test fun terminalFlashTrafficTimesOutWithoutReplayingAnApproval() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "Review fixture")
        fun methods(vararg names: String) = compose.runOnIdle {
            model.bootstrap = obj("capabilities" to JSONArray(names.toList()))
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        methods("flash:list")
        compose.onNodeWithText("Tools").performClick()
        tap("Flash Traffic")
        compose.runOnIdle { wire.reply(model, "flash:list", obj()) }
        compose.onNodeWithText("No pending requests for this terminal.").assertExists()
        tap("Flash Traffic")
        val now = System.currentTimeMillis() / 1000
        val request = obj("id" to "b".repeat(32), "hostId" to "build", "name" to "fixture", "provider" to "claude",
            "connected" to true, "state" to "pending", "tool" to "Edit", "action" to "Edit notes", "expiresAt" to now + 180)
        compose.runOnIdle {
            model.control = false
            wire.reply(model, "flash:list", JSONArray(listOf(request, JSONObject(request.toString()).put("state", "resolved"))))
        }
        compose.onNodeWithText("Take control to respond.").assertExists()
        compose.runOnIdle { model.control = true }
        compose.onNodeWithText("Approve once").assertIsNotEnabled()
        methods("flash:list", "flash:decide")
        tap("Approve once")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val decision = wire.sent.single { it.getString("method") == "flash:decide" }.getJSONArray("args").getJSONObject(0)
            assertEquals("allow", decision.getString("decision"))
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(46, java.util.concurrent.TimeUnit.SECONDS)
        }
        compose.onNodeWithText("Decision outcome unknown", substring = true).assertExists()
        assertEquals(1, wire.sent.count { it.getString("method") == "flash:decide" })
    }

    @Test fun terminalImageSelectionValidatesInputAndKeepsRepliesBoundToTheControlledPane() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "Image fixture")
        compose.runOnIdle { model.bootstrap = obj("capabilities" to JSONArray().put("image:upload")) }
        compose.onNodeWithText("Tools").performClick()
        fun tap(text: String) = compose.onNodeWithText(text).performScrollTo().performClick()
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Resize").assertIsNotEnabled()
        compose.runOnIdle { model.connected = true; model.handle = "" }
        compose.onNodeWithText("Resize").assertIsNotEnabled()
        compose.runOnIdle { model.handle = "build-handle" }
        for (result in listOf("bad", obj(), obj("text" to "Saved terminal output"))) {
            tap("History")
            compose.runOnIdle { wire.reply(model, "terminal:history", result) }
        }
        compose.onNodeWithText("Saved terminal output").assertExists()
        tap("Interrupt")
        compose.runOnIdle { wire.reply(model, "interrupt", true) }
        val activity = compose.activity
        val file = java.io.File(activity.cacheDir, "clipboard.png")
        val header = byteArrayOf(-119, 80, 78, 71, 13, 10, 26, 10)
        fun pick(bytes: ByteArray?, cancel: Boolean = false, beforeResult: () -> Unit = {}) {
            if (bytes == null) file.delete() else file.writeBytes(bytes)
            compose.runOnIdle { model.status = "" }
            tap("PNG")
            compose.runOnIdle {
                val shadow = org.robolectric.Shadows.shadowOf(activity)
                val request = shadow.nextStartedActivityForResult
                assertEquals("image/png", request.intent.type)
                beforeResult()
                shadow.receiveResult(request.intent,
                    if (cancel) android.app.Activity.RESULT_CANCELED else android.app.Activity.RESULT_OK,
                    android.content.Intent().setData(android.net.Uri.fromFile(file)))
            }
        }
        fun submitted() = wire.sent.any { it.getString("method") == "image:upload" }
        try {
            pick(null, cancel = true)
            assertTrue(!submitted())
            for (bytes in listOf(null, byteArrayOf(1, 2), header + ByteArray(750000))) {
                pick(bytes)
                compose.waitUntil(5000) { compose.runOnIdle { model.status.startsWith("Choose a PNG") } }
                assertTrue(!submitted())
            }
            val key = model.draftKey
            for (result in listOf("non-string", "different", "observer", "first", "second")) {
                compose.runOnIdle { model.handle = "build-handle"; model.control = true }
                pick(header)
                compose.waitUntil(5000) { compose.runOnIdle { submitted() } }
                compose.runOnIdle {
                    val upload = wire.sent.single { it.getString("method") == "image:upload" }.getJSONArray("args")
                    assertEquals("build-handle", upload.getString(0))
                    assertEquals(android.util.Base64.encodeToString(header, android.util.Base64.NO_WRAP), upload.getString(1))
                    if (result == "different") model.handle = "replacement"
                    if (result == "observer") model.control = false
                    wire.reply(model, "image:upload", if (result == "non-string") JSONObject.NULL else "/tmp/$result's.png")
                    if (result !in setOf("first", "second")) assertTrue(model.drafts[key].isNullOrEmpty())
                }
            }
            assertEquals(" '/tmp/first'\\''s.png' '/tmp/second'\\''s.png'", model.drafts[key])
            assertTrue(wire.sent.none { it.getString("method") == "terminal:write" })
        } finally { file.delete() }
    }

    @Test fun chatToolsSendOnlyTheChosenModelInterruptAndReviewedDraft() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            attachSocket(model).also {
                model.open(obj("key" to "host/tmux:chat", "title" to "Chat", "hostId" to "host",
                    "transport" to "chat", "chatSessionId" to "conversation"))
                it.reply(model, "chat:open", "chat-handle")
                it.reply(model, "chat:ready", obj("state" to obj("canControl" to true)))
            }
        }
        fun settle(operation: String): JSONObject = compose.runOnIdle {
            val command = wire.sent.single().getJSONArray("args").getJSONObject(1)
            assertEquals(operation, command.getString("operation"))
            assertEquals("conversation", command.getString("sessionId"))
            wire.reply(model, "chat:submit", obj("commandId" to command.getString("commandId"),
                "sessionId" to "conversation", "state" to "completed"))
            command.getJSONObject("payload")
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Model").performScrollTo().performTextReplacement("fixture-model")
        compose.onNodeWithText("Set model").performScrollTo().performClick()
        assertEquals("fixture-model", settle("model").getString("model"))
        compose.onNodeWithText("Interrupt").performScrollTo().performClick()
        assertEquals(0, settle("interrupt").length())
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Message").performTextReplacement("Original")
        compose.onNodeWithText("Send").performClick()
        assertEquals("Original", settle("send").getString("text"))
        compose.runOnIdle { model.turn = "running" }
        compose.onNodeWithText("Message").performTextReplacement("Change direction")
        compose.onNodeWithText("Steer").performClick()
        val payload = settle("steer")
        assertEquals("Change direction", payload.getString("text"))
        assertEquals("running", payload.getString("expectedTurnId"))
    }

    @Test fun savedDesktopAndRosterActionsRespectCurrentMetadataAndPins() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val address = "https://desk.tail.ts.net:443"
        val row = obj("title" to "Build work", "id" to "build", "hostId" to "desk", "key" to "desk/tmux:build")
        val inventory = obj("sessions" to JSONArray(listOf(row,
            obj("key" to "desk/tmux:other", "title" to "Other work"),
            obj("key" to "desk/tmux:third", "title" to "Third work"))))
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        compose.runOnIdle {
            model.keys.prefs.edit().putStringSet("origins", setOf(address)).apply()
            model.address = "not a link"
        }
        tap(address)
        assertEquals(address, model.address)
        compose.onNode(hasSetTextAction()).performTextReplacement("bad address")
        tap("Connect")
        compose.onNodeWithText("Use a private Tailscale address or pairing link.").assertExists()
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("metadata" to obj(
                "desk/tmux:build" to obj("project" to "Release", "pinned" to true),
                "desk/tmux:third" to obj("project" to "Other", "pinned" to false)))
            model.inventory = inventory
            attachSocket(model)
        }
        compose.onNodeWithText("Refresh").performClick()
        compose.runOnIdle {
            wire.reply(model, "inventory", inventory)
            wire.reply(model, "state", model.bootstrap)
        }
        tap("Pinned only")
        compose.onNodeWithText("Other work").assertDoesNotExist()
        compose.onNodeWithText("Third work").assertDoesNotExist()
        tap("Unpin")
        compose.runOnIdle {
            val args = wire.sent.single().getJSONArray("args")
            assertEquals("desk/tmux:build", args.getString(0))
            assertEquals(false, args.getBoolean(1))
            wire.reply(model, "session:pin", true)
            assertTrue(wire.sent.any { it.getString("method") == "inventory" })
        }
        tap("All sessions")
        compose.onNodeWithText("Other work").assertExists()
        compose.onNode(hasSetTextAction()).performTextReplacement("release")
        compose.onNodeWithText("Build work").assertExists()
        compose.onNodeWithText("Third work").assertDoesNotExist()
        compose.onNode(hasSetTextAction()).performTextReplacement("absent")
        compose.onNodeWithText("No matches.", substring = true).assertExists()
        compose.onNode(hasSetTextAction()).performTextClearance()
        tap("New session")
        tap("New session")
        compose.runOnIdle { model.inventory = obj() }
        compose.onNodeWithText("No live sessions.").assertExists()
        tap("Pinned only")
        compose.onNodeWithText("No matches.", substring = true).assertExists()
    }

    @Test fun inboxRequestsPermissionAndAcknowledgesOnlyTheSelectedItem() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val row = obj("title" to "Original", "id" to "build", "hostId" to "desk", "key" to "desk/tmux:build")
        val attention = obj("id" to "pending", "sessionKey" to "desk/tmux:build", "generation" to "v1")
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Attention"
            model.bootstrap = obj("capabilities" to JSONArray().put("alerts:stream"))
            model.inventory = obj("sessions" to JSONArray().put(row), "attention" to JSONArray().put(attention))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        val app = org.robolectric.RuntimeEnvironment.getApplication()
        val permission = android.Manifest.permission.POST_NOTIFICATIONS
        org.robolectric.Shadows.shadowOf(app).denyPermissions(permission)
        tap("Enable live alerts")
        compose.runOnIdle {
            val shadow = org.robolectric.Shadows.shadowOf(compose.activity)
            val request = requireNotNull(shadow.lastRequestedPermission)
            compose.activity.onRequestPermissionsResult(request.requestCode, arrayOf(permission),
                intArrayOf(android.content.pm.PackageManager.PERMISSION_DENIED))
        }
        compose.onNodeWithText("Notifications disabled.", substring = true).assertExists()
        org.robolectric.Shadows.shadowOf(app).grantPermissions(permission)
        tap("Enable live alerts")
        compose.onNodeWithText("Last sync", substring = true).assertExists()
        tap("Stop monitoring")
        tap("Acknowledge")
        compose.runOnIdle {
            assertEquals("pending", wire.sent.single().getJSONArray("args").getString(0))
            wire.reply(model, "acknowledge", true)
        }
        tap("Open")
        compose.runOnIdle {
            assertTrue(wire.sent.any { it.getString("method") == "terminal:open" })
            compose.activity.onBackPressedDispatcher.onBackPressed()
        }
        compose.onNodeWithText("Acknowledge").assertExists()
        compose.runOnIdle { model.inventory = obj("attention" to JSONArray().put(attention)) }
        compose.onNodeWithText("Open").assertIsNotEnabled()
    }

    @Test fun hostPanelHandlesEmptyConfigurationAndIncompleteHealthMeasurements() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            attachSocket(model)
        }
        fun tap(text: String) {
            val node = compose.onNodeWithText(text)
            if (text in setOf("Hosts & presets", "Host health")) node.performScrollTo()
            node.performClick()
        }
        fun reading(value: Any) = compose.runOnIdle { wire.reply(model, "health", value) }

        tap("Hosts & presets")
        compose.onNodeWithText("No hosts reported.").assertExists()
        compose.onNodeWithText("No presets available on this phone.").assertExists()
        tap("Refresh configuration")
        compose.runOnIdle {
            model.bootstrap = obj("settings" to obj(
                "hosts" to JSONArray(listOf(obj(), obj("id" to 1), obj("id" to " "),
                    obj("id" to "a", "name" to " ", "target" to "one", "port" to 0),
                    obj("id" to "b", "name" to 1, "target" to "two", "port" to 65536),
                    obj("id" to "c"))),
                "roe" to obj("hostDefaults" to obj("a" to "full", "b" to "provider-default")),
                "presets" to JSONArray(listOf(obj("id" to "local", "provider" to "codex"),
                    obj("id" to "another", "hostId" to 7, "provider" to "claude")))
            ))
        }
        compose.onNodeWithText("one").assertExists()
        compose.onNodeWithText("two").assertExists()
        compose.onNodeWithText("Default permissions · Full permissions").assertExists()
        compose.onNodeWithText("Default permissions · Provider default").assertExists()
        compose.onNodeWithText("codex · Host selected at launch").performScrollTo().assertExists()
        tap("Close")
        compose.runOnIdle { model.bootstrap = obj() }
        tap("Host health")
        reading("malformed")
        compose.onNodeWithText("Could not read the host measurements.").assertExists()
        tap("Refresh readings")
        reading(JSONArray().put(obj("hostId" to "a", "name" to "Alpha", "connected" to true,
            "cpuPercent" to -1, "memoryUsed" to -1, "sshRoundTripMs" to 2, "activeChannels" to 3,
            "gpu" to obj("devices" to JSONArray(listOf(obj("name" to "Board", "memoryUsed" to 1, "memoryTotal" to 2),
                obj("name" to "Unknown", "memoryUsed" to 0)))),
            "disks" to JSONArray(listOf(obj("free" to "bad"), obj("free" to 1))),
            "error" to "Disk report incomplete")))
        compose.onNodeWithText("Alpha (a)").assertExists()
        compose.onNodeWithText("GPU Board", substring = true).assertExists()
        compose.onNodeWithText("GPU Unknown", substring = true).assertDoesNotExist()
        compose.onNodeWithText("Active channels · 3").assertExists()
        compose.onNodeWithText("SSH round trip", substring = true).assertExists()
        compose.onNodeWithText("Disk report incomplete").assertExists()
        compose.onNodeWithText("Storage ", substring = true).assertDoesNotExist()
        tap("Refresh readings")
        reading(JSONArray().put(obj("hostId" to "b", "connected" to true, "cpuPercent" to 101,
            "sshRoundTripMs" to -1)).put(obj("hostId" to "c", "connected" to false, "error" to "Host offline")))
        compose.onNodeWithText("Host offline").assertExists()
        compose.onNodeWithText("CPU · ", substring = true).assertDoesNotExist()
        compose.onNodeWithText("SSH round trip", substring = true).assertDoesNotExist()
        tap("Refresh readings")
        compose.runOnIdle {
            model.inventory = obj("hosts" to JSONArray().put(obj("id" to "a")))
            model.connected = false
        }
        compose.onNodeWithText("Desktop disconnected").assertExists()
        compose.onNodeWithText("Reconnect to refresh host information.").assertExists()
        reading(JSONArray().put(obj("hostId" to "late", "name" to "Late")))
        compose.onNodeWithText("Late (late)").assertDoesNotExist()
        tap("Close")
    }

    @Test fun hostToolsKeepConfigurationAndResourceReadingsScopedToHostIds() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val hosts = JSONArray(listOf(
            obj("id" to "default", "name" to "Build", "kind" to "local", "enabled" to true),
            obj("id" to "remote", "name" to "Build", "kind" to "ssh", "target" to "build.fixture", "port" to 2222, "enabled" to true),
            obj("id" to "unused", "name" to "Standby", "kind" to "ssh", "target" to "unused.fixture", "port" to 22, "enabled" to false)
        ))
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("settings" to obj("hosts" to hosts, "presets" to JSONArray().put(obj(
                "id" to "review", "name" to "Review build", "hostId" to "remote", "provider" to "claude", "cwd" to "/repo/build",
                "roeProfile" to "gated", "attentionHooks" to true, "requiresTerminal" to true,
                "instructions" to "Private preset instructions"))))
            model.inventory = obj("hosts" to JSONArray(listOf(obj("id" to "default", "connected" to true),
                obj("id" to "remote", "connected" to false))))
            attachSocket(model)
        }
        compose.onNodeWithText("Hosts & presets").performScrollTo().performClick()
        compose.onNodeWithText("Build (default)").assertExists()
        compose.onNodeWithText("build.fixture · port 2222").assertExists()
        compose.onNodeWithText("Review build").performScrollTo().assertExists()
        compose.onNodeWithText("Working directory · /repo/build").assertExists()
        compose.onNodeWithText("Terminal required").assertExists()
        compose.onNodeWithText("Private preset instructions", substring = true).assertDoesNotExist()
        capture("host-presets", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Close").performClick()
        compose.onNodeWithText("Host health").performScrollTo().performClick()
        compose.runOnIdle {
            val reading = obj("hostId" to "default", "name" to "Local preview host", "connected" to true,
                "cpuPercent" to 31, "memoryUsed" to 2_147_483_648L, "memoryTotal" to 4_294_967_296L,
                "disks" to JSONArray().put(obj("path" to "/", "free" to 4_000_000_000L, "total" to 8_000_000_000L)),
                "sampledAt" to System.currentTimeMillis())
            wire.reply(model, "health", JSONArray().put(reading))
        }
        compose.onNodeWithText("Build (default)").assertExists()
        compose.onNodeWithText("Build (remote)").assertExists()
        compose.onNodeWithText("Standby (unused)").assertExists()
        compose.onNodeWithText("CPU · ${"%.1f".format(31.0)}%").assertExists()
        compose.onNodeWithText("Storage /", substring = true).assertExists()
        compose.onNodeWithText("Unavailable").assertExists()
        compose.onNodeWithText("Disabled").assertExists()
        capture("host-health", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.runOnIdle {
            assertTrue(wire.sent.all { it.optString("method") in listOf("state", "inventory", "health") })
        }
    }

    @Test fun scheduledRunRecoveryKeepsRetryAndOutputScopedToTheReviewedRun() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val name = "hq-123456789abc"
        val launch = "e".repeat(32)
        val run = obj("id" to "run-qa", "jobId" to "daily", "jobName" to "Daily tests", "hostId" to "qa",
            "provider" to "codex", "status" to "unknown", "sessionKey" to "qa/tmux:$name", "launchId" to launch,
            "retryBlocked" to true, "startedAt" to "2026-06-01T04:00:00Z", "error" to "Launch acknowledgement unavailable")
        val noIdentity = obj("id" to "run-build", "jobId" to "daily-build", "jobName" to "Build tests", "hostId" to "build",
            "provider" to "codex", "status" to "failed", "retryBlocked" to true, "startedAt" to "2026-06-01T05:00:00Z",
            "exitCode" to 2, "durationMs" to 1400)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("scheduled:runs", "scheduled:retry", "scheduled:reconcile")),
                "settings" to obj("hosts" to JSONArray(listOf(obj("id" to "qa", "name" to "QA"),
                    obj("id" to "build", "name" to "Build")))))
            model.inventory = obj("sessions" to JSONArray(listOf("qa" to "a", "build" to "b").map { (host, generation) ->
                obj("key" to "$host/tmux:$name", "id" to name, "hostId" to host, "transport" to "terminal",
                    "canAttach" to true, "terminalGeneration" to generation.repeat(64))
            }))
            attachSocket(model)
        }
        compose.onNodeWithText("Scheduled jobs").performScrollTo().performClick()
        compose.runOnIdle { wire.reply(model, "scheduled:runs", JSONArray(listOf(run, noIdentity))) }
        val list = compose.onNode(hasAnyAncestor(isDialog()) and hasScrollAction())
        fun row(label: String): SemanticsNodeInteraction {
            list.performScrollToNode(hasText(label))
            return compose.onNodeWithText(label)
        }
        row("Launch acknowledgement unavailable").assertExists()
        row("Exit code 2 · ${"%.1f".format(1.4)} s").assertExists()
        row("Original launch identity unavailable. Reconcile the history first.").assertExists()
        row("Request retry").assertIsEnabled()
        assertEquals(1, compose.onAllNodesWithText("Request retry").fetchSemanticsNodes().size)
        row("Request retry").performClick()
        compose.onNodeWithText("Queue a retry for Daily tests on QA (qa)?", substring = true).assertExists()
        compose.onNodeWithText(launch, substring = true).assertExists()
        capture("scheduled-run-retry", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "scheduled:retry" }) }
        row("Request retry").performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "scheduled:retry" }.getJSONArray("args")
            assertEquals(1, args.length())
            assertEquals("run-qa", args.getString(0))
            wire.reply(model, "scheduled:retry", JSONArray(listOf(org.json.JSONObject(run.toString()).put("retryRequested", true), noIdentity)))
        }
        row("Retry queued").assertExists()
        compose.onNodeWithText("Request retry").assertDoesNotExist()
        row("Open output · qa").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
            assertEquals(name, args.getString(0))
            assertEquals("qa", args.getString(3))
            assertEquals("a".repeat(64), args.getString(4))
            assertTrue(wire.sent.none { it.optString("method") == "terminal:take" || it.optString("method") == "create" })
        }
    }

    @Test fun scheduledRunsReadTheRetryOutcomeOnReconnectWithoutResendingIt() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val run = obj("id" to "run-fixture", "jobName" to "Fixture tests", "hostId" to "qa", "status" to "uncertain",
            "provider" to "codex", "retryBlocked" to true, "launchId" to "b".repeat(32), "startedAt" to "2026-06-01T04:00:00Z")
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("scheduled:runs", "scheduled:retry", "scheduled:reconcile")))
            attachSocket(model)
        }
        compose.onNodeWithText("Scheduled jobs").performScrollTo().performClick()
        compose.runOnIdle { wire.reply(model, "scheduled:runs", JSONArray().put(run)) }
        compose.onNodeWithText("Request retry").performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.optString("method") == "scheduled:retry" })
            model.leaveForeground()
        }
        compose.onNodeWithText("Reconnect to read scheduled run history.").assertExists()
        val restored = compose.runOnIdle { attachSocket(model) }
        compose.waitUntil(5000) { compose.runOnIdle { restored.sent.any { it.optString("method") == "scheduled:runs" } } }
        val queued = JSONArray().put(run.put("retryRequested", true))
        compose.runOnIdle { restored.reply(model, "scheduled:runs", queued) }
        compose.onNodeWithText("Retry queued").assertExists()
        compose.onNodeWithText("Request retry").assertDoesNotExist()
        compose.onNodeWithText("Reconcile history").performClick()
        compose.runOnIdle {
            val reconcile = restored.sent.single { it.optString("method") == "scheduled:reconcile" }
            assertEquals(0, reconcile.getJSONArray("args").length())
            restored.reply(model, "scheduled:reconcile", queued)
            assertTrue(restored.sent.none { it.optString("method") == "scheduled:retry" || it.optString("method") == "create" })
        }
        compose.onNodeWithText("Scheduled history reconciled.").assertExists()
    }

    @Test fun loopBreakerRequiresControlledReviewAndTheExactFaultForActions() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val name = "hq-112233445566"
        val faultId = "c".repeat(32)
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("key" to "qa/tmux:$name", "id" to name, "title" to "Test Claude", "hostId" to "qa",
                "hostName" to "QA", "transport" to "terminal", "provider" to "claude", "managed" to true, "loopBreaker" to true)
            model.handle = "qa-observer"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("loop:review", "loop:interrupt", "loop:reset")))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        fun confirm(label: String) {
            tap(label)
            compose.onNodeWithText("Confirm").performClick()
        }
        fun fault(status: String, host: String = "qa", result: String = "") = obj("id" to faultId,
            "sessionKey" to "$host/tmux:$name", "label" to "Repeated tool failure", "count" to 3, "status" to status,
            "detail" to "The same build command failed three times.", "at" to "2026-06-01T10:00:00Z", "result" to result)
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Review current fault").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("Take control").performClick()
        reply("terminal:take", obj("canControl" to true))
        tap("Review current fault")
        compose.onNodeWithText("the configured auto-interrupt", substring = true).assertExists()
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "loop:review" }) }
        confirm("Review current fault")
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "loop:review" }.getJSONArray("args")
            assertEquals(listOf(name, "qa"), (0 until args.length()).map(args::getString))
        }
        reply("loop:review", fault("review", host = "build"))
        compose.onNodeWithText("Interrupt reviewed pane").assertDoesNotExist()
        confirm("Review current fault")
        reply("loop:review", fault("review"))
        compose.onNodeWithText("The same build command failed three times.").performScrollTo().assertExists()
        tap("Interrupt reviewed pane")
        compose.onNodeWithText("QA (qa) / $name", substring = true).assertExists()
        capture("loop-breaker-review", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "loop:interrupt" }) }
        confirm("Interrupt reviewed pane")
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "loop:interrupt" }.getJSONArray("args")
            assertEquals(listOf(name, "qa", faultId), (0 until args.length()).map(args::getString))
        }
        reply("loop:interrupt", fault("unknown", result = "Could not verify the interrupt outcome."))
        compose.onNodeWithText("Could not verify the interrupt outcome.").performScrollTo().assertExists()
        compose.onNodeWithText("Interrupt reviewed pane").assertIsNotEnabled()
        compose.onNodeWithText("Reset reviewed fault").assertIsNotEnabled()
        confirm("Review current fault")
        reply("loop:review", fault("interrupted", result = "One scoped interrupt was accepted."))
        confirm("Reset reviewed fault")
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "loop:reset" }.getJSONArray("args")
            assertEquals(listOf(name, "qa", faultId), (0 until args.length()).map(args::getString))
        }
        reply("loop:reset", org.json.JSONObject.NULL)
        compose.onNodeWithText("Fault reset.").performScrollTo().assertExists()
        compose.onNodeWithText("Reset reviewed fault").assertDoesNotExist()
    }

    @Test fun loopFaultQueueOpensTheRecordedHostWithoutTakingControl() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val name = "hq-112233445566"
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("loop:review", "loop:interrupt", "loop:reset")))
            attachSocket(model)
        }
        compose.onNodeWithText("Faults").performScrollTo().performClick()
        compose.runOnIdle {
            val sessions = JSONArray(listOf("build" to "b", "qa" to "a").map { (host, marker) ->
                obj("key" to "$host/tmux:$name", "id" to name, "hostId" to host, "hostName" to host,
                    "transport" to "terminal", "provider" to "claude", "managed" to true,
                    "canAttach" to true, "terminalGeneration" to marker.repeat(64))
            })
            val faults = JSONArray(listOf("qa", "offline").map { host ->
                obj("id" to "d".repeat(32), "sessionKey" to "$host/tmux:$name", "label" to "Repeated failure",
                    "count" to 2, "status" to "review", "detail" to "Check $host output")
            })
            wire.reply(model, "inventory", obj("sessions" to sessions, "faults" to faults))
            assertTrue(wire.sent.none { it.optString("method") in listOf("terminal:open", "terminal:take", "loop:review") })
        }
        val list = compose.onNode(hasAnyAncestor(isDialog()) and hasScrollAction())
        list.performScrollToNode(hasText("Observe offline/tmux:$name"))
        compose.onNodeWithText("Observe offline/tmux:$name").assertIsNotEnabled()
        list.performScrollToNode(hasText("Observe qa / $name"))
        compose.onNodeWithText("Observe qa / $name").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
            assertEquals(name, args.getString(0))
            assertEquals("qa", args.getString(3))
            assertEquals("a".repeat(64), args.getString(4))
            assertTrue(wire.sent.none { it.optString("method").startsWith("loop:") || it.optString("method") == "terminal:take" })
        }
    }

    @Test fun flashQueueJumpsOnlyToTheRequestingHostAndTerminalGeneration() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("flash:list", "flash:decide")))
            attachSocket(model)
        }
        compose.onNodeWithText("Flash Traffic").performScrollTo().performClick()
        val now = System.currentTimeMillis() / 1000
        compose.runOnIdle {
            val requests = JSONArray(listOf("build", "qa", "offline", "archived").mapIndexed { index, host ->
                obj("hostId" to host, "hostName" to host, "name" to "alpha", "provider" to "claude",
                    "state" to if (host == "archived") "resolved" else "pending", "connected" to (host != "offline"),
                    "id" to "$index".repeat(32), "tool" to "Edit", "action" to "Review $host file",
                    "createdAt" to now, "expiresAt" to now + 60, "branch" to "fixture")
            })
            wire.reply(model, "flash:list", requests)
        }
        compose.waitUntil(5000) { compose.runOnIdle { wire.sent.any { it.optString("method") == "inventory" } } }
        compose.runOnIdle {
            val rows = JSONArray(listOf("build" to "b", "qa" to "a", "offline" to "c", "archived" to "d").map { (host, marker) ->
                obj("key" to "$host/tmux:alpha", "id" to "alpha", "hostId" to host, "hostName" to host, "provider" to "claude",
                    "transport" to "terminal", "canAttach" to true, "managed" to true, "terminalGeneration" to marker.repeat(64))
            })
            wire.reply(model, "inventory", obj("sessions" to rows))
            assertTrue(wire.sent.none { it.optString("method") in listOf("terminal:open", "terminal:take", "flash:decide") })
        }
        val list = compose.onNode(hasAnyAncestor(isDialog()) and hasScrollAction())
        fun row(label: String): SemanticsNodeInteraction {
            list.performScrollToNode(hasText(label))
            return compose.onNodeWithText(label)
        }
        row("Review qa file").assertExists()
        row("Observe offline / alpha").assertIsNotEnabled()
        row("Observe archived / alpha").assertIsNotEnabled()
        list.performScrollToIndex(0)
        row("Observe qa / alpha").assertIsEnabled()
        capture("flash-queue-hosts", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Observe qa / alpha").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
            assertEquals("alpha", args.getString(0))
            assertEquals("qa", args.getString(3))
            assertEquals("a".repeat(64), args.getString(4))
            assertTrue(wire.sent.none { it.optString("method") in listOf("terminal:take", "flash:decide") })
            assertTrue(!model.control)
        }
    }

    @Test fun flashDecisionExpiresWhileTheUserReviewsTheAction() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("id" to "alpha", "key" to "build/tmux:alpha", "hostId" to "build",
                "hostName" to "Build", "title" to "alpha", "provider" to "claude")
            model.bootstrap = obj("capabilities" to JSONArray(listOf("flash:list", "flash:decide")))
            model.handle = "controlled-terminal"
            model.control = true
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Flash Traffic").performScrollTo().performClick()
        val expiry = System.currentTimeMillis() / 1000 + 30
        compose.runOnIdle {
            wire.reply(model, "flash:list", JSONArray().put(obj("hostId" to "build", "name" to "alpha", "state" to "pending",
                "connected" to true, "id" to "d".repeat(32), "tool" to "Edit", "action" to "Review exact change",
                "provider" to "claude", "expiresAt" to expiry)))
        }
        compose.onNodeWithText("Approve once").performScrollTo().performClick()
        compose.runOnIdle {
            val before = android.os.SystemClock.elapsedRealtime()
            org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(35, java.util.concurrent.TimeUnit.SECONDS)
            assertTrue(android.os.SystemClock.elapsedRealtime() - before >= 35_000)
        }
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            assertTrue(wire.sent.none { it.optString("method") == "flash:decide" })
            assertEquals("Permission request or terminal control changed. Refresh Flash Traffic.", model.status)
        }
    }

    @Test fun opOrdersApplyOnlyTheDraftAndRevisionShownInReview() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("oporder:list", "oporder:preview", "oporder:enroll",
                "oporder:save", "oporder:cancel")), "settings" to obj("hosts" to JSONArray().put(obj("id" to "build", "name" to "Build"))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun fill(label: String, text: String) = compose.onNodeWithText(label).performScrollTo().performTextReplacement(text)
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        fun preview(revision: String, checkout: String, ready: Boolean) = obj("ready" to ready, "repository" to checkout,
            "revision" to revision, "unsupported" to JSONArray(), "changes" to JSONArray().put(obj("path" to "AGENTS.md",
                "status" to if (ready) "update" else "conflict", "diff" to "+ Reviewed project guidance")))
        tap("OpOrders")
        reply("oporder:list", JSONArray())
        tap("Add OpOrder")
        fill("Remote Git worktree root", "/work/build")
        fill("Shared instructions", "Initial project guidance")
        tap("Preview remote changes")
        reply("oporder:preview", preview("a".repeat(64), "/work/build", false))
        compose.onNodeWithText("AGENTS.md · conflict").performScrollTo().assertExists()
        compose.onNodeWithText("Apply and enable sync").assertIsNotEnabled()
        tap("Preview remote changes")
        reply("oporder:preview", preview("b".repeat(64), "/work/build", true))
        fill("Shared instructions", "Reviewed project guidance")
        compose.onNodeWithText("Apply and enable sync").performScrollTo().assertIsNotEnabled()
        tap("Preview remote changes")
        val reviewed = compose.runOnIdle {
            val draft = wire.sent.single { it.optString("method") == "oporder:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals("build", draft.getString("hostId"))
            assertEquals("/work/build", draft.getString("repository"))
            assertEquals("Reviewed project guidance", draft.getString("instructions"))
            assertEquals(0, draft.getJSONArray("mcp").length())
            draft
        }
        val revision = "c".repeat(64)
        reply("oporder:preview", preview(revision, "/work/build", true))
        compose.onNodeWithText("+ Reviewed project guidance").performScrollTo().assertExists()
        tap("Apply and enable sync")
        compose.onNodeWithText("Build (build) · /work/build", substring = true).assertExists()
        capture("oporder-review", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "oporder:enroll" }) }
        tap("Apply and enable sync")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "oporder:enroll" }.getJSONArray("args")
            assertEquals(reviewed.toString(), args.getJSONObject(0).toString())
            assertEquals(revision, args.getString(1))
        }
        val saved = org.json.JSONObject(reviewed.toString()).put("enabled", true)
        reply("oporder:enroll", obj("opOrders" to JSONArray().put(saved)))
        compose.onNodeWithText("OpOrder applied.").performScrollTo().assertExists()
        tap("Pause sync")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "oporder:save" }.getJSONArray("args")
            assertEquals(saved.toString(), args.getJSONObject(0).toString())
            assertTrue(!args.getBoolean(1))
        }
        val paused = org.json.JSONObject(saved.toString()).put("enabled", false)
        reply("oporder:save", obj("opOrders" to JSONArray().put(paused)))
        compose.onNodeWithText("Sync paused.").performScrollTo().assertExists()
        tap("Remove OpOrder")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "oporder:save" }.getJSONArray("args")
            assertEquals(paused.toString(), args.getJSONObject(0).toString())
            assertTrue(args.getBoolean(1))
        }
        reply("oporder:save", obj("opOrders" to JSONArray()))
        compose.onNodeWithText("OpOrder removed.").performScrollTo().assertExists()
        compose.onNodeWithText("Remove OpOrder").assertDoesNotExist()
    }

    @Test fun opOrdersDiscardAnUnansweredApplyAndReloadAfterReconnect() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val saved = obj("version" to 1, "id" to "order-123", "hostId" to "qa", "repository" to "/work/checkout",
            "enabled" to false, "instructions" to "QA instructions", "mcp" to JSONArray(),
            "overrides" to obj("claude" to "", "antigravity" to "", "codex" to ""))
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("oporder:list", "oporder:preview", "oporder:enroll",
                "oporder:save", "oporder:cancel")), "settings" to obj("hosts" to JSONArray(listOf(
                obj("id" to "build", "name" to "Build"), obj("id" to "qa", "name" to "QA")))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun fill(label: String, text: String) = compose.onNodeWithText(label).performScrollTo().performTextReplacement(text)
        fun preview(checkout: String) = obj("ready" to true, "repository" to checkout, "revision" to "d".repeat(64),
            "unsupported" to JSONArray(), "changes" to JSONArray().put(obj("path" to "AGENTS.md", "status" to "create")))
        tap("OpOrders")
        compose.runOnIdle { wire.reply(model, "oporder:list", JSONArray().put(saved)) }
        fill("MCP servers (JSON array)", "{}")
        tap("Preview remote changes")
        compose.onNodeWithText("MCP servers must be a JSON array.").performScrollTo().assertExists()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "oporder:preview" }) }
        fill("MCP servers (JSON array)", "[]")
        tap("Preview remote changes")
        compose.runOnIdle { wire.reply(model, "oporder:preview", preview("/work/other")) }
        compose.onNodeWithText("The preview did not match this checkout or had an invalid revision.").performScrollTo().assertExists()
        compose.onNodeWithText("Apply and enable sync").assertIsNotEnabled()
        tap("Preview remote changes")
        compose.runOnIdle { wire.reply(model, "oporder:preview", preview("/work/checkout")) }
        tap("Apply and enable sync")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.optString("method") == "oporder:enroll" })
            model.leaveForeground()
        }
        compose.onNodeWithText("Reconnect to read the latest enrollment state.").assertExists()
        val restored = compose.runOnIdle { attachSocket(model) }
        compose.waitUntil(5000) { compose.runOnIdle { restored.sent.any { it.optString("method") == "oporder:list" } } }
        compose.runOnIdle {
            assertTrue(restored.sent.none { it.optString("method") == "oporder:enroll" })
            restored.reply(model, "oporder:list", JSONArray().put(saved))
        }
        compose.onNodeWithText("Apply and enable sync").assertIsNotEnabled()
    }

    @Test fun historyCleanupRequiresReviewOfTheExactEligibleSelection() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj(
                "capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute")),
                "settings" to obj("hosts" to JSONArray().put(obj("id" to "build", "name" to "Build host")))
            )
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        tap("History cleanup")
        reply("cleanup:state", obj("results" to JSONArray(), "lastRuns" to obj()))
        tap("Preview old histories")
        compose.runOnIdle {
            val input = wire.sent.single { it.optString("method") == "cleanup:preview" }
                .getJSONArray("args").getJSONObject(0)
            assertEquals("build", input.getString("hostId"))
            assertEquals("codex", input.getString("provider"))
            assertEquals(30, input.getInt("days"))
            assertTrue(!input.getBoolean("allowPinned") && !input.has("ids"))
        }
        reply("cleanup:preview", obj("token" to "preview-build", "hostId" to "build", "provider" to "codex",
            "days" to 30, "allowPinned" to false, "expiresAt" to System.currentTimeMillis() + 300_000,
            "items" to JSONArray(listOf(
                obj("key" to "build/codex:history-old", "id" to "history-old", "title" to "Old notes",
                    "provider" to "codex", "eligible" to true, "files" to JSONArray().put("history/notes.jsonl")),
                obj("key" to "build/codex:history-live", "id" to "history-live", "title" to "Live notes",
                    "provider" to "codex", "eligible" to false, "reason" to "Session is live"),
                obj("key" to "build/codex:history-other", "id" to "history-other", "title" to "Other notes",
                    "provider" to "codex", "eligible" to true)
            ))))
        compose.onNodeWithText("Delete selected histories").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("Live notes").performScrollTo().assertIsNotEnabled()
        tap("Review 1 path")
        compose.onNodeWithText("history/notes.jsonl").performScrollTo().assertExists()
        tap("Old notes")
        tap("Old notes")
        compose.onNodeWithText("Delete selected histories").assertIsNotEnabled()
        tap("Old notes")
        tap("Delete selected histories")
        compose.onNodeWithText("Permanently delete 1 history from Build host (build)", substring = true).assertExists()
        capture("history-cleanup-review", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "cleanup:execute" }) }
        tap("Delete selected histories")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "cleanup:execute" }.getJSONArray("args")
            assertEquals("preview-build", args.getString(0))
            assertEquals(listOf("build/codex:history-old"), (0 until args.getJSONArray(1).length()).map {
                args.getJSONArray(1).getString(it)
            })
        }
        reply("cleanup:execute", JSONArray().put(obj("key" to "build/codex:history-old", "hostId" to "build",
            "provider" to "codex", "status" to "skipped", "detail" to "History changed after review")))
        compose.onNodeWithText("History changed after review", substring = true).performScrollTo().assertExists()
        compose.onNodeWithText("Delete selected histories").assertDoesNotExist()
    }

    @Test fun savedHistoryPreviewRejectsAResponseForAnotherConversation() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val id = "conversation-123"
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute")),
                "settings" to obj("hosts" to JSONArray().put(obj("id" to "build", "name" to "Build"))))
            model.inventory = obj("sessions" to JSONArray().put(obj("id" to id, "key" to "build/claude:$id",
                "title" to "Saved build notes", "kind" to "conversation", "provider" to "claude", "hostId" to "build",
                "canAttach" to false)))
            attachSocket(model)
        }
        compose.onNodeWithText("Clean up this history").performScrollTo().performClick()
        compose.onNodeWithText("Preview selected history").performScrollTo().performClick()
        compose.runOnIdle {
            val input = wire.sent.single { it.optString("method") == "cleanup:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals("build", input.getString("hostId"))
            assertEquals("claude", input.getString("provider"))
            assertEquals(1, input.getJSONArray("ids").length())
            assertEquals(id, input.getJSONArray("ids").getString(0))
            wire.reply(model, "cleanup:preview", obj("token" to "other-preview", "hostId" to "build", "provider" to "claude",
                "days" to 30, "allowPinned" to false, "expiresAt" to System.currentTimeMillis() + 300_000,
                "items" to JSONArray().put(obj("key" to "build/claude:another-id", "id" to "another-id", "eligible" to true))))
        }
        compose.onNodeWithText("did not match the requested scope", substring = true).performScrollTo().assertExists()
        compose.onNodeWithText("Delete selected histories").assertDoesNotExist()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "cleanup:execute" }) }
    }

    @Test fun retentionSavesTheReviewedBaselineAndKeepsOtherPolicies() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val untouched = obj("hostId" to "qa", "provider" to "opencode", "days" to 90, "enabled" to true)
        val before = obj("hosts" to JSONArray(listOf(obj("id" to "build", "name" to "Build"), obj("id" to "qa", "name" to "QA"))),
            "presets" to JSONArray(), "cleanup" to JSONArray().put(untouched), "notifications" to false)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute",
                "cleanup:save-retention")), "settings" to before)
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("History cleanup")
        tap("Automatic retention")
        tap("Automatically delete old, unpinned histories")
        compose.onNodeWithText("Retention age in days").performScrollTo().performTextReplacement("60")
        tap("Preview retention / run now")
        compose.runOnIdle {
            val input = wire.sent.single { it.optString("method") == "cleanup:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals(60, input.getInt("days"))
            assertTrue(!input.getBoolean("allowPinned") && !input.has("ids"))
            wire.reply(model, "cleanup:preview", obj("token" to "retention-preview", "hostId" to "build", "provider" to "codex",
                "days" to 60, "allowPinned" to false, "expiresAt" to System.currentTimeMillis() + 300_000, "items" to JSONArray()))
        }
        tap("Save retention")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "cleanup:save-retention" }.getJSONArray("args")
            assertEquals(before.toString(), args.getJSONObject(1).toString())
            val policies = args.getJSONArray(0)
            assertEquals(2, policies.length())
            assertEquals(untouched.toString(), policies.getJSONObject(0).toString())
            assertEquals(obj("hostId" to "build", "provider" to "codex", "days" to 60, "enabled" to true).toString(),
                policies.getJSONObject(1).toString())
            wire.reply(model, "cleanup:save-retention", org.json.JSONObject(before.toString()).put("cleanup", policies))
        }
        compose.onNodeWithText("Retention saved.").performScrollTo().assertExists()
        compose.onNodeWithText("Delete selected histories").assertDoesNotExist()
    }

    @Test fun historyCleanupReconnectReadsOutcomesWithoutResendingDeletion() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val key = "qa/antigravity:saved-123"
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("cleanup:state", "cleanup:preview", "cleanup:execute")),
                "settings" to obj("hosts" to JSONArray(listOf(obj("id" to "build", "name" to "Build"),
                    obj("id" to "qa", "name" to "QA")))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("History cleanup")
        tap("History host · Build (build)")
        compose.onNodeWithText("QA (qa)").performClick()
        tap("History provider · Codex")
        compose.onNodeWithText("Antigravity").performClick()
        compose.onNodeWithText("Minimum age in days").performScrollTo().performTextReplacement("0")
        compose.onNodeWithText("Preview old histories").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("Minimum age in days").performTextReplacement("45")
        tap("Include pinned histories in this preview")
        tap("Preview old histories")
        compose.runOnIdle {
            val input = wire.sent.single { it.optString("method") == "cleanup:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals("qa", input.getString("hostId"))
            assertEquals("antigravity", input.getString("provider"))
            assertEquals(45, input.getInt("days"))
            assertTrue(input.getBoolean("allowPinned"))
            wire.reply(model, "cleanup:preview", obj("token" to "qa-first", "hostId" to "qa", "provider" to "antigravity",
                "days" to 45, "allowPinned" to true, "expiresAt" to System.currentTimeMillis() + 300_000,
                "items" to JSONArray().put(obj("key" to key, "id" to "saved-123", "title" to "Shared name", "eligible" to true))))
        }
        tap("Shared name")
        tap("Delete selected histories")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.optString("method") == "cleanup:execute" })
            model.leaveForeground()
        }
        compose.onNodeWithText("Reconnect to review cleanup outcomes.").assertExists()
        val restored = compose.runOnIdle { attachSocket(model) }
        compose.waitUntil(5000) { compose.runOnIdle { restored.sent.any { it.optString("method") == "cleanup:state" } } }
        compose.runOnIdle {
            restored.reply(model, "cleanup:state", obj("lastRuns" to obj(), "results" to JSONArray(listOf(
                obj("key" to key, "hostId" to "qa", "provider" to "antigravity", "status" to "unknown",
                    "detail" to "Check QA before taking further action"),
                obj("key" to "build/antigravity:saved-123", "hostId" to "build", "provider" to "antigravity",
                    "status" to "deleted", "detail" to "Different host result")
            ))))
            assertTrue(restored.sent.none { it.optString("method") in listOf("cleanup:preview", "cleanup:execute") })
        }
        compose.onNodeWithText("Check QA before taking further action", substring = true).performScrollTo().assertExists()
        compose.onNodeWithText("Different host result", substring = true).assertDoesNotExist()
        compose.onNodeWithText("Delete selected histories").assertDoesNotExist()
    }

    @Test fun worktreeDiffIgnoresLateRepliesForPreviouslySelectedFiles() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val operation = "1".repeat(32)
        val name = "hq-123456789abc"
        val firstFile = "a".repeat(64)
        val secondFile = "b".repeat(64)
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("id" to name, "key" to "build/tmux:$name", "hostId" to "build",
                "hostName" to "Build", "title" to "Build fixture", "worktreeOperation" to operation)
            model.handle = "observer"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("diff:files", "diff:detail")))
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Changed files").performScrollTo().performClick()
        compose.runOnIdle {
            wire.reply(model, "diff:files", JSONArray(listOf(obj("id" to firstFile, "path" to "src/first.rs"),
                obj("id" to secondFile, "path" to "src/second.rs"))))
        }
        compose.onNodeWithText("src/first.rs").performScrollTo().performClick()
        compose.onNodeWithText("src/second.rs").performScrollTo().performClick()
        compose.runOnIdle {
            val requests = wire.sent.filter { it.getString("method") == "diff:detail" }
            val (first, second) = requests
            val target = second.getJSONArray("args").getJSONObject(0)
            assertEquals("build", target.getString("hostId"))
            assertEquals(name, target.getString("name"))
            assertEquals(operation, target.getString("operationId"))
            assertEquals(secondFile, target.getString("fileId"))
            model.receive(obj("id" to second.getString("id"), "result" to obj("summary" to "Second file changes",
                "staged" to JSONArray().put(obj("text" to "@@ -1 +1 @@\n-old\n+new")),
                "unstaged" to JSONArray().put(obj("text" to "@@ -2 +2 @@\n-draft\n+reviewed")))))
            model.receive(obj("id" to first.getString("id"), "result" to obj("summary" to "Older first file changes")))
        }
        compose.onNodeWithText("Second file changes", substring = true).assertExists()
        compose.onNodeWithText("Older first file changes", substring = true).assertDoesNotExist()
        compose.onNodeWithText("Staged").assertExists()
        compose.onNodeWithText("Unstaged").assertExists()
        capture("worktree-diff", requireNotNull(ShadowDialog.getLatestDialog().window))

        compose.onNodeWithText("Refresh changes").performClick()
        compose.onNodeWithText("Reading changed files…").assertExists()
        compose.onNodeWithText("Second file changes", substring = true).assertDoesNotExist()
        compose.runOnIdle { wire.reply(model, "diff:files", JSONArray()) }
        compose.onNodeWithText("No changed files.").assertExists()
        compose.onNodeWithText("Refresh changes").performClick()
        compose.runOnIdle {
            val request = wire.sent.single { it.getString("method") == "diff:files" }
            model.receive(obj("id" to request.getString("id"), "error" to "Worktree no longer available"))
            assertTrue(wire.sent.none { it.getString("method") in listOf("terminal:take", "diff:hunk") })
        }
        compose.onNode(hasAnyAncestor(isDialog()) and hasText("Worktree no longer available")).assertExists()
        compose.onNodeWithText("No changed files.").assertDoesNotExist()
    }

    @Test fun worktreeDiffDiscardsEvidenceWhenTheTerminalGenerationChanges() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val name = "hq-123456789abc"
        fun session(generation: String) = obj("id" to name, "key" to "build/tmux:$name", "hostId" to "build",
            "hostName" to "Build", "title" to "Build fixture", "worktreeOperation" to "1".repeat(32),
            "terminalGeneration" to generation.repeat(64))
        val old = session("a")
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = old
            model.inventory = obj("sessions" to JSONArray().put(old))
            model.handle = "observer"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("diff:files", "diff:detail")))
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Changed files").performScrollTo().performClick()
        compose.runOnIdle {
            wire.reply(model, "diff:files", JSONArray().put(obj("id" to "a".repeat(64), "path" to "src/main.rs")))
        }
        compose.onNodeWithText("src/main.rs").performScrollTo().performClick()
        compose.onNodeWithText("Reading diff…").assertExists()
        compose.runOnIdle {
            model.inventory = obj("sessions" to JSONArray().put(session("b")))
            wire.reply(model, "diff:detail", obj("summary" to "Previous terminal evidence"))
        }
        compose.onNodeWithText("Previous terminal evidence").assertDoesNotExist()
        compose.onNodeWithText("This worktree view is stale.", substring = true).assertExists()
        compose.onNodeWithText("Refresh changes").assertIsNotEnabled()
    }

    @Test fun terminalToolsKeepRequestsScopedToTheObservedHost() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("id" to "alpha", "key" to "build/tmux:alpha", "hostId" to "build",
                "hostName" to "Build", "title" to "alpha", "worktreeOperation" to "1".repeat(32))
            model.handle = "observer"
            model.bootstrap = obj("capabilities" to JSONArray(listOf("metadata:read", "metadata:update",
                "tunnel:list", "tunnel:open", "flash:list", "flash:decide", "diff:files", "diff:detail")))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun reply(method: String, result: Any) = compose.runOnIdle { wire.reply(model, method, result) }
        compose.onNodeWithText("Tools").performClick()
        tap("Notes & project")
        reply("metadata:read", obj("notes" to "Test notes", "project" to "Release"))
        compose.onNodeWithText("Test notes").performScrollTo().performTextReplacement("Updated notes")
        tap("Save notes")
        compose.runOnIdle {
            val args = wire.sent.single { it.getString("method") == "metadata:update" }.getJSONArray("args")
            assertEquals("build/tmux:alpha", args.getString(0))
            assertEquals("Updated notes", args.getJSONObject(1).getString("notes"))
        }
        reply("metadata:update", obj())
        tap("Development previews")
        reply("tunnel:list", JSONArray().put(obj("url" to "http://localhost:5173")))
        tap("Open http://localhost:5173 in browser")
        reply("tunnel:open", "https://other.tail.ts.net:8443")
        compose.runOnIdle { assertEquals("Invalid isolated preview address.", model.status) }
        tap("Changed files")
        reply("diff:files", JSONArray().put(obj("id" to "file-1", "path" to "src/main.rs")))
        tap("src/main.rs")
        reply("diff:detail", obj("summary" to "one change"))
        compose.onNodeWithText("one change").assertExists()
        compose.onNodeWithText("Close").performClick()
        tap("Flash Traffic")
        val expires = System.currentTimeMillis() / 1000 + 60
        reply("flash:list", JSONArray(listOf("other" to "a", "build" to "b").map { (host, marker) ->
            obj("hostId" to host, "name" to "alpha", "state" to "pending", "connected" to true,
                "id" to marker.repeat(32), "tool" to "test", "action" to "review", "provider" to "claude", "expiresAt" to expires)
        }))
        compose.onNodeWithText("Take control to respond.").assertExists()
        compose.onNodeWithText("Approve once").assertIsNotEnabled()
        compose.onNodeWithText("Take control").performClick()
        reply("terminal:take", obj("canControl" to true))
        tap("Deny")
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.getString("method") == "flash:decide" }) }
        tap("Deny")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val decision = wire.sent.single { it.getString("method") == "flash:decide" }
                .getJSONArray("args").getJSONObject(0)
            assertEquals("b".repeat(32), decision.getString("id"))
            assertEquals("deny", decision.getString("decision"))
        }
        reply("flash:decide", obj())
        compose.onNodeWithText("Deny").assertDoesNotExist()
    }

    @Test fun terminalResizeUsesTheMeasuredPhoneViewport() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("id" to "alpha", "key" to "build/tmux:alpha", "hostId" to "build", "title" to "Terminal fixture")
            model.handle = "observed-terminal"
            model.control = true
            model.transcript = "Terminal ready"
            attachSocket(model)
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Resize").performScrollTo().assertIsEnabled().performClick()
        compose.runOnIdle {
            val resize = wire.sent.single { it.getString("method") == "terminal:resize" }.getJSONArray("args")
            assertEquals("observed-terminal", resize.getString(0))
            assertTrue(resize.getInt(1) in 20..400 && resize.getInt(2) in 3..150)
            assertTrue(resize.getInt(1) != 48 || resize.getInt(2) != 24)
        }
        capture("terminal-resize")
    }

    @Test fun anUnansweredLaunchRequiresReviewAfterThePhoneReconnects() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val original = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("settings" to obj("hosts" to JSONArray().put(obj("id" to "desk", "name" to "Desk"))))
            attachSocket(model)
        }
        compose.onNodeWithText("New session").performClick()
        compose.onNodeWithText("terminal").performScrollTo().performClick()
        compose.onNodeWithText("Start").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { original.sent.count { it.optString("method") == "create" } == 1 } }
        compose.runOnIdle { model.connected = false }
        compose.onNodeWithText("Clear launch review").assertIsNotEnabled()
        val reconnected = compose.runOnIdle {
            val request = original.sent.single { it.getString("method") == "create" }
            val launchId = request.getJSONArray("args").getJSONObject(0).getString("launchId")
            assertEquals(launchId, model.launchReview)
            model.leaveForeground()
            val restored = CompanionModel(compose.activity.application)
            val restoredWire = attachSocket(restored)
            assertEquals(launchId, restored.launchReview)
            restored.startLaunch(obj("provider" to "terminal", "hostId" to "desk"))
            assertTrue(restoredWire.sent.isEmpty())
            attachSocket(model)
        }
        compose.onNodeWithText("Start").assertIsNotEnabled()
        compose.onNodeWithText("Clear launch review").performScrollTo().assertIsEnabled()
        assertTrue(reconnected.sent.none { it.optString("method") == "create" })
        capture("launch-review-required")
        compose.onNodeWithText("Clear launch review").performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { model.launchReview == null } }
        assertTrue(reconnected.sent.none { it.optString("method") == "create" })
        compose.onNodeWithText("Start").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { reconnected.sent.count { it.optString("method") == "create" } == 1 } }
        compose.runOnIdle { reconnected.reply(model, "create", obj("name" to "hq-fixture")) }
        compose.waitUntil(5000) { compose.runOnIdle { model.launchReview == null } }
    }

    @Test fun changingLaunchHostClearsPresetDirectoryAndPermissions() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("settings" to obj(
                "hosts" to JSONArray(listOf(obj("id" to "build", "name" to "Build host"), obj("id" to "qa", "name" to "QA host"))),
                "roe" to obj("hostDefaults" to obj("qa" to "provider-default")),
                "presets" to JSONArray().put(obj("id" to "build-only", "name" to "Build preset", "provider" to "codex",
                    "hostId" to "build", "cwd" to "/build/project", "roeProfile" to "full", "requiresTerminal" to true))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("New session")
        tap("Build preset")
        compose.onNodeWithText("/build/project").performScrollTo().assertIsDisplayed()
        tap("QA host")
        tap("Start")
        val inReview = hasAnyAncestor(isDialog())
        compose.onNode(inReview and hasText("QA host (qa) · codex · Terminal", substring = true)).assertExists()
        compose.onNode(inReview and hasText("Host home directory", substring = true)).assertExists()
        compose.onNode(inReview and hasText("Provider default permissions", substring = true)).assertExists()
        capture("launch-review-host-and-permissions", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { wire.sent.any { it.optString("method") == "create" } } }
        compose.runOnIdle {
            val launch = wire.sent.single { it.optString("method") == "create" }.getJSONArray("args").getJSONObject(0)
            assertEquals("qa", launch.getString("hostId"))
            assertEquals("codex", launch.getString("provider"))
            assertEquals("", launch.getString("cwd"))
            assertEquals("provider-default", launch.getString("roeProfile"))
            assertTrue(launch.isNull("presetId"))
        }
    }

    @Test fun customPresetsCannotUseGatedOrStructuredChatUntilThePresetIsCleared() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray().put("chat:open"), "settings" to obj(
                "hosts" to JSONArray().put(obj("id" to "desk", "name" to "Desk")),
                "presets" to JSONArray().put(obj("id" to "custom", "name" to "Custom preset", "provider" to "codex",
                    "hostId" to "desk", "cwd" to "/preset/dir", "roeProfile" to "gated", "requiresTerminal" to true,
                    "gatedUnavailable" to true))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        tap("New session")
        tap("Custom preset")
        compose.onNodeWithText("Use chat").assertDoesNotExist()
        compose.onNodeWithText("Start").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("This provider or preset cannot enforce gated permissions in this mode.").assertExists()
        tap("Clear preset")
        tap("Use chat")
        val modelField = compose.onNodeWithText("Launch model (optional)").performScrollTo()
        modelField.performTextInput("bad model")
        compose.onNodeWithText("Start").performScrollTo().assertIsNotEnabled()
        modelField.performScrollTo().performTextReplacement("fixture-model")
        tap("Start")
        compose.onNode(hasAnyAncestor(isDialog()) and hasText("Model · fixture-model", substring = true)).assertExists()
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { wire.sent.any { it.optString("method") == "create" } } }
        compose.runOnIdle {
            val launch = wire.sent.single { it.optString("method") == "create" }.getJSONArray("args").getJSONObject(0)
            assertTrue(launch.isNull("presetId"))
            assertEquals("", launch.getString("cwd"))
            assertEquals("chat", launch.getString("transport"))
            assertEquals("gated", launch.getString("roeProfile"))
            assertEquals("fixture-model", launch.getString("model"))
        }
    }

    @Test fun resumeKeepsTheStructuredConversationOnItsOriginalHost() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray().put("chat:open"), "settings" to obj(
                "hosts" to JSONArray(listOf(obj("id" to "build", "name" to "Build host"), obj("id" to "qa", "name" to "QA host")))))
            model.inventory = obj("sessions" to JSONArray().put(obj("id" to "placeholder-id", "key" to "qa/chat:placeholder-id",
                "hostId" to "qa", "title" to "Reviewed conversation", "provider" to "codex", "transport" to "chat",
                "providerSessionId" to "original-conversation", "canResume" to true, "roeProfile" to "provider-default")))
            attachSocket(model)
        }
        compose.onNodeWithText("Resume").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.waitUntil(5000) { compose.runOnIdle { wire.sent.any { it.optString("method") == "create" } } }
        compose.runOnIdle {
            val launch = wire.sent.single { it.optString("method") == "create" }.getJSONArray("args").getJSONObject(0)
            assertEquals("qa", launch.getString("hostId"))
            assertEquals("original-conversation", launch.getString("conversationId"))
            assertEquals("chat", launch.getString("transport"))
            assertEquals("provider-default", launch.getString("roeProfile"))
        }
    }

    @Test fun chatQuestionRequiresConfirmationAndPreservesRequestIdentity() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("key" to "desk/tmux:chat", "transport" to "chat", "chatSessionId" to "chat")
            model.handle = "chat-handle"
            model.control = true
            val question = obj("id" to "tests", "question" to "Which tests?", "multiple" to true,
                "options" to JSONArray(listOf("Unit", "Device")))
            model.requests = listOf(obj("type" to "question.requested", "state" to "pending",
                "requestId" to "review-2", "turnId" to "turn", "itemId" to "item",
                "data" to obj("questions" to JSONArray().put(question))))
            attachSocket(model)
        }
        compose.onNodeWithText("Which tests?").assertExists()
        val choices = compose.onAllNodes(isToggleable())
        choices[0].performScrollTo().performClick()
        choices[1].performScrollTo().performClick()
        choices[0].performScrollTo().performClick()
        compose.onNodeWithText("Written response").performScrollTo().performTextInput("  Emulator  ")
        compose.onNodeWithText("Submit answers").performScrollTo().performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.getString("method") == "chat:submit" }) }
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val payload = wire.sent.single { it.getString("method") == "chat:submit" }
                .getJSONArray("args").getJSONObject(1).getJSONObject("payload")
            assertEquals("review-2", payload.getString("requestId"))
            assertEquals("turn", payload.getString("turnId"))
            assertEquals("item", payload.getString("itemId"))
            val answer = payload.getJSONArray("answers").getJSONObject(0)
            assertEquals("tests", answer.getString("questionId"))
            assertEquals(JSONArray(listOf("Device", "Emulator")).toString(), answer.getJSONArray("answers").toString())
        }
    }

    @Test fun pendingChatApprovalNeedsConfirmationAndRetainsTheReceipt() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.selected = obj("key" to "desk/tmux:chat", "transport" to "chat", "chatSessionId" to "chat")
            model.handle = "chat-handle"
            model.control = true
            model.requests = listOf(obj("type" to "approval.requested", "state" to "pending",
                "requestId" to "review-1", "data" to obj("action" to "Check", "detail" to "Run the tests")))
            attachSocket(model)
        }
        compose.onNodeWithText("deny").performScrollTo().performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.getString("method") == "chat:submit" }) }
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val submission = wire.sent.single { it.getString("method") == "chat:submit" }
                .getJSONArray("args").getJSONObject(1)
            val payload = submission.getJSONObject("payload")
            assertEquals("review-1", payload.getString("requestId"))
            assertEquals("deny", payload.getString("decision"))
            wire.reply(model, "chat:submit", obj("commandId" to submission.getString("commandId"),
                "sessionId" to "chat", "state" to "accepted"))
        }
        compose.onNodeWithText("deny").assertIsNotEnabled()
        compose.onNodeWithText("Check command receipt").performClick()
        compose.runOnIdle { assertEquals(1, wire.sent.count { it.getString("method") == "chat:receipt" }) }
    }

    private fun openComposerTerminal(model: CompanionModel, screen: String): TestSocket {
        val wire = compose.runOnIdle {
            model.paired = true
            attachSocket(model).also {
                model.open(obj("key" to "build/tmux:fixture", "id" to "fixture", "title" to "Build terminal",
                    "hostId" to "build", "hostName" to "Build", "terminalGeneration" to "a".repeat(64)))
                it.reply(model, "terminal:open", "build-handle")
                it.reply(model, "terminal:ready", obj("state" to obj("canControl" to false), "sequence" to 0, "text" to screen))
            }
        }
        compose.onNodeWithText("Take control").performClick()
        compose.runOnIdle { wire.reply(model, "terminal:take", obj("canControl" to true)) }
        return wire
    }

    @Test fun terminalSendWaitsForTheFirstWriteAndPreservesTheNextDraft() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "Fixture ready")
        val field = compose.onNode(hasSetTextAction())
        val send = compose.onNodeWithText("Send")
        field.performTextReplacement("first draft")
        send.performClick()
        send.assertIsNotEnabled()
        field.performTextReplacement("next draft")
        send.assertIsNotEnabled()
        capture("terminal-send-pending")
        compose.runOnIdle {
            val args = wire.sent.single { it.getString("method") == "terminal:write" }.getJSONArray("args")
            assertEquals("build-handle", args.getString(0))
            assertEquals("first draft\r", args.getString(1))
            wire.reply(model, "terminal:write", JSONObject.NULL)
            assertEquals("next draft", model.drafts[model.draftKey])
        }
        send.assertIsEnabled()
    }

    @Test fun multilineTerminalComposerFollowsTheSnapshotAndLivePasteMode() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = openComposerTerminal(model, "Fixture ready\u001b[?2004h")
        val field = compose.onNode(hasSetTextAction())
        val send = compose.onNodeWithText("Send")
        fun sendAndCheck(expected: String) {
            field.performTextReplacement("first line\nsecond line")
            send.performClick()
            compose.runOnIdle {
                val args = wire.sent.single { it.getString("method") == "terminal:write" }.getJSONArray("args")
                assertEquals("build-handle", args.getString(0))
                assertEquals(expected, args.getString(1))
                wire.reply(model, "terminal:write", JSONObject.NULL)
            }
        }
        sendAndCheck("\u001b[200~first line\rsecond line\u001b[201~\r")
        compose.runOnIdle {
            model.receive(obj("event" to "terminal:data", "value" to obj("id" to "build-handle", "sequence" to 1, "data" to "\u001b[?20")))
            model.receive(obj("event" to "terminal:data", "value" to obj("id" to "build-handle", "sequence" to 2, "data" to "04l")))
        }
        sendAndCheck("first line\rsecond line\r")
        field.performTextReplacement("preserved during refresh")
        compose.runOnIdle {
            model.receive(obj("event" to "terminal:data", "value" to obj("id" to "build-handle", "sequence" to 4, "data" to "gap")))
        }
        send.assertIsNotEnabled()
        compose.runOnIdle {
            wire.reply(model, "terminal:ready", obj("sequence" to 4, "text" to "Refreshed\u001b[?2004h",
                "state" to obj("canControl" to true)))
            assertEquals("preserved during refresh", model.drafts[model.draftKey])
        }
        sendAndCheck("\u001b[200~first line\rsecond line\u001b[201~\r")
    }

    @Test fun aLateStopReplyDoesNotDetachTheNextTerminal() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        fun row(host: String) = obj("id" to "fixture", "key" to "$host/tmux:fixture", "title" to "Build terminal",
            "hostId" to host, "hostName" to host, "canStop" to true, "transport" to "terminal",
            "terminalGeneration" to (if (host == "Build") "a" else "b").repeat(64))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray().put("terminal:stop"))
            attachSocket(model).also {
                model.selected = row("Build")
                model.handle = "reviewed-view"
                model.control = true
            }
        }
        compose.onNodeWithText("Tools").performClick()
        compose.onNodeWithText("Stop", substring = false).performScrollTo().assertIsDisplayed()
        capture("terminal-stop-controls")
        InstrumentationRegistry.getInstrumentation().setInTouchMode(false)
        compose.onNodeWithText("Stop", substring = false).performScrollTo().performSemanticsAction(SemanticsActions.OnClick)
        compose.onNodeWithText("Stop Build terminal on Build?", substring = true).assertIsDisplayed()
        compose.onNodeWithText("Cancel").assertIsFocused()
        capture("terminal-stop-review", requireNotNull(ShadowDialog.getLatestDialog().window))
        compose.onNodeWithText("Stop session", substring = false).performClick()
        compose.runOnIdle {
            val stop = wire.sent.single { it.getString("method") in listOf("stop", "terminal:stop") }
            assertEquals("terminal:stop", stop.getString("method"))
            assertEquals(JSONArray(listOf("reviewed-view")).toString(), stop.getJSONArray("args").toString())
            model.open(row("QA"))
            wire.reply(model, "terminal:open", "next-view")
            wire.reply(model, "terminal:ready", obj("sequence" to 1, "text" to "QA output"))
            model.receive(obj("id" to stop.getString("id"), "result" to obj("action" to "stop")))
            assertEquals("next-view", model.handle)
            assertEquals("QA/tmux:fixture", model.current)
            assertEquals("QA output", model.transcript)
        }
    }

    @Test fun stopReviewIsCancelledByControlLossAndAnUnconfirmedStopOnlyOffersRefresh() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray().put("terminal:stop"))
            attachSocket(model).also {
                model.selected = obj("id" to "fixture", "key" to "Build/tmux:fixture", "title" to "Managed build",
                    "hostId" to "Build", "hostName" to "Build", "canStop" to true, "transport" to "terminal")
                model.handle = "reviewed-view"
                model.control = true
            }
        }
        compose.onNodeWithText("Tools").performClick()
        val stop = compose.onNodeWithText("Stop", substring = false)
        val confirm = compose.onNodeWithText("Stop session", substring = false)
        stop.performScrollTo().performClick()
        compose.onNodeWithText("Cancel").performClick()
        confirm.assertDoesNotExist()

        stop.performClick()
        compose.runOnIdle {
            val obsolete = requireNotNull(model.stopReview)
            for (granted in listOf(false, true)) {
                model.receive(obj("event" to "terminal:state", "value" to obj("id" to "reviewed-view", "canControl" to granted)))
            }
            model.confirmStop(obsolete)
            assertTrue(wire.sent.isEmpty())
        }
        confirm.assertDoesNotExist()

        stop.performClick()
        compose.runOnIdle {
            val reviewed = requireNotNull(model.stopReview)
            model.confirmStop(reviewed)
            model.confirmStop(reviewed)
            val sent = wire.sent.single()
            assertEquals("terminal:stop", sent.getString("method"))
            model.receive(obj("id" to sent.getString("id"), "error" to "The stop outcome could not be confirmed"))
        }
        stop.assertDoesNotExist()
        compose.onNodeWithText("Refresh session state").performScrollTo().performClick()
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.getString("method") == "terminal:stop" })
            assertTrue(wire.sent.any { it.getString("method") == "inventory" })
        }
    }

    @Test fun unavailableChatReceiptCanBeClearedAfterReviewWithoutResendingTheDraft() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val draft = "Preserve this draft"
        val wire = compose.runOnIdle {
            model.paired = true
            val socket = attachSocket(model)
            model.selected = obj("key" to "desk/tmux:chat", "transport" to "chat", "chatSessionId" to "chat")
            model.handle = "chat-handle"
            model.control = true
            model.drafts[model.draftKey] = draft
            socket
        }
        fun fail(method: String, error: String) = compose.runOnIdle {
            val request = wire.sent.removeAt(wire.sent.indexOfFirst { it.getString("method") == method })
            model.receive(obj("id" to request.getString("id"), "error" to error))
        }
        compose.onNodeWithText("Send").performClick()
        fail("chat:submit", "The connection dropped")
        compose.onNodeWithText(draft).assertExists()
        compose.onNodeWithText("Send").assertIsNotEnabled()

        val check = compose.onNodeWithText("Check command receipt")
        compose.runOnIdle { model.connected = false }
        check.assertIsNotEnabled()
        compose.runOnIdle { model.connected = true }
        val clear = compose.onNodeWithText("Clear uncertain receipt")
        check.performClick()
        fail("chat:receipt", "Chat host is unavailable")
        clear.assertDoesNotExist()

        check.performClick()
        fail("chat:receipt", "Command receipt is unavailable; do not automatically resubmit")
        capture("uncertain-chat-receipt")
        clear.performClick()
        compose.onNodeWithText("Cancel").performClick()
        compose.onNodeWithText("Send").assertIsNotEnabled()
        clear.performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.onNodeWithText("Send").assertIsEnabled()
        compose.onNodeWithText(draft).assertExists()
        compose.runOnIdle { assertTrue(wire.sent.isEmpty()) }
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

    @Test fun sitrepRequiresACompleteReviewAndLaunchesOnlyTheConfirmedRecipient() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val operation = "1".repeat(32)
        val wire = compose.runOnIdle {
            model.paired = true
            model.handle = "observer"
            model.selected = obj("id" to "alpha", "key" to "build/tmux:alpha", "hostId" to "build",
                "hostName" to "Build", "title" to "Alpha review", "worktreeOperation" to operation)
            model.bootstrap = obj("capabilities" to JSONArray(listOf("sitrep:preview", "sitrep:launch", "sitrep:cancel", "sitrep:local")),
                "settings" to obj("hosts" to JSONArray(listOf(
                    obj("id" to "build", "name" to "Build machine", "kind" to "local"),
                    obj("id" to "qa", "name" to "QA machine", "kind" to "ssh")
                ))))
            attachSocket(model)
        }
        fun tap(label: String) = compose.onNodeWithText(label).performScrollTo().performClick()
        fun enter(label: String, text: String) = compose.onNodeWithText(label).performScrollTo().performTextInput(text)
        compose.onNodeWithText("Tools").performClick()
        tap("Send SitRep")
        tap("QA machine")
        enter("Summary", "Review the isolated changes")
        compose.onNodeWithText("Review handoff").performScrollTo().assertIsNotEnabled()
        enter("Recipient checkout", "/work/review")
        enter("Next steps", "Run the fixture tests")
        tap("Review handoff")
        compose.runOnIdle {
            val request = wire.sent.single { it.optString("method") == "sitrep:preview" }.getJSONArray("args").getJSONObject(0)
            assertEquals("build", request.getString("sourceHostId"))
            assertEquals("qa", request.getString("targetHostId"))
            assertEquals("alpha", request.getString("name"))
            assertEquals(operation, request.getString("operationId"))
            assertEquals("/work/review", request.getString("repository"))
            wire.reply(model, "sitrep:preview", obj("id" to "limited-review", "ready" to true, "patchPreviewTruncated" to true))
        }
        compose.onNodeWithText("Launch recipient").assertDoesNotExist()
        compose.onNodeWithText("Review the warnings or a truncated patch on the desktop.").performScrollTo().assertIsDisplayed()
        tap("Review handoff")
        compose.runOnIdle { wire.reply(model, "sitrep:preview", obj("id" to "complete-review", "ready" to true, "patchPreviewTruncated" to false)) }
        tap("Launch recipient")
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "sitrep:launch" }) }
        tap("Launch recipient")
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val launched = wire.sent.single { it.optString("method") == "sitrep:launch" }.getJSONArray("args").getJSONObject(0)
            assertEquals("complete-review", launched.getString("id"))
            assertEquals("Alpha review", launched.getString("objective"))
            assertEquals("Review the isolated changes", launched.getString("summary"))
            assertEquals("Run the fixture tests", launched.getString("nextSteps"))
            assertEquals("gated", launched.getString("roeProfile"))
            assertTrue(wire.sent.none { it.optString("method") == "terminal:take" })
            wire.reply(model, "sitrep:launch", obj("name" to "recipient"))
            assertEquals("Handoff launched on qa.", model.status)
        }
        compose.onNodeWithText("Send SitRep").assertExists()
        tap("Send SitRep")
        tap("Cancel handoff")
        compose.runOnIdle {
            assertEquals(1, wire.sent.count { it.optString("method") == "sitrep:cancel" })
            assertTrue(wire.sent.none { it.optString("method") == "sitrep:launch" })
        }
    }

    @Test fun exercisesUseTheAdvertisedMethodAndReadOnlyHostSelection() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("settings" to obj("hosts" to JSONArray(listOf(
                obj("id" to "local", "name" to "Desktop", "kind" to "local"),
                obj("id" to "build", "name" to "Build host", "kind" to "ssh"),
                obj("id" to "qa", "name" to "QA host", "kind" to "ssh"),
                obj("id" to "disabled", "name" to "Disabled host", "kind" to "ssh", "enabled" to false),
            ))), "capabilities" to JSONArray(listOf("exercise:tool", "exercise:ssh")))
            attachSocket(model)
        }
        compose.onNodeWithText("SPECOPS · available on desktop").assertExists()
        compose.onNode(hasText("Exercises") and hasClickAction()).performScrollTo().performClick()
        compose.onNode(hasText("Desktop") and hasClickAction()).assertDoesNotExist()
        compose.onNodeWithText("Disabled host").assertDoesNotExist()
        compose.onNodeWithText("QA host").performScrollTo().performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.getString("method") == "exercise:tool" }.getJSONArray("args")
            assertEquals("qa", args.getString(0))
            assertEquals("list", args.getString(1))
            assertEquals(0, args.getJSONObject(2).length())
            wire.reply(model, "exercise:tool", obj("records" to JSONArray().put(
                obj("title" to "Smoke exercise", "state" to "running")
            ), "editable" to true))
        }
        compose.onNodeWithText("Smoke exercise").performScrollTo().assertIsDisplayed()
        capture("exercise-host-review")
        compose.onNodeWithText("Build host").performScrollTo().performClick()
        compose.runOnIdle { wire.reply(model, "exercise:tool", obj("records" to JSONArray())) }
        compose.onNodeWithText("No exercises on this host.").assertExists()
        compose.onNodeWithText("Smoke exercise").assertDoesNotExist()
    }

    @Test fun overwatchShowsHostScopedSnapshotsAndOnlyAttachesOnExplicitSelection() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val build = "build/tmux:api"
        val qa = "qa/tmux:api"
        val qaGeneration = "a".repeat(64)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("terminal:previews"))
            model.inventory = obj("sessions" to JSONArray(listOf(
                obj("key" to build, "id" to "api", "title" to "API", "hostId" to "build", "hostName" to "Build", "state" to "live", "transport" to "terminal"),
                obj("key" to qa, "id" to "api", "title" to "API", "hostId" to "qa", "hostName" to "QA", "state" to "live", "transport" to "terminal", "terminalGeneration" to qaGeneration),
                obj("key" to "qa/chat:older", "title" to "Old chat", "state" to "live", "transport" to "chat")
            )))
            attachSocket(model)
        }
        compose.onNodeWithText("Overwatch").performScrollTo().performClick()
        compose.runOnIdle {
            val request = wire.sent.single { it.optString("method") == "terminal:previews" }
            assertEquals(JSONArray(listOf(build, qa)).toString(), request.getJSONArray("args").getJSONArray(0).toString())
            assertTrue(wire.sent.none { it.optString("method") == "terminal:open" })
            wire.reply(model, "terminal:previews", JSONArray(listOf(
                obj("key" to qa, "text" to "Old QA log", "sampledAt" to 1200, "error" to false, "terminalGeneration" to "b".repeat(64)),
                obj("key" to "wrong/tmux:api", "text" to "Wrong host log", "sampledAt" to 1200, "error" to false),
                obj("key" to build, "text" to "Build log", "sampledAt" to 1100, "error" to false)
            )))
        }
        compose.onNodeWithText("Build log").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("Old QA log").assertDoesNotExist()
        compose.onNodeWithText("Snapshot unavailable").assertExists()
        compose.onNodeWithText("Wrong host log").assertDoesNotExist()
        compose.onNodeWithText("Refresh snapshots").performScrollTo().performClick()
        compose.runOnIdle {
            wire.reply(model, "terminal:previews", JSONArray(listOf(
                obj("key" to qa, "text" to "QA current output", "sampledAt" to 1210, "error" to false, "terminalGeneration" to qaGeneration),
                obj("key" to build, "text" to "Build log", "sampledAt" to 1210, "error" to false)
            )))
        }
        compose.onNodeWithText("QA current output").performScrollTo().assertIsDisplayed()
        capture("overwatch-readonly-snapshots")
        compose.onNodeWithContentDescription("Observe API on QA").performScrollTo().performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
            assertEquals("api", args.getString(0))
            assertEquals("qa", args.getString(3))
            assertEquals(qaGeneration, args.getString(4))
            assertTrue(wire.sent.none { it.optString("method") == "terminal:take" })
        }
    }

    @Test fun historySearchShowsOnlyMatchesFromRequestedTerminals() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val qa = "qa/tmux:api"
        val qaGeneration = "a".repeat(64)
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "Tools"
            model.bootstrap = obj("capabilities" to JSONArray().put("terminal:search"))
            model.inventory = obj("sessions" to JSONArray(listOf(
                obj("key" to "build/tmux:api", "state" to "live", "transport" to "terminal", "canAttach" to false),
                obj("key" to qa, "id" to "api", "title" to "API", "hostId" to "qa", "hostName" to "QA", "state" to "live", "transport" to "terminal", "canAttach" to true, "terminalGeneration" to qaGeneration),
                obj("key" to "qa/chat:older", "state" to "live", "transport" to "chat", "canAttach" to true)
            )))
            attachSocket(model)
        }
        compose.onNodeWithText("Search").performScrollTo().assertIsNotEnabled()
        compose.onNodeWithText("Search retained history").performScrollTo().performTextInput("timeout")
        compose.onNodeWithText("Search").performScrollTo().performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:search" }.getJSONArray("args")
            assertEquals("timeout", args.getString(0))
            assertEquals(JSONArray().put(qa).toString(), args.getJSONArray(1).toString())
            wire.reply(model, "terminal:search", obj("searched" to 1, "truncated" to true, "matches" to JSONArray(listOf(
                obj("key" to qa, "line" to 15, "excerpt" to "request timeout", "terminalGeneration" to qaGeneration),
                obj("key" to "wrong/tmux:api", "line" to 16, "excerpt" to "wrong host"),
                obj("key" to qa, "line" to 17, "excerpt" to "wrong generation", "terminalGeneration" to "b".repeat(64))
            ))))
            assertTrue(wire.sent.none { it.optString("method") == "terminal:open" })
        }
        compose.onNodeWithText("request timeout").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("wrong host").assertDoesNotExist()
        compose.onNodeWithText("wrong generation").assertDoesNotExist()
        compose.onNodeWithText("1 match · 1 terminal searched").assertExists()
        capture("history-search-host-scoped")
        compose.onNodeWithContentDescription("Observe API on QA").performScrollTo().performClick()
        compose.runOnIdle {
            val args = wire.sent.single { it.optString("method") == "terminal:open" }.getJSONArray("args")
            assertEquals("qa", args.getString(3))
            assertTrue(wire.sent.none { it.optString("method") == "terminal:take" })
        }
    }

    @Test fun monitoringStatusTapKeepsTheCurrentObserverOpen() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        compose.runOnIdle {
            val origin = "https://desk.tail.ts.net:443"
            model.address = origin
            model.keys.prefs.edit().putStringSet("origins", setOf(origin)).apply()
            model.paired = true
            model.tab = "Sessions"
            model.selected = obj("key" to "desk/tmux:alpha", "title" to "Alpha")
            model.handle = "observer"
            val wire = attachSocket(model)
            model.route(android.content.Intent().putExtra("origin", origin).putExtra("alert", ""))
            assertEquals("desk/tmux:alpha", model.current)
            assertEquals("observer", model.handle)
            assertEquals("Sessions", model.tab)
            assertTrue(wire.sent.none { it.optString("method") == "terminal:close" })
        }
    }

    @Test fun attentionTapRejectsSameNamedReplacementsAndOpensOnlyTheVerifiedSession() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val session = "hq-123456789abc"
        val original = "a".repeat(64)
        val replacement = "b".repeat(64)
        val oldChat = "chat-a"
        val caps = obj("capabilities" to JSONArray().put("alerts:stream"))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = caps
            attachSocket(model).also {
                model.keys.prefs.edit().putStringSet("origins", setOf(model.address)).apply()
            }
        }
        fun terminal(host: String, generation: String) = obj("id" to session, "key" to "$host/tmux:$session",
            "hostId" to host, "hostName" to host, "transport" to "terminal", "terminalGeneration" to generation, "canAttach" to true)
        fun tap(rows: List<org.json.JSONObject>, identity: org.json.JSONObject?) = compose.runOnIdle {
            model.route(android.content.Intent().putExtra("origin", model.address)
                .putExtra("alert", "request:event-generation").putExtra("kind", "input"))
            wire.reply(model, "state", caps)
            wire.reply(model, "inventory", obj("sessions" to JSONArray(rows), "attention" to JSONArray().put(
                obj("id" to "request", "generation" to "event-generation", "kind" to "input", "confidence" to "confirmed",
                    "createdAt" to "2026-06-01T14:30:00Z", "sessionKey" to "build/tmux:$session", "sessionIdentity" to identity)
            )))
        }
        val terminalIdentity = obj("transport" to "terminal", "terminalGeneration" to original)
        val waiting = listOf(terminal("qa", original), terminal("build", replacement))
        tap(waiting, terminalIdentity)
        compose.onNodeWithText("The session for this alert needs a fresh review. Check the current inbox.").assertIsDisplayed()
        compose.onNodeWithText("Open", substring = false).assertIsNotEnabled()
        capture("attention-session-changed")
        compose.runOnIdle { assertTrue(wire.sent.isEmpty()) }

        tap(waiting, null)
        compose.onNodeWithText("The session for this alert needs a fresh review. Check the current inbox.").assertIsDisplayed()
        compose.runOnIdle { assertTrue(wire.sent.isEmpty()) }

        val newChat = obj("id" to session, "key" to "build/tmux:$session", "hostId" to "build", "transport" to "chat",
            "chatSessionId" to "chat-b", "canAttach" to true)
        tap(listOf(newChat), obj("transport" to "chat", "chatSessionId" to oldChat))
        compose.onNodeWithText("Open", substring = false).assertIsNotEnabled()
        compose.runOnIdle { assertTrue(wire.sent.isEmpty()) }

        tap(listOf(terminal("qa", original), terminal("build", original)), terminalIdentity)
        compose.runOnIdle {
            val open = wire.sent.single()
            assertEquals("terminal:open", open.getString("method"))
            val args = open.getJSONArray("args")
            assertEquals(session, args.getString(0))
            assertEquals("build", args.getString(3))
            assertEquals(original, args.getString(4))
        }
    }

    @Test fun commanderConfigurationKeepsTheDraftWhenDesktopChangesCloseItsReview() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        fun configuration(objective: String) = obj("authority" to "gated", "objective" to objective)
        fun state(config: org.json.JSONObject, revision: String? = null) =
            obj("status" to "idle", "config" to config, "configRevision" to revision)
        fun publish(config: org.json.JSONObject) = model.receive(obj("event" to "centcom:updated", "value" to state(config)))
        val original = configuration("Original desktop objective")
        val newer = configuration("Revised desktop objective")
        val freshest = configuration("Another desktop edit")
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("centcom:state", "centcom:configure")))
            model.tab = "CENTCOM"
            publish(original)
            attachSocket(model)
        }
        compose.onNodeWithText("Configuration & ROE").performClick()
        val editor = compose.onNode(hasSetTextAction())
        editor.performScrollTo().performTextReplacement(configuration("Unsaved phone objective").toString())
        compose.onNodeWithText("Save configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").assertIsDisplayed()
        compose.runOnIdle { publish(newer) }
        compose.onNodeWithText("Confirm").assertDoesNotExist()
        editor.assertTextContains("Unsaved phone objective", substring = true)
        compose.onNodeWithText("Commander configuration changed on the desktop.", substring = true).assertExists()
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
        compose.runOnIdle { assertTrue(wire.sent.none { it.optString("method") == "centcom:configure" }) }
        capture("centcom-configuration-conflict")

        compose.onNodeWithText("Use desktop configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        editor.assertTextContains("Revised desktop objective", substring = true)
        val intended = configuration("Reviewed phone objective")
        editor.performScrollTo().performTextReplacement(intended.toString())
        compose.onNodeWithText("Save configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            assertTrue(wire.sent.none { it.optString("method") == "centcom:configure" })
            wire.reply(model, "centcom:state", state(freshest))
            assertTrue(wire.sent.none { it.optString("method") == "centcom:configure" })
        }
        editor.assertTextContains("Reviewed phone objective", substring = true)
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
        compose.onNodeWithText("Use desktop configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        editor.assertTextContains("Another desktop edit", substring = true)
        editor.performScrollTo().performTextReplacement(intended.toString())
        compose.onNodeWithText("Save configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        val conflict = configuration("Edit after state readback")
        compose.runOnIdle {
            wire.reply(model, "centcom:state", state(freshest, "a".repeat(64)))
            val save = wire.sent.single { it.getString("method") == "centcom:configure" }
            assertEquals(intended.toString(), save.getJSONArray("args").getJSONObject(0).toString())
            assertEquals("a".repeat(64), save.getJSONArray("args").getString(1))
            wire.sent.remove(save)
            model.receive(obj("id" to save.getString("id"), "error" to "Commander configuration changed; reload before saving."))
            wire.reply(model, "centcom:state", state(conflict, "b".repeat(64)))
            assertTrue(wire.sent.none { it.optString("method") == "centcom:configure" })
        }
        editor.assertTextContains("Reviewed phone objective", substring = true)
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
        compose.onNodeWithText("Use desktop configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        editor.assertTextContains("Edit after state readback", substring = true)
        editor.performScrollTo().performTextReplacement(intended.toString())
        compose.onNodeWithText("Save configuration").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            wire.reply(model, "centcom:state", state(conflict, "b".repeat(64)))
            val save = wire.sent.single { it.getString("method") == "centcom:configure" }
            assertEquals("b".repeat(64), save.getJSONArray("args").getString(1))
            wire.reply(model, "centcom:configure", state(intended))
        }
        editor.assertTextContains("Reviewed phone objective", substring = true)
        compose.onNodeWithText("Save configuration").assertIsNotEnabled()
    }

    @Test fun commandDeckShowsOutcomeStatusWithoutRenderingNullOrProtocolFields() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val idle = obj("status" to "idle", "config" to obj("authority" to "gated"), "costKnown" to true,
            "costUsd" to 0.0, "error" to org.json.JSONObject.NULL, "lastMessage" to org.json.JSONObject.NULL,
            "outcomes" to obj("entries" to JSONArray(), "cursor" to 0, "hasMore" to false))
        compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("centcom:state")))
            model.tab = "CENTCOM"
            model.receive(obj("event" to "centcom:updated", "value" to idle))
        }
        compose.onNodeWithText("null").assertDoesNotExist()
        compose.onNodeWithText("No recorded outcomes.").performScrollTo().assertIsDisplayed()
        compose.runOnIdle {
            model.receive(obj("event" to "centcom:updated", "value" to obj("status" to "idle",
                "config" to obj("authority" to "gated"), "lastMessage" to "Fleet review complete.",
                "outcomes" to obj("entries" to JSONArray().put(obj("collection" to "diagnostic", "kind" to "agentc2.action",
                    "status" to "uncertain", "recordedAt" to "2026-06-01T12:00:00Z", "serverId" to "fixture-review",
                    "message" to "Check the live terminal before taking further action.")), "cursor" to 8,
                    "hasMore" to true))))
        }
        compose.onNodeWithText("No recorded outcomes.").assertDoesNotExist()
        compose.onNodeWithText("Fleet review complete.", substring = true).assertExists()
        compose.onNodeWithText("Uncertain · diagnostic").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("Check the live terminal before taking further action.").performScrollTo().assertIsDisplayed()
        compose.onNodeWithText("fixture-review", substring = true).assertExists()
        compose.onNodeWithText("cursor", substring = true).assertDoesNotExist()
        compose.onNodeWithText("More outcomes are available on the desktop.").performScrollTo().assertIsDisplayed()
        capture("centcom-outcomes")
        compose.runOnIdle {
            model.commander = obj("outcomes" to obj("truncated" to true, "entries" to JSONArray().put(obj("serverId" to " "))))
        }
        compose.onNodeWithText("Earlier outcomes are no longer retained.").assertExists()
    }

    @Test fun rejectedBulkDecisionReadsBackTheCurrentSetWithoutReplayingTheDecision() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        fun directive(id: String, stage: String) = obj("id" to id, "state" to stage, "summary" to "$id review")
        fun state(revision: String, first: String) = obj("revision" to revision,
            "config" to obj("authority" to "gated"), "directives" to JSONArray(listOf(
                directive("first", first), directive("second", "pending"))))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
            model.tab = "CENTCOM"
            model.commander = state("reviewed", "pending")
            attachSocket(model)
        }
        compose.onNodeWithText("Directives").performClick()
        compose.onNodeWithText("approve reviewed set").performScrollTo().performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val request = wire.sent.single()
            assertEquals("centcom:decide-all-directives", request.getString("method"))
            assertEquals(JSONArray(listOf("approve", JSONArray(listOf("first", "second")), "reviewed")).toString(),
                request.getJSONArray("args").toString())
            wire.sent.clear()
            model.receive(obj("id" to request.getString("id"), "error" to "Approval evidence changed"))
            assertEquals(listOf("state", "inventory", "centcom:state"), wire.sent.map { it.getString("method") })
            wire.reply(model, "centcom:state", state("after-first-decision", "uncertain"))
        }
        compose.onNodeWithText("Approval evidence changed").assertExists()
        compose.onNodeWithText("uncertain").assertExists()
        compose.onNodeWithText("approve reviewed set").assertDoesNotExist()
        capture("centcom-bulk-outcome")
        compose.runOnIdle { assertTrue(wire.sent.all { it.getString("method") in listOf("state", "inventory") }) }
    }

    @Test fun notificationChoosesThePendingAutomationAndRejectsChangedGenerations() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val state = obj("revision" to "revision-a", "config" to obj("authority" to "gated"),
            "status" to "idle", "automations" to JSONArray().put(
            obj("id" to "event-1", "generation" to "a", "state" to "proposed", "title" to "Schedule daily report",
                "rationale" to "Send the build status to the morning shift.")))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = obj("capabilities" to JSONArray(listOf("centcom:state")))
            model.tab = "CENTCOM"
            model.alert = "event-1:a"
            attachSocket(model).also { socket ->
                model.refresh()
                socket.reply(model, "centcom:state", state)
            }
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
            model.refresh()
            wire.reply(model, "centcom:state", obj("revision" to "revision-b",
                "automations" to state.getJSONArray("automations")))
        }
        compose.onNodeWithText("Confirm").assertDoesNotExist()
        compose.onNodeWithText("Review changed or resolved. Check the current list.").assertExists()
    }

    @Test fun reviewNotificationWaitsForReadbackAndBindsTheDecisionToTheExactHost() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val name = "hq-123456789abc"
        fun directive(id: String, host: String, generation: String) = obj("id" to id, "state" to "pending",
            "generation" to generation, "summary" to "Check the $host build",
            "params" to obj("input" to obj("key" to "$host/tmux:$name", "text" to "npm test")))
        val other = directive("one", "build", "build-generation")
        val before = obj("revision" to "old-revision", "config" to obj("authority" to "gated"),
            "directives" to JSONArray(listOf(other, directive("two", "qa", "qa-old"))))
        val fresh = obj("revision" to "verified-revision", "config" to obj("authority" to "gated"),
            "directives" to JSONArray(listOf(other, directive("two", "qa", "qa-current"))))
        val wire = compose.runOnIdle {
            model.paired = true
            model.tab = "CENTCOM"
            model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
            model.commander = before
            attachSocket(model).also {
                model.keys.prefs.edit().putStringSet("origins", setOf(model.address)).apply()
            }
        }
        fun tapNotification(generation: String) = compose.runOnIdle {
            model.route(android.content.Intent().putExtra("origin", model.address)
                .putExtra("alert", "two:$generation").putExtra("kind", "review"))
            model.receive(obj("event" to "centcom:updated", "value" to before))
        }

        compose.onNodeWithText("Directives").performClick()
        compose.onAllNodesWithText("approve").assertCountEquals(2)
        tapNotification("qa-old")
        compose.onNodeWithText("Checking the current CENTCOM review…").assertIsDisplayed()
        compose.onAllNodesWithText("approve").assertCountEquals(0)
        compose.runOnIdle { wire.reply(model, "centcom:state", fresh) }
        compose.onNodeWithText("Review changed or resolved. Check the current list.").assertExists()
        compose.onNodeWithText("Opened from notification").assertDoesNotExist()

        tapNotification("qa-current")
        compose.onNodeWithText("Checking the current CENTCOM review…").assertIsDisplayed()
        compose.runOnIdle { wire.reply(model, "centcom:state", fresh) }
        compose.onNodeWithText("Opened from notification").assertIsDisplayed()
        compose.onNodeWithText("Check the qa build").assertIsDisplayed()
        capture("centcom-notification-review")
        val approve = compose.onAllNodesWithText("approve").onFirst()
        approve.performScrollTo().performClick()
        val dialog = compose.onNode(isDialog())
        dialog.assertExists()
        compose.onNode(hasAnyAncestor(isDialog()) and hasText("qa/tmux:$name", substring = true)).assertExists()
        compose.onNode(hasAnyAncestor(isDialog()) and hasText("build/tmux:$name", substring = true)).assertDoesNotExist()
        compose.onNodeWithText("Cancel").performClick()
        compose.runOnIdle { assertTrue(wire.sent.all { it.getString("method") in listOf("state", "inventory") }) }
        approve.performClick()
        compose.onNodeWithText("Confirm").performClick()
        compose.runOnIdle {
            val writes = wire.sent.filter { it.getString("method") == "centcom:decide-directive" }
            assertEquals(1, writes.size)
            assertEquals(JSONArray(listOf("two", "approve", "verified-revision")).toString(), writes.single().getJSONArray("args").toString())
            assertTrue(wire.sent.all { it.getString("method") in listOf("state", "inventory", "centcom:decide-directive") })
        }
    }

    @Test fun reviewSummariesRefreshTheQueueAndMixedSummariesKeepBothDestinationsReachable() {
        val model = ViewModelProvider(compose.activity)[CompanionModel::class.java]
        val capabilities = obj("capabilities" to JSONArray(listOf("alerts:stream", "centcom:state")))
        val sessionKey = "build/tmux:alpha"
        val inventory = obj("sessions" to JSONArray().put(obj("id" to "alpha", "key" to sessionKey,
            "hostId" to "build", "transport" to "terminal", "canAttach" to true)),
            "attention" to JSONArray().put(obj("id" to "one", "generation" to "one-gen", "kind" to "completion",
                "confidence" to "confirmed", "sessionKey" to sessionKey, "createdAt" to "2026-06-01T14:30:00Z")))
        val proposals = obj("revision" to "current", "config" to obj("authority" to "gated"),
            "automations" to JSONArray(listOf(
                obj("id" to "two", "generation" to "two-gen", "state" to "proposed", "title" to "Review the build schedule"),
                obj("id" to "three", "generation" to "three-gen", "state" to "proposed", "title" to "Review the QA schedule")
            )))
        val wire = compose.runOnIdle {
            model.paired = true
            model.bootstrap = capabilities
            attachSocket(model).also {
                model.keys.prefs.edit().putStringSet("origins", setOf(model.address))
                    .putString("monitor", model.address).putString("sync.${model.address}", "14:30").apply()
                model.refreshMonitoring()
            }
        }
        fun tapSummary(kind: String) = compose.runOnIdle {
            model.route(android.content.Intent().putExtra("origin", model.address)
                .putExtra("alert", "summary").putExtra("kind", kind))
        }
        fun finishRead(state: org.json.JSONObject) = compose.runOnIdle {
            assertTrue(wire.sent.all { it.getString("method") in listOf("state", "inventory", "centcom:state") })
            wire.reply(model, "state", capabilities)
            wire.reply(model, "inventory", inventory)
            wire.reply(model, "centcom:state", state)
        }

        tapSummary("inbox")
        finishRead(proposals)
        compose.onNodeWithText("completion · confirmed").assertIsDisplayed()
        compose.onNodeWithText("Open", substring = false).assertIsEnabled()
        compose.onNodeWithText("Open CENTCOM reviews · 2").assertIsDisplayed()
        capture("mixed-alert-summary")
        compose.onNodeWithText("Open CENTCOM reviews · 2").performClick()
        compose.onNodeWithText("Checking current CENTCOM reviews…").assertIsDisplayed()
        finishRead(proposals)
        compose.onNodeWithText("Review the build schedule").assertIsDisplayed()
        compose.onNodeWithText("Review the QA schedule").assertExists()
        compose.onNodeWithText("Confirm").assertDoesNotExist()

        tapSummary("review-summary")
        compose.onNodeWithText("Checking current CENTCOM reviews…").assertIsDisplayed()
        compose.onNodeWithText("Review the build schedule").assertDoesNotExist()
        finishRead(obj("revision" to "no-pending", "config" to obj("authority" to "gated")))
        compose.onNodeWithText("No pending CENTCOM reviews.").assertIsDisplayed()
        compose.onNodeWithText("No Directives").assertIsDisplayed()
        compose.runOnIdle { assertTrue(wire.sent.isEmpty()) }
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
            attachSocket(model)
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
