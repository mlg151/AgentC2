package com.agentc2.companion

import android.content.Intent
import android.net.Uri
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import org.json.JSONArray
import org.json.JSONObject

private val codeFence = Regex(" {0,3}(`{3,}|~{3,})(.*)")

/** Render common block Markdown as native text. Never interpret HTML or launch embedded links. */
internal fun chatText(text: String) = buildAnnotatedString {
    var openFence: String? = null
    text.lineSequence().forEach { line ->
        val fence = codeFence.matchEntire(line)?.destructured
        val active = openFence
        if (active != null) {
            if (fence != null && fence.component1().startsWith(active) && fence.component2().isBlank()) {
                openFence = null
            } else {
                withStyle(SpanStyle(fontFamily = FontFamily.Monospace)) { appendLine(line) }
            }
            return@forEach
        }
        if (fence != null) {
            val (marker, info) = fence
            if (marker.first() == '~' || '`' !in info) {
                openFence = marker
                return@forEach
            }
        }
        when {
            line.startsWith("#") && line.trimStart('#').startsWith(" ") ->
                withStyle(SpanStyle(fontWeight = FontWeight.Bold)) { appendLine(line.trimStart('#', ' ')) }
            line.startsWith("- ") -> appendLine("• " + line.drop(2))
            else -> appendLine(line)
        }
    }
}

@Composable
internal fun ReviewRequest(m: CompanionModel, request: JSONObject) {
    val data = request.optJSONObject("data") ?: return
    val allowed = request.optString("state") == "pending" && m.control && !m.busy && !m.unresolved
    fun payload() = obj("requestId" to request.optString("requestId"),
        "turnId" to (request.opt("turnId") ?: JSONObject.NULL), "itemId" to (request.opt("itemId") ?: JSONObject.NULL))
    Column(Modifier.heightIn(max = 210.dp).verticalScroll(rememberScrollState())) {
        if (!allowed) Text("Check the request status before replying.")
        when (request.optString("type")) {
            "approval.requested" -> {
                val detail = data.optString("action") + "\n" + data.optString("detail")
                Text(detail)
                Row {
                    listOf("deny", "allow").forEach { decision ->
                        Confirm(decision, detail, allowed) { m.submit("respond", payload().put("decision", decision)) }
                    }
                }
            }
            "question.requested" -> {
                val questions = data.optJSONArray("questions").rows()
                val answers = JSONArray()
                questions.forEach { question ->
                    val id = question.optString("id")
                    var text by rememberSaveable(id) { mutableStateOf("") }
                    var selected by rememberSaveable(id) { mutableStateOf(arrayListOf<String>()) }
                    Text(question.optString("question"))
                    val options = question.optJSONArray("options") ?: JSONArray()
                    for (index in 0 until options.length()) {
                        val option = options.optString(index)
                        Row {
                            Checkbox(checked = option in selected, enabled = allowed, onCheckedChange = { checked ->
                                val next = if (question.optBoolean("multiple")) ArrayList(selected) else arrayListOf()
                                if (checked) next.add(option) else next.remove(option)
                                selected = next
                            })
                            Text(option)
                        }
                    }
                    Field("Written response", text) { text = it.take(10000) }
                    val values = selected + listOf(text.trim()).filter(String::isNotEmpty)
                    answers.put(obj("questionId" to id, "answers" to JSONArray(values)))
                }
                Confirm("Submit answers", answers.toString(2), allowed && questions.isNotEmpty()) {
                    m.submit("respond", payload().put("answers", answers))
                }
            }
        }
    }
}

internal fun previewUri(address: String, value: String): Uri? {
    val desktop = Uri.parse(address)
    val preview = Uri.parse(value)
    if (preview.userInfo != null || preview.host != desktop.host || preview.scheme != desktop.scheme ||
        preview.port !in 1..65535 || preview.port == desktop.port || value.contains('\\')) return null
    return preview
}

