package com.agentc2.companion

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
