package com.agentc2.companion

import android.content.Intent
import android.os.Looper
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class CompanionModelTest {
    private val app = RuntimeEnvironment.getApplication()
    private val model = CompanionModel(app)
    private val wire = attachSocket(model)
    private val main = shadowOf(Looper.getMainLooper())
    private val terminal = obj("id" to "build", "hostId" to "desk", "key" to "desk/tmux:build",
        "terminalGeneration" to "v1", "canStop" to true, "transport" to "terminal")
    private val chat = obj("id" to "run", "hostId" to "desk", "key" to "desk/tmux:run",
        "chatSessionId" to "c1", "canStop" to true, "transport" to "chat")

    private fun event(name: String, id: String) {
        model.receive(obj("event" to name, "value" to obj("id" to id, "canControl" to true)))
    }

    private fun open(row: JSONObject) {
        val type = row.getString("transport")
        model.open(row)
        wire.reply(model, "$type:open", "h")
        wire.reply(model, "$type:ready", obj("state" to obj("canControl" to true)))
    }

    class ControlledStorage : android.app.Application() {
        @Volatile var failWrites = true
        @Volatile var resumeWrite = java.util.concurrent.CountDownLatch(0)
        override fun getSharedPreferences(name: String?, mode: Int): android.content.SharedPreferences {
            val preferences = super.getSharedPreferences(name, mode)
            if (name != "unresolved-launch" && name != "unresolved-chat") return preferences
            return object : android.content.SharedPreferences by preferences {
                override fun edit(): android.content.SharedPreferences.Editor {
                    val editor = preferences.edit()
                    return object : android.content.SharedPreferences.Editor by editor {
                        override fun putString(key: String?, value: String?) = this.also { editor.putString(key, value) }
                        override fun remove(key: String?) = this.also { editor.remove(key) }
                        override fun commit(): Boolean {
                            check(resumeWrite.await(5, TimeUnit.SECONDS))
                            return !failWrites && editor.commit()
                        }
                    }
                }
            }
        }
    }

    @Test @Config(application = ControlledStorage::class)
    fun failedDurableWritesBlockDispatchAndKeepUncertainCommandsRecoverable() {
        val storage = app as ControlledStorage
        model.startLaunch(obj("hostId" to "desk"))
        awaitMain { !model.launchBusy }
        assertTrue(model.status.contains("Could not save the launch"))
        assertNull(model.launchReview)
        open(chat)
        model.submit("send", obj("text" to "unsaved"))
        assertTrue(model.status.contains("Nothing was sent"))
        assertFalse(model.unresolved)
        assertFalse(model.busy)
        assertTrue(wire.sent.isEmpty())

        storage.failWrites = false
        model.submit("interrupt", obj())
        val id = wire.sent.single().getJSONArray("args").getJSONObject(1).getString("commandId")
        val unknown = obj("commandId" to id, "sessionId" to "c1", "state" to "unknown")
        wire.reply(model, "chat:submit", unknown)
        model.checkReceipt()
        wire.reply(model, "chat:receipt", unknown)
        assertEquals(id, model.receiptToClear)
        storage.failWrites = true
        model.clearUncertainReceipt(id)
        assertTrue(model.status.contains("Could not clear"))
        assertTrue(model.unresolved)
        assertEquals(id, model.receiptToClear)
        storage.failWrites = false
        model.clearUncertainReceipt(id)
        assertFalse(model.unresolved)
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun invalidAttachmentStreamsAndChangedObserversCannotSubmitUploads() {
        assertNull(readAttachment { null })
        assertNull(readAttachment { throw java.io.IOException("No provider") })
        val header = byteArrayOf(-119, 80, 78, 71, 13, 10, 26, 10)
        open(terminal)
        val key = model.draftKey
        assertFalse(model.canResize(androidx.compose.ui.unit.IntSize.Zero))
        model.uploadPng("previous", key, header)
        model.control = false
        model.uploadPng("h", key, header)
        model.refreshRoster()
        assertTrue(wire.sent.isEmpty())
        model.detach()
        model.refreshRoster()
        assertEquals(1, wire.sent.count { it.getString("method") == "inventory" })
    }

    @Test fun aStaleOrMissingObservationTargetCannotCloseThePanelOrStartAnObserver() {
        for (row in listOf(null, obj("stale" to true), obj("canAttach" to false))) {
            model.open(row) { fail("Invalid observer") }
            assertNull(model.selected)
            assertTrue(wire.sent.isEmpty())
        }
    }

    @Test fun anUnknownReceiptAfterSwitchingDesktopsCannotClearTheOriginalCommand() {
        open(chat)
        val key = model.draftKey
        model.submit("send", obj())
        val id = wire.sent.single().getJSONArray("args").getJSONObject(1).getString("commandId")
        wire.reply(model, "chat:submit", obj())
        model.checkReceipt()
        model.address = "https://other.tail.ts.net:443"
        wire.reply(model, "chat:receipt", obj("state" to "unknown", "sessionId" to "c1", "commandId" to id))
        assertNull(model.receiptToClear)
        assertEquals(id, app.getSharedPreferences("unresolved-chat", 0).getString(key, null))
    }

    @Test fun worktreeTargetBindsTheDesktopSessionAndHandleAtReviewTime() {
        model.selected = terminal
        model.handle = "observer"
        val target = WorktreeTarget(model, terminal, "checkout")
        assertTrue(target.current())
        val original = model.address
        model.address = "https://other.tail.ts.net:443"
        assertFalse(target.current())
        model.address = original
        model.handle = "another"
        assertFalse(target.current())
        model.handle = "observer"
        model.selected = JSONObject(terminal.toString())
        assertFalse(target.current())
        model.selected = terminal
        model.connected = false
        assertFalse(target.current())
    }

    @Test fun cleanupUsesOnlyValidSavedHistoriesAndDropsLateResponses() {
        val row = obj("kind" to "conversation", "hostId" to "desk", "provider" to "codex", "id" to "abcdef")
        assertTrue(isSavedHistory(row))
        for ((field, value) in listOf("kind" to "live", "stale" to true, "provider" to "invalid", "id" to "bad", "hostId" to " ")) {
            assertFalse(isSavedHistory(JSONObject(row.toString()).put(field, value)))
        }
        val history = HistoryReview(model)
        history.preview("desk", "codex", 0, false, null)
        history.preview("desk", "codex", 36501, false, null)
        assertTrue(wire.sent.isEmpty())
        history.loadOutcomes()
        history.preview("desk", "codex", 30, false, null)
        history.active = false
        history.loadOutcomes()
        wire.reply(model, "cleanup:state", obj("results" to JSONArray().put(row), "lastRuns" to obj()))
        wire.reply(model, "cleanup:preview", obj())
        assertTrue(history.results.isEmpty())
        assertEquals("", history.message)
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun inventoryRefreshDuringAndAfterOpeningNeverDuplicatesAnObserver() {
        fun update(vararg rows: JSONObject) {
            model.refresh()
            wire.reply(model, "inventory", obj("sessions" to JSONArray(rows.toList())))
        }
        model.open(terminal)
        update(terminal)
        assertEquals(1, wire.sent.count { it.getString("method") == "terminal:open" })
        wire.reply(model, "terminal:open", "h")
        update(terminal)
        assertEquals("h", model.handle)
        model.handle = ""
        update(JSONObject(terminal.toString()).put("canAttach", false), chat, terminal)
        assertSame(terminal, model.selected)
        assertEquals(1, wire.sent.count { it.getString("method") == "terminal:open" })
        model.detach()
        model.alert = "removed:old"
        model.tab = "Attention"
        update()
        assertTrue(model.status.contains("fresh review"))
        assertFalse(model.checkingReviewSummary)
        model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
        model.openReviewQueue()
        wire.reply(model, "centcom:state", obj("directives" to JSONArray().put(obj("state" to "pending")),
            "automations" to JSONArray().put(obj("state" to "proposed"))))
        assertEquals("Directives", model.reviewSection)
        assertTrue(model.status.isEmpty())
    }

    @Test fun chatSubmissionsAndReceiptErrorsStayBoundToTheOriginalView() {
        model.handle = "h"
        model.control = true
        model.reviewStop()
        assertNull(model.stopReview)
        for (invalid in listOf(null, obj(), obj("chatSessionId" to 42), obj("chatSessionId" to " "))) {
            model.selected = invalid
            model.submit("send", obj())
        }
        assertTrue(wire.sent.isEmpty())
        model.selected = chat
        model.submit("send", obj())
        val id = wire.sent.single().getJSONArray("args").getJSONObject(1).getString("commandId")
        wire.reply(model, "chat:submit", obj("commandId" to id, "state" to "unknown", "sessionId" to "c1"))
        assertFalse(model.canReviewStop)
        assertNull(model.receiptToClear)
        val original = model.address
        val key = model.draftKey
        val prefs = app.getSharedPreferences("unresolved-chat", 0)
        for (change in listOf("handle", "desktop", "receipt")) {
            model.checkReceipt()
            val request = wire.sent.last().getString("id")
            when (change) {
                "handle" -> model.handle = "different"
                "desktop" -> model.address = "https://another.tail.ts.net:443"
                "receipt" -> {
                    prefs.edit().putString(key, "replacement").commit()
                    open(chat)
                }
            }
            model.receive(obj("id" to request, "error" to "Command receipt is unavailable; do not automatically resubmit"))
            assertNull(model.receiptToClear)
            model.handle = "h"
            model.address = original
            model.busy = false
        }
        assertEquals("replacement", prefs.getString(key, ""))
    }

    @Test fun failedSendsCannotReviveDisposedPanelsOrPublishErrorsForAnotherConnection() {
        val hosts = HostReadings(model)
        val queue = FlashQueueState(model)
        val orders = OpOrderEditor(model)
        val history = ScheduledHistory(model)
        val review = HistoryReview(model)
        model.bootstrap = obj("capabilities" to JSONArray().put("scheduled:runs"))
        model.connected = false
        history.read()
        assertFalse(history.busy)
        val failures = mutableListOf<String>()
        attachSocket(model) { method ->
            when (method) {
                "health" -> hosts.active = false
                "flash:list" -> model.connected = false
                "oporder:list" -> orders.active = false
                "scheduled:runs" -> history.active = false
                "cleanup:preview" -> review.active = false
                else -> return@attachSocket true
            }
            failures.add(method)
            false
        }
        hosts.refresh(HostPanel.Health)
        queue.refresh()
        model.connected = true
        orders.reload()
        history.read()
        review.preview("desk", "codex", 20, false, null)
        assertEquals(listOf("health", "flash:list", "oporder:list", "scheduled:runs", "cleanup:preview"), failures)
        assertEquals("Offline. No request sent.", model.status)
        assertTrue(listOf(hosts.message, queue.message, orders.message, history.message, review.message).all { it.isEmpty() })
    }

    @Test fun lateFileListsCannotReplaceNewerRequestsOrReachClosedPanels() {
        val changes = Changes(model, "desk", "build", "operation") { true }
        val files = JSONArray().put(obj("id" to "f", "path" to "a.txt"))
        changes.refresh()
        changes.refresh()
        wire.reply(model, "diff:files", files)
        assertTrue(changes.files.isEmpty())
        changes.active = false
        wire.reply(model, "diff:files", files)
        assertTrue(changes.files.isEmpty())
    }

    @Test fun cleanupRejectsMismatchesBeforeAReviewCanBeExecuted() {
        val history = HistoryReview(model)
        val item = obj("id" to "fixture", "key" to "desk/codex:fixture")
        fun response() = obj("items" to JSONArray().put(item), "hostId" to "desk", "provider" to "codex",
            "days" to 30, "allowPinned" to false, "token" to "fixture", "expiresAt" to System.currentTimeMillis() + 60000)
        fun preview(value: Any) {
            history.preview("desk", "codex", 30, false, "fixture")
            wire.reply(model, "cleanup:preview", value)
        }
        val malformed = listOf("bad", obj(), response().put("hostId", "other"), response().put("provider", "other"),
            response().put("days", 5), response().put("allowPinned", true), response().put("token", " "),
            response().put("token", 42), response().put("token", JSONObject.NULL), response().put("expiresAt", 0))
        val invalidItems = listOf(JSONArray().put(false), JSONArray(List(51) { item }), JSONArray(listOf(item, item)),
            JSONArray().put(obj("id" to 42)), JSONArray().put(obj("id" to "..")), JSONArray().put(obj("id" to "fixture")),
            JSONArray().put(obj("id" to "another", "key" to "desk/codex:another")))
        for (invalid in malformed + invalidItems.map { response().put("items", it) }) {
            preview(invalid)
            assertTrue(history.message.contains("did not match"))
            assertNull(history.preview)
        }
        val valid = response()
        val keys = listOf(item.getString("key"))
        preview(valid)
        history.execute(response(), keys)
        assertTrue(wire.sent.isEmpty())
        valid.put("expiresAt", 1)
        history.execute(valid, keys)
        assertNull(history.preview)
        assertTrue(history.message.contains("expired"))
        assertTrue(wire.sent.isEmpty())
        val reviewed = response()
        preview(reviewed)
        history.execute(reviewed, keys)
        history.execute(reviewed, keys)
        assertEquals(1, wire.sent.size)
        wire.reply(model, "cleanup:execute", "bad")
        assertTrue(history.message.contains("No confirmed deletion"))
        assertNull(history.preview)
    }

    @Test fun cleanupTimeoutsDoNotRetryOrAcceptUnverifiedRetentionSettings() {
        val history = HistoryReview(model)
        for (bad in listOf("bad", obj(), obj("results" to JSONArray()))) {
            history.loadOutcomes()
            wire.reply(model, "cleanup:state", bad)
            assertEquals("Invalid cleanup outcomes received.", history.message)
        }
        history.loadOutcomes()
        history.loadOutcomes()
        wire.reply(model, "cleanup:state", obj("results" to JSONArray(), "lastRuns" to obj()))
        assertTrue(history.loading)
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(history.message.startsWith("No reply"))
        assertFalse(history.loading)
        wire.sent.clear()
        history.preview("desk", "codex", 30, false, null)
        history.preview("desk", "codex", 30, false, null)
        assertEquals(1, wire.sent.size)
        main.idleFor(45, TimeUnit.SECONDS)
        assertFalse(history.busy)
        assertTrue(history.message.startsWith("No reply"))
        wire.sent.clear()
        history.saveRetention(obj(), JSONArray()) { fail("Unverified retention settings") }
        wire.reply(model, "cleanup:save-retention", "invalid")
        assertTrue(history.message.startsWith("Could not verify"))
        wire.sent.clear()
        model.connected = false
        history.preview("desk", "codex", 30, false, null)
        model.connected = true
        history.active = false
        history.preview("desk", "codex", 30, false, null)
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun opOrderRequiresACompleteMatchingPreviewAndCancelsOnlyAnActiveReview() {
        val editor = OpOrderEditor(model)
        editor.override("codex", "not selected")
        editor.edit("repository", "ignored")
        editor.apply()
        editor.preview()
        assertTrue(wire.sent.isEmpty())
        editor.select(obj())
        editor.override("codex", "no overrides")
        editor.create("desk")
        editor.edit("repository", "/checkout")
        editor.override("claude", "instructions")
        assertEquals("instructions", editor.draft!!.getJSONObject("overrides").getString("claude"))
        fun result() = obj("ready" to true, "revision" to "a".repeat(64), "repository" to "/checkout",
            "changes" to JSONArray(), "unsupported" to JSONArray())
        for (value in listOf("bad", obj(), obj("repository" to "/checkout"),
            obj("repository" to "/checkout", "changes" to JSONArray()), result().put("revision", "bad"))) {
            editor.preview()
            wire.reply(model, "oporder:preview", value)
            assertNull(editor.review)
            assertTrue(editor.message.contains("invalid revision"))
        }
        editor.preview()
        wire.reply(model, "oporder:preview", result().put("ready", false))
        editor.apply()
        assertTrue(wire.sent.isEmpty())
        editor.preview()
        wire.reply(model, "oporder:preview", result())
        editor.clearReview()
        assertTrue(wire.sent.isEmpty())
        editor.preview()
        wire.reply(model, "oporder:preview", result())
        model.connected = false
        editor.clearReview()
        editor.reload()
        assertTrue(wire.sent.isEmpty())
        model.connected = true
        editor.reload()
        editor.reload()
        assertEquals(1, wire.sent.size)
        wire.reply(model, "oporder:list", obj())
        assertTrue(editor.message.contains("Could not verify"))
        editor.change(obj(), true)
        wire.reply(model, "oporder:save", "bad")
        assertTrue(editor.message.contains("Could not verify"))
    }

    @Test fun staleOrderReadsAndLostRepliesCannotReplaceDraftsOrRepeatEdits() {
        val editor = OpOrderEditor(model)
        editor.reload()
        editor.connectionChanged()
        wire.reply(model, "oporder:list", JSONArray().put(obj("id" to "stale")))
        assertTrue(editor.orders.isEmpty())
        val first = obj("id" to "first")
        val second = obj("id" to "second")
        wire.reply(model, "oporder:list", JSONArray(listOf(first, second)))
        editor.select(second)
        editor.reload()
        wire.reply(model, "oporder:list", JSONArray(listOf(first, second)))
        assertEquals("second", editor.draft!!.getString("id"))
        editor.change(second, false)
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(editor.message.startsWith("No reply"))
        assertFalse(editor.busy)
        assertEquals(1, wire.sent.size)
        editor.reload()
        model.connected = false
        wire.reply(model, "oporder:list", JSONArray())
        assertEquals(2, editor.orders.size)
        editor.connectionChanged()
        editor.active = false
        model.connected = true
        editor.reload()
        assertEquals(1, wire.sent.size)
    }

    @Test fun hostReadingsIgnoreDoubleRefreshAndDisposedOrDisconnectedResults() {
        val readings = HostReadings(model)
        readings.refresh(HostPanel.Health)
        readings.refresh(HostPanel.Health)
        assertEquals(1, wire.sent.count { it.getString("method") == "health" })
        main.idleFor(45, TimeUnit.SECONDS)
        assertEquals("No reply for the host readings.", readings.message)
        assertFalse(readings.loading)
        wire.sent.clear()
        readings.refresh(HostPanel.Health)
        model.connected = false
        wire.reply(model, "health", JSONArray().put(obj("hostId" to "stale")))
        assertTrue(readings.samples.isEmpty())
        readings.refresh(HostPanel.Health)
        model.connected = true
        readings.active = false
        readings.refresh(HostPanel.Health)
        assertTrue(wire.sent.none { it.getString("method") == "health" })
    }

    @Test fun scheduledHistoryRequiresFreshIdentityAndExplicitRetryCapability() {
        val history = ScheduledHistory(model)
        val valid = obj("id" to "job", "hostId" to "desk", "status" to "failed", "launchId" to "launch",
            "retryBlocked" to true)
        val invalid = listOf(JSONObject(valid.toString()).put("retryBlocked", false),
            JSONObject(valid.toString()).put("status", "completed"),
            JSONObject(valid.toString()).put("retryRequested", true),
            JSONObject(valid.toString()).put("launchId", 42),
            JSONObject(valid.toString()).put("launchId", " "))
        model.bootstrap = obj("capabilities" to JSONArray().put("scheduled:runs"))
        history.retry(valid)
        history.read()
        history.read()
        assertEquals(1, wire.sent.size)
        wire.reply(model, "scheduled:runs", obj())
        assertFalse(history.verified)
        assertTrue(history.message.startsWith("Could not verify"))
        history.read()
        wire.reply(model, "scheduled:runs", JSONArray(invalid + listOf(valid, obj(), obj("id" to "missing-host"))))
        assertEquals(invalid + valid, history.runs)
        history.retry(valid)
        assertTrue(wire.sent.isEmpty())
        model.bootstrap.getJSONArray("capabilities").put("scheduled:retry")
        invalid.forEach(history::retry)
        history.retry(JSONObject(valid.toString()))
        assertTrue(wire.sent.isEmpty())
        history.retry(valid)
        assertEquals("scheduled:retry", wire.sent.single().getString("method"))
        main.idleFor(45, TimeUnit.SECONDS)
        assertFalse(history.verified)
        assertTrue(history.message.startsWith("No reply"))
        history.retry(valid)
        assertEquals(1, wire.sent.size)
        history.read()
        model.connected = false
        wire.reply(model, "scheduled:runs", JSONArray())
        assertFalse(history.verified)
        history.read()
        model.connected = true
        history.active = false
        history.read()
        assertEquals(1, wire.sent.size)
    }

    @Test fun worktreeReadsRejectInvalidFilesAndNeverReuseStaleDetails() {
        var current = false
        val changes = Changes(model, "desk", "build", "operation") { current }
        changes.refresh()
        assertTrue(wire.sent.isEmpty())
        current = true
        changes.refresh()
        wire.reply(model, "diff:files", "invalid")
        assertTrue(changes.error.contains("Could not read"))
        val file = obj("id" to "f", "path" to "README")
        changes.refresh()
        wire.reply(model, "diff:files", JSONArray(listOf(obj("id" to "no-path"), obj("path" to "no-id"), file)))
        assertEquals(listOf(file), changes.files)
        changes.select(file)
        wire.reply(model, "diff:detail", "invalid")
        assertNull(changes.detail)
        assertTrue(changes.error.contains("Could not read"))
        changes.refresh()
        wire.reply(model, "diff:files", JSONArray().put(file))
        assertSame(file, changes.file)
        assertEquals("f", wire.sent.single().getJSONArray("args").getJSONObject(0).getString("fileId"))
        current = false
        wire.reply(model, "diff:detail", obj("summary" to "stale"))
        assertNull(changes.detail)
        current = true
        changes.refresh()
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(changes.error.startsWith("No reply"))
        assertFalse(changes.loading)
    }

    @Test fun flashQueueTimeoutsAndLateInventoryNeverEnableObservation() {
        val queue = FlashQueueState(model)
        queue.refresh()
        queue.refresh()
        assertEquals(1, wire.sent.size)
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(queue.message.startsWith("No reply"))
        wire.sent.clear()
        val request = obj("id" to "a".repeat(32), "name" to "session", "hostId" to "desk",
            "provider" to "claude", "connected" to true, "state" to "pending",
            "expiresAt" to System.currentTimeMillis() / 1000 + 600)
        queue.refresh()
        wire.reply(model, "flash:list", JSONArray().put(request))
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(queue.message.startsWith("Could not verify"))
        wire.sent.clear()
        model.connected = false
        queue.refresh()
        assertTrue(wire.sent.isEmpty())
        model.connected = true
        queue.refresh()
        wire.reply(model, "flash:list", JSONArray().put(request))
        queue.active = false
        wire.reply(model, "inventory", obj("sessions" to JSONArray().put(terminal)))
        assertTrue(queue.terminals.isEmpty())
    }

    @Test fun stopAndWriteAcknowledgeOnlyTheHandleOriginallyReviewed() {
        open(terminal)
        for (change in listOf("switched", "detached", "same")) {
            model.drafts[model.draftKey] = "draft"
            model.sendTerminalDraft()
            when (change) {
                "switched" -> model.handle = "other"
                "detached" -> model.detach()
            }
            wire.reply(model, "terminal:write", true)
            if (change == "same") assertNull(model.drafts[model.draftKey])
            open(terminal)
            model.reviewStop()
            model.confirmStop(requireNotNull(model.stopReview))
            when (change) {
                "switched" -> model.handle = "other"
                "detached" -> model.detach()
            }
            wire.reply(model, "stop", true)
            if (change == "switched") assertEquals("other", model.handle) else assertNull(model.selected)
            open(terminal)
        }
        assertEquals(1, wire.sent.count { it.getString("method") == "inventory" })
    }

    @Test fun snapshotErrorsAreBoundToOneObserverAndOldSnapshotsDoNotOverwriteOutput() {
        for (change in listOf("switched", "detached", "same")) {
            model.open(terminal)
            wire.reply(model, "terminal:open", "h")
            val request = wire.sent.last()
            when (change) {
                "switched" -> model.handle = "other"
                "detached" -> model.detach()
            }
            model.receive(obj("id" to request.getString("id"), "error" to change))
            assertEquals(change == "same", model.status == change)
            wire.sent.remove(request)
        }
        model.open(terminal.put("terminalGeneration", ""))
        assertEquals(4, wire.sent.last().getJSONArray("args").length())
        wire.reply(model, "terminal:open", "current")
        model.receive(obj("event" to "terminal:data", "value" to obj("id" to "current", "data" to "live", "sequence" to 1)))
        wire.reply(model, "terminal:ready", obj("sequence" to 0, "text" to "old"))
        assertEquals("live", model.transcript)
        model.take()
        wire.reply(model, "terminal:take", obj("canControl" to false))
        assertFalse(model.control)
    }

    @Test fun unavailableControlAndDisconnectedSocketsRejectNewWrites() {
        val offline = CompanionModel(app)
        offline.connected = true
        var rejected = false
        offline.call("state", onNoReply = { rejected = true })
        assertTrue(rejected)
        assertTrue(offline.status.contains("No request sent"))
        model.connected = false
        model.submit("send", obj())
        model.open(terminal)
        model.connected = true
        model.open(terminal.put("stale", true))
        model.control = true
        model.submit("send", obj())
        assertFalse(model.canReviewStop)
        model.handle = "h"
        assertFalse(model.canReviewStop)
        model.receive(obj("event" to "connected"))
        assertTrue(wire.sent.all { it.getString("method") in setOf("state", "inventory") })
    }

    @Test fun malformedPersistedStateCannotResumeAnUnrelatedTerminal() {
        val origin = model.address
        val draft = android.os.Bundle().apply { putString("missing", null) }
        app.getSharedPreferences("unresolved-launch", 0).edit().putInt(origin, 42).apply()
        for (change in listOf("missing", "alert", "different", "stale", "invalid")) {
            val saved = android.os.Bundle().apply {
                putBundle("drafts", draft)
                putBundle("session", android.os.Bundle().apply {
                    putString("origin", if (change == "different") "https://other.tail.ts.net:443" else origin)
                })
            }
            val restored = CompanionModel(app, androidx.lifecycle.SavedStateHandle(mapOf("companion-screen" to saved)))
            assertTrue(restored.drafts.isEmpty())
            assertNull(restored.launchReview)
            val socket = attachSocket(restored)
            if (change == "alert") restored.alert = "pending"
            if (change == "invalid") restored.address = "bad"
            restored.refresh()
            socket.reply(restored, "inventory", obj("sessions" to JSONArray().put(terminal.put("stale", change == "stale"))))
            assertNull(restored.selected)
            assertTrue(socket.sent.none { it.getString("method") == "terminal:open" })
        }
    }

    @Test fun malformedAndAmbiguousAttentionTargetsNeverSelectAnotherSession() {
        val target = obj("transport" to "chat", "chatSessionId" to "c1")
        val item = obj("sessionKey" to chat.getString("key"))
        model.inventory = obj("sessions" to JSONArray(listOf(terminal, chat)))
        assertSame(chat, model.attentionSession(item))
        assertNull(model.attentionSession(item, true))
        for (bad in listOf(null, 1, " ", "missing")) {
            assertNull(model.attentionSession(obj("sessionKey" to bad)))
            assertNull(model.attentionSession(item.put("sessionIdentity", obj("transport" to "chat", "chatSessionId" to bad))))
        }
        assertNull(model.attentionSession(item.put("sessionIdentity", "bad")))
        assertNull(model.attentionSession(item.put("sessionIdentity", obj("transport" to "terminal"))))
        assertSame(chat, model.attentionSession(item.put("sessionIdentity", target), true))
        model.inventory.getJSONArray("sessions").put(chat)
        assertNull(model.attentionSession(item))
        model.inventory = obj("sessions" to JSONArray().put(chat))
        chat.put("transport", "unknown")
        target.put("transport", "unknown")
        assertNull(model.attentionSession(item))
        chat.put("canAttach", false)
        assertNull(model.attentionSession(item))
        model.open(chat)
        assertTrue(model.status.contains("unavailable"))
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun notificationsCheckBothIdentityFieldsAndRejectAmbiguousReviews() {
        model.openReviewQueue()
        assertTrue(wire.sent.isEmpty())
        model.keys.prefs.edit().putStringSet("origins", setOf(model.address)).apply()
        model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
        val valid = obj("id" to "d", "generation" to "v1", "state" to "pending")
        val invalid = JSONArray()
        for (bad in listOf(null, 1, " ")) {
            invalid.put(obj("state" to "pending", "id" to bad, "generation" to "v1"))
            invalid.put(obj("state" to "pending", "id" to "d", "generation" to bad))
        }
        fun review(directives: JSONArray, proposals: JSONArray = JSONArray()) {
            model.route(Intent().putExtra("origin", model.address).putExtra("alert", "d:v1").putExtra("kind", "review"))
            wire.reply(model, "centcom:state", obj("directives" to directives, "automations" to proposals))
        }
        review(invalid)
        assertEquals("", model.review)
        val rows = JSONArray().put(valid)
        review(rows, JSONArray().put(obj("id" to "d", "generation" to "v1", "state" to "proposed")))
        assertEquals("", model.review)
        review(rows)
        assertFalse(model.openedFromNotification(valid, "Automations"))
        assertTrue(model.openedFromNotification(valid, "Directives"))
        model.openReviewQueue()
        wire.reply(model, "centcom:state", obj())
        assertEquals("No pending CENTCOM reviews.", model.status)
        model.openReviewQueue()
        wire.reply(model, "centcom:state", obj("automations" to JSONArray().put(obj("state" to "proposed"))))
        assertEquals("Automations", model.reviewSection)
        assertTrue(wire.sent.all { it.getString("method") in setOf("state", "inventory") })
    }

    @Test fun invalidationsRefreshWithoutAcceptingOldOrMalformedReplies() {
        model.bootstrap = obj("capabilities" to JSONArray().put("centcom:state"))
        for (name in listOf("state:updated", "session:pinned", "sessions:deleted")) event(name, "")
        assertEquals(9, wire.sent.size)
        for (method in listOf("inventory", "state", "centcom:state")) {
            wire.reply(model, method, obj("stale" to true))
            wire.reply(model, method, obj("stale" to true))
            wire.reply(model, method, "bad")
        }
        assertFalse(model.inventory.has("stale"))
        assertFalse(model.bootstrap.has("stale"))
        assertFalse(model.commander.has("stale"))
        event("unexpected", "unknown")
        assertTrue(wire.sent.isEmpty())
    }

    @Test fun emptyOrUnrelatedHandlesCannotTakeControlOrCloseTheCurrentView() {
        val frames = listOf("terminal:data", "chat:events", "terminal:state", "chat:state")
        for (name in frames) event(name, "")
        assertFalse(model.control)
        model.open(terminal)
        wire.reply(model, "terminal:open", "bad")
        wire.reply(model, "terminal:ready", "malformed")
        for (name in frames + "terminal:exit") event(name, "foreign")
        assertFalse(model.control)
        assertEquals("bad", model.handle)
        event("terminal:exit", "bad")
        assertNull(model.selected)
        open(chat)
        model.control = false
        event("chat:state", "h")
        assertTrue(model.control)
        model.take()
        wire.reply(model, "chat:take", "malformed")
        assertFalse(model.control)
        model.take()
        model.detach()
        wire.reply(model, "chat:take", obj("canControl" to true))
        assertFalse(model.control)
    }

    @Test fun stopAndWriteRequireAnActiveControlledViewAndReadableEvidence() {
        val gates = listOf<() -> Unit>(
            { model.connected = false }, { model.control = false }, { model.handle = "" },
            { model.busy = true }
        )
        open(terminal)
        for (disable in gates) {
            disable()
            model.reviewStop()
            assertNull(model.stopReview)
            assertFalse(model.canSendTerminalDraft)
            model.resizeTerminal(10, 500)
            model.connected = true
            model.control = true
            model.handle = "h"
            model.busy = false
        }
        terminal.put("stale", true)
        assertFalse(model.canReviewStop)
        terminal.put("stale", false).put("canStop", false)
        assertFalse(model.canReviewStop)
        terminal.put("canStop", true)
        model.reviewStop()
        val reviewed = requireNotNull(model.stopReview)
        assertEquals("desk", reviewed.hostName)
        assertEquals("build", reviewed.title)
        model.handle = "new"
        model.confirmStop(reviewed)
        model.busy = true
        model.confirmStop(reviewed)
        model.cancelStop()
        model.confirmStop(reviewed)
        model.refreshAfterStop()
        assertTrue(wire.sent.none { it.getString("method") == "stop" })
        model.busy = false
        model.sendTerminalDraft()
        model.drafts[model.draftKey] = " "
        model.sendTerminalDraft()
        assertTrue(wire.sent.none { it.getString("method") == "terminal:write" })
        open(chat)
        model.resizeTerminal(20, 3)
        assertFalse(model.canSendTerminalDraft)
        model.reviewStop()
        model.confirmStop(requireNotNull(model.stopReview))
        assertEquals("stop", wire.sent.last().getJSONArray("args").getJSONObject(1).getString("operation"))
        assertFalse(model.canReviewStop)
    }

    @Test fun lateResponsesAndTimeoutsOnlyAffectTheViewThatRequestedThem() {
        var timeouts = 0
        model.call("outdated", failureIsCurrent = { false }, onNoReply = { timeouts++ })
        model.call("active", failureIsCurrent = { true }, onNoReply = { timeouts++ })
        main.idleFor(45, TimeUnit.SECONDS)
        assertEquals(1, timeouts)
        assertTrue(model.status.contains("active"))
        model.open(terminal)
        model.detach()
        wire.reply(model, "terminal:open", " ")
        model.open(terminal)
        model.detach()
        wire.reply(model, "terminal:open", JSONObject.NULL)
        model.open(terminal)
        wire.reply(model, "terminal:open", JSONObject.NULL)
        assertNull(model.selected)
        model.open(terminal)
        wire.reply(model, "terminal:open", "")
        assertTrue(model.status.contains("did not return"))
        model.open(terminal)
        wire.reply(model, "terminal:open", "h")
        model.handle = "new"
        wire.reply(model, "terminal:ready", obj("text" to "wrong"))
        assertEquals("", model.transcript)
        model.open(terminal)
        wire.reply(model, "terminal:open", "h")
        model.detach()
        wire.reply(model, "terminal:ready", obj("text" to "wrong"))
        assertEquals("", model.transcript)
        model.open(terminal)
        main.idleFor(45, TimeUnit.SECONDS)
        assertNull(model.selected)
    }

    @Test fun chatEventsPreserveOrderedPublicTextAndRequestNextPage() {
        val events = JSONArray().put(obj("sequence" to 1))
        for ((i, type) in listOf("tool.started", "tool.completed", "error", "other").withIndex()) {
            events.put(obj("sequence" to i + 2, "type" to type,
                "data" to obj("name" to "tool", "input" to "input", "output" to "result", "message" to "notice")))
        }
        open(chat)
        model.page(obj("cursor" to 6, "events" to events, "truncated" to true, "hasMore" to true))
        assertEquals("tool\ninput\nresult\nnotice\n", model.transcript)
        assertTrue(model.status.contains("expired"))
        assertEquals(6L, wire.sent.last().getJSONArray("args").getLong(1))
    }

    private fun awaitMain(predicate: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        do {
            main.idle()
            if (predicate()) return
            Thread.sleep(10)
        } while (System.nanoTime() < deadline)
        fail("No matching transition. Last status was ${model.status}")
    }

    @Test @Config(application = ControlledStorage::class)
    fun launchWaitsForDurableReviewAndRejectsUnconfirmedOrStaleResults() {
        val storage = app as ControlledStorage
        storage.failWrites = false
        val desktop = model.address
        val input = obj("hostId" to "desk")
        model.address = "invalid"
        model.startLaunch(input)
        model.clearLaunchReview("old")
        assertNull(model.launchReview)
        model.address = desktop
        model.connected = false
        model.startLaunch(input)
        model.connected = true
        model.busy = true
        model.startLaunch(input)
        model.busy = false
        assertFalse(model.launchBusy)
        for (change in listOf("offline", "switch", "invalid", "leave")) {
            storage.resumeWrite = java.util.concurrent.CountDownLatch(1)
            model.startLaunch(input)
            when (change) {
                "offline" -> model.connected = false
                "switch" -> model.address = "https://other.tail.ts.net"
                "invalid" -> model.address = ""
                "leave" -> model.leaveForeground()
            }
            storage.resumeWrite.countDown()
            awaitMain { !model.launchBusy }
            model.address = desktop
            model.connected = true
            assertNull(model.launchReview)
            assertTrue(wire.sent.isEmpty())
        }
        val socket = attachSocket(model)
        for (reply in listOf("bad", obj(), obj("name" to "  "))) {
            model.startLaunch(input)
            model.startLaunch(input)
            awaitMain { socket.sent.any { it.getString("method") == "create" } }
            val id = requireNotNull(model.launchReview)
            model.clearLaunchReview(id)
            assertTrue(model.launchBusy)
            socket.reply(model, "create", reply)
            assertTrue(model.status.contains("did not confirm"))
            model.startLaunch(input)
            model.clearLaunchReview("other")
            assertEquals(id, model.launchReview)
            assertFalse(model.launchBusy)
            assertTrue(socket.sent.none { it.getString("method") == "create" })
            storage.resumeWrite = java.util.concurrent.CountDownLatch(1)
            model.clearLaunchReview(id)
            model.clearLaunchReview(id)
            storage.resumeWrite.countDown()
            awaitMain { !model.launchBusy }
            assertNull(model.launchReview)
        }
    }

    @Test fun monitorPreferencesAndDraftsRemainScopedToTheDesktop() {
        val origin = model.address
        val prefs = model.keys.prefs
        prefs.edit().putString("baseline.$origin", "old").putString("summary.$origin", "old")
            .putString("sync.$origin", "old").apply()
        model.monitor(true)
        assertTrue(model.monitoring)
        for (name in listOf("baseline", "summary", "sync")) assertFalse(prefs.contains("$name.$origin"))
        model.address = "https://other.tail.ts.net"
        assertFalse(model.monitoring)
        model.address = "bad"
        assertFalse(model.monitoring)
        model.address = origin
        model.monitor(false)
        assertFalse(model.monitoring)
        assertFalse(prefs.contains("monitor"))
        prefs.edit().putString("monitor", "bad").apply()
        model.refreshMonitoring()
        assertFalse(model.monitoring)
        model.selected = obj("terminalGeneration" to 1)
        assertFalse(model.draftKey.endsWith("/1"))
    }

    @Test fun activationAndNotificationIntentsCannotIssueControlRequests() {
        model.keys.prefs.edit().putStringSet("origins", setOf(model.address)).apply()
        val intent = Intent().putExtra("origin", model.address)
        model.route(Intent().putExtra("origin", "bad"))
        model.connected = false
        model.openReviewQueue()
        model.route(intent)
        model.route(Intent(intent).putExtra("alert", "other").putExtra("kind", REVIEW_SUMMARY_KIND))
        assertEquals("Attention", model.tab)
        model.leaveForeground()
        model.route(intent)
        model.route(Intent(intent).putExtra("alert", "x"))
        assertTrue(wire.sent.isEmpty())
        attachSocket(model)
        model.route(Intent(intent).putExtra("alert", "gone:1"))
        assertEquals("Attention", model.tab)
        assertEquals("gone:1", model.alert)
    }

    @Test fun unansweredWritesAndStopsReleaseOnlyTheirOwnBusyFlags() {
        open(terminal)
        model.drafts[model.draftKey] = "keep"
        model.sendTerminalDraft()
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(model.canSendTerminalDraft)
        assertEquals("keep", model.drafts[model.draftKey])
        model.reviewStop()
        model.confirmStop(requireNotNull(model.stopReview))
        assertFalse(model.canReviewStop)
        main.idleFor(45, TimeUnit.SECONDS)
        assertTrue(model.stopNeedsRefresh)
        assertFalse(model.canReviewStop)
        model.refreshAfterStop()
        assertNull(model.selected)
        assertEquals(1, wire.sent.count { it.getString("method") == "terminal:write" })
        assertEquals(1, wire.sent.count { it.getString("method") == "stop" })
    }

    @Test fun receiptChecksRequireTheSameCommandSessionAndStoredIdentity() {
        open(chat)
        val payload = obj("text" to "preserve")
        val key = model.draftKey
        model.drafts[key] = "preserve"
        model.checkReceipt()
        model.submit("steer", payload)
        val command = wire.sent.single().getJSONArray("args").getJSONObject(1)
        val id = command.getString("commandId")
        model.checkReceipt()
        model.submit("send", payload)
        assertEquals(1, wire.sent.size)
        wire.reply(model, "chat:submit", JSONObject.NULL)
        assertTrue(model.unresolved)
        val result = obj("commandId" to id, "sessionId" to "c1", "state" to "unknown")
        for (invalid in listOf(obj(), obj("commandId" to id, "sessionId" to "wrong"))) {
            model.checkReceipt()
            wire.reply(model, "chat:receipt", invalid)
            assertNull(model.receiptToClear)
            assertTrue(model.unresolved)
        }
        model.checkReceipt()
        wire.reply(model, "chat:receipt", result)
        assertEquals(id, model.receiptToClear)
        model.clearUncertainReceipt("different")
        model.connected = false
        assertNull(model.receiptToClear)
        model.checkReceipt()
        model.connected = true
        model.handle = ""
        assertNull(model.receiptToClear)
        model.checkReceipt()
        model.handle = "h"
        model.busy = true
        assertNull(model.receiptToClear)
        model.busy = false
        assertTrue(wire.sent.isEmpty())
        val saved = app.getSharedPreferences("unresolved-chat", 0)
        saved.edit().putString(key, "replacement").apply()
        model.clearUncertainReceipt(id)
        assertTrue(model.unresolved)
        model.checkReceipt()
        wire.reply(model, "chat:receipt", result.put("state", "completed"))
        assertTrue(model.unresolved)
        saved.edit().putString(key, id).apply()
        model.checkReceipt()
        wire.reply(model, "chat:receipt", result.put("state", "failed").put("error", "declined"))
        assertFalse(model.unresolved)
        assertEquals("declined", model.status)
        assertEquals("preserve", model.drafts[key])
    }

    @Test fun aCompletedSendNeverErasesALaterEditOrAnotherSessionsDraft() {
        open(chat)
        val key = model.draftKey
        for (change in listOf("edit", "same", "detach")) {
            model.drafts[key] = "draft"
            model.submit("send", obj("text" to "draft"))
            val id = wire.sent.last().getJSONArray("args").getJSONObject(1).getString("commandId")
            if (change == "edit") model.drafts[key] = "edited"
            if (change == "detach") {
                model.detach()
                model.drafts[model.draftKey] = "other"
            }
            wire.reply(model, "chat:submit", obj("commandId" to id, "sessionId" to "c1", "state" to "completed"))
            if (change == "edit") assertEquals("edited", model.drafts[key]) else assertNull(model.drafts[key])
        }
        assertEquals("other", model.drafts[model.draftKey])
    }
}