@Composable
internal fun SessionTools(m: CompanionModel, row: JSONObject) {
    val context = LocalContext.current
    val key = m.current
    val handle = m.handle
    var urls by remember(handle) { mutableStateOf(emptyList<JSONObject>()) }
    var files by remember(handle) { mutableStateOf(emptyList<JSONObject>()) }
    var notes by rememberSaveable(key) { mutableStateOf<String?>(null) }
    var project by rememberSaveable(key) { mutableStateOf("") }
    if (m.supports("metadata:read")) {
        if (notes == null) Action("Notes & project") {
            m.call("metadata:read", key) { result ->
                if (m.current == key && result is JSONObject) {
                    project = result.optString("project")
                    notes = result.optString("notes")
                }
            }
        } else {
            Field("Project", project) { project = it.take(100) }
            Field("Handoff notes", notes.orEmpty()) { notes = it.take(20000) }
            Action("Save notes", m.connected && m.supports("metadata:update")) {
                m.call("metadata:update", key, obj("notes" to notes, "project" to project)) {
                    if (m.current == key) { notes = null; m.refresh() }
                }
            }
        }
    }
    if (m.supports("tunnel:list") && m.supports("tunnel:open")) {
        Action("Development previews") {
            m.call("tunnel:list", key) { if (handle == m.handle) urls = (it as? JSONArray).rows() }
        }
        urls.forEach { item ->
            val url = item.optString("url")
            Action("Open $url in browser") {
                m.call("tunnel:open", handle, url) { result ->
                    if (handle != m.handle) return@call
                    val uri = previewUri(m.address, result as? String ?: "")
                    if (uri == null) m.status = "Invalid isolated preview address."
                    else runCatching { context.startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE)) }
                        .onFailure { m.status = "No browser is available." }
                }
            }
        }
    }
    if (!m.chat && m.supports("flash:list")) FlashTraffic(m, row)
    if (!row.isNull("worktreeOperation") && listOf("sitrep:preview", "sitrep:launch", "sitrep:cancel").all(m::supports)) {
        key(handle) { Handoff(m, row) }
    }
    if (!row.isNull("worktreeOperation") && m.supports("diff:files")) {
        fun scope() = obj("hostId" to row.optString("hostId"), "name" to row.optString("id"),
            "operationId" to row.optString("worktreeOperation"))
        Action("Changed files") {
            m.call("diff:files", scope()) { if (m.handle == handle) files = (it as? JSONArray).rows() }
        }
        files.forEach { file ->
            Action(file.optString("path")) {
                m.call("diff:detail", scope().put("fileId", file.optString("id"))) {
                    if (m.handle == handle && it is JSONObject) m.detail = it.toString(2)
                }
            }
        }
    }
}

@Composable
private fun FlashTraffic(m: CompanionModel, session: JSONObject) {
    val handle = m.handle
    val host = session.optString("hostId")
    val name = session.optString("id")
    var requests by remember(handle) { mutableStateOf<List<JSONObject>?>(null) }
    Action("Flash Traffic", m.connected && handle.isNotEmpty() && !m.busy) {
        requests = null
        m.call("flash:list") { rows ->
            if (handle == m.handle) requests = (rows as? JSONArray).rows().filter {
                it.optString("hostId") == host && it.optString("name") == name && it.optString("state") == "pending"
            }
        }
    }
    if (requests?.isEmpty() == true) Text("No pending requests for this terminal.")
    requests.orEmpty().forEach { request ->
        val evidence = "$host / $name\n" + request.optString("tool") + "\n" + request.optString("action")
        val id = request.optString("id")
        SelectionContainer { Text(evidence) }
        if (!m.control) Text("Take control to respond.")
        key(handle, id) {
            Row {
                listOf("deny", "allow").forEach { decision ->
                    val enabled = m.control && m.connected && m.supports("flash:decide") &&
                        request.optBoolean("connected") && !m.busy && id.isNotBlank()
                    Confirm(decision, evidence, enabled) {
                        requests = null
                        m.busy = true
                        val input = obj("hostId" to host, "name" to name, "id" to id, "decision" to decision)
                        m.call("flash:decide", input) {
                            if (m.handle == handle) { m.busy = false; m.status = "Decision submitted. Refresh Flash Traffic to verify." }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun Handoff(m: CompanionModel, row: JSONObject) {
    val handle = m.handle
    val source = row.optString("hostId")
    val hosts = m.bootstrap.optJSONObject("settings")?.optJSONArray("hosts").rows().filter {
        it.optBoolean("enabled", true) && (it.optString("kind") == "ssh" || m.supports("sitrep:local"))
    }
    if (hosts.none { it.optString("id") == source }) return
    var editing by rememberSaveable { mutableStateOf(false) }
    if (!editing) {
        Action("Send SitRep") { editing = true }
        return
    }
    var host by rememberSaveable { mutableStateOf(source) }
    var checkout by rememberSaveable { mutableStateOf("") }
    var objective by rememberSaveable { mutableStateOf(row.optString("title").take(2000)) }
    var summary by rememberSaveable { mutableStateOf("") }
    var next by rememberSaveable { mutableStateOf("") }
    var provider by rememberSaveable { mutableStateOf("codex") }
    val operation = rememberSaveable { java.util.UUID.randomUUID().toString().replace("-", "") }
    val input = obj("sourceHostId" to source, "targetHostId" to host, "name" to row.optString("id"),
        "operationId" to row.optString("worktreeOperation"), "repository" to checkout, "testCommand" to "")
    var preview by remember(input.toString(), handle) { mutableStateOf<JSONObject?>(null) }
    val available = m.connected && handle.isNotEmpty() && !m.busy && hosts.any { it.optString("id") == host }
    Text("Send a reviewed patch from $source to $host")
    Row(Modifier.horizontalScroll(rememberScrollState())) {
        hosts.forEach { dest ->
            Action(dest.optString("name"), !m.busy) { host = dest.optString("id"); checkout = "" }
        }
    }
    if (host != source) Field("Recipient checkout", checkout) { checkout = it.take(4096) }
    Field("Objective", objective) { objective = it.take(2000) }
    Field("Summary", summary) { summary = it.take(4000) }
    Field("Next steps", next) { next = it.take(2000) }
    Text("$provider · gated permissions · no verification command")
    Row(Modifier.horizontalScroll(rememberScrollState())) {
        listOf("codex", "claude", "antigravity").forEach { Action(it) { provider = it } }
    }
    Action("Review handoff", available && objective.isNotBlank() && summary.isNotBlank() &&
        (host == source || checkout.startsWith("/"))) {
        m.busy = true
        preview = null
        m.call("sitrep:preview", input) {
            if (handle == m.handle) { m.busy = false; preview = it as? JSONObject }
        }
    }
    preview?.let { review ->
        val evidence = review.toString(2)
        SelectionContainer { Text(evidence, fontFamily = FontFamily.Monospace) }
        if (review.optBoolean("ready") && !review.optBoolean("patchPreviewTruncated") && review.optString("id").isNotEmpty()) {
            val recipient = obj("id" to review.optString("id"), "operationId" to operation,
                "objective" to objective, "summary" to summary, "nextSteps" to next, "title" to objective.take(100),
                "slug" to "handoff", "provider" to provider, "roeProfile" to "gated")
            Confirm("Launch recipient", "$host · $provider · gated permissions\n" + recipient.toString(2) + "\n" + evidence,
                available && objective.isNotBlank() && summary.isNotBlank()) {
                preview = null
                m.busy = true
                m.call("sitrep:launch", recipient) {
                    if (handle == m.handle) {
                        m.busy = false
                        editing = false
                        m.status = "Handoff launched on $host."
                        m.refresh()
                    }
                }
            }
        } else Text("Review the warnings or a truncated patch on the desktop.")
    }
    Action("Cancel handoff", !m.busy) {
        if (m.connected) m.call("sitrep:cancel")
        editing = false
    }
}
