package com.agentc2.companion

import android.app.*
import android.content.Intent
import android.os.Handler
import android.os.Looper
import okhttp3.*
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

internal class AlertDelta(previous: Set<String>?, current: Set<String>) {
    val raised = current - (previous ?: current)
    val resolved = previous.orEmpty() - current
}

/** This connection has no control channel, request API or session handle. */
class AlertService : Service() {
    private val handler = Handler(Looper.getMainLooper())
    private val manager by lazy { getSystemService(NotificationManager::class.java) }
    private val keys by lazy { Pairings(this) }
    private var active: WebSocket? = null
    private var backoff = 1000L
    private var origin = ""
    private var generation = 0
    private val channels = mapOf("monitor" to "Monitoring", "input" to "Input requests",
        "failure" to "Failures", "completion" to "Completions", "review" to "CENTCOM reviews")

    override fun onBind(intent: Intent?) = null

    override fun onCreate() {
        super.onCreate()
        channels.forEach { (id, name) ->
            val priority = if (id == "monitor") NotificationManager.IMPORTANCE_LOW else NotificationManager.IMPORTANCE_DEFAULT
            manager.createNotificationChannel(NotificationChannel(id, name, priority))
        }
    }

    private fun tap(id: String = "", kind: String = ""): PendingIntent {
        val intent = Intent(this, MainActivity::class.java).setIdentifier(origin + id)
            .putExtra("alert", id).putExtra("kind", kind).putExtra("origin", origin)
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        return PendingIntent.getActivity(this, 0, intent, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    }

    private fun builder(channel: String) = Notification.Builder(this, channel)
        .setSmallIcon(R.drawable.ic_companion).setContentTitle("AgentC2 Companion")
        .setVisibility(Notification.VISIBILITY_PRIVATE).setOnlyAlertOnce(true)

    private fun status(text: String): Notification {
        val stop = PendingIntent.getService(this, 1, Intent(this, AlertService::class.java).setAction("stop"),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        return builder("monitor").setContentText(text).setOngoing(true).setContentIntent(tap())
            .addAction(Notification.Action.Builder(null, "Stop monitoring", stop).build()).build()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val saved = keys.prefs.getString("monitor", null)
        if (intent?.action == "stop" || saved.isNullOrBlank() || !manager.areNotificationsEnabled()) {
            // The system may have accepted a foreground start before the user
            // turned monitoring off or revoked notification permission.
            if (origin.isEmpty()) startForeground(1, status("Stopping monitoring…"))
            end()
            return START_NOT_STICKY
        }
        if (origin != saved) {
            disconnect()
            origin = saved
            startForeground(1, status("Connecting to desktop…"))
            connect()
        }
        return START_STICKY
    }

    private fun disconnect() {
        generation++
        handler.removeCallbacksAndMessages(null)
        active?.cancel()
        active = null
    }

    private fun end() {
        disconnect()
        keys.prefs.edit().remove("monitor").apply()
        origin = ""
        stopForeground(STOP_FOREGROUND_REMOVE)
        manager.cancelAll()
        stopSelf()
    }

    override fun onDestroy() {
        disconnect()
        super.onDestroy()
    }

    private fun connect() {
        val policy = ConnectionPolicy.parse(origin) ?: return end()
        val attempt = ++generation
        val listener = object : WebSocketListener() {
            private fun lost(revoked: Boolean) {
                handler.post {
                    if (generation != attempt) return@post
                    generation++
                    if (revoked) {
                        keys.forget(origin)
                        end()
                    } else {
                        manager.notify(1, status("Disconnected · retrying"))
                        handler.postDelayed({ connect() }, backoff)
                        backoff = (backoff * 2).coerceAtMost(60000L)
                    }
                }
            }
            override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) = lost(response?.code == 401)
            override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                webSocket.close(1000, null)
                lost(code == 4001 || code == 4003)
            }
            override fun onMessage(webSocket: WebSocket, text: String) {
                val snapshot = runCatching { JSONObject(text) }.getOrNull() ?: return
                if (snapshot.optString("event") != "alerts:snapshot" || !snapshot.has("items")) return
                handler.post { if (generation == attempt) sync(snapshot) }
            }
        }
        active = runCatching { Gateway(keys, policy).socket(listener, true) }.getOrElse { end(); null }
    }

    internal fun sync(snapshot: JSONObject) {
        if (!manager.areNotificationsEnabled()) return end()
        backoff = 1000L
        val rows = snapshot.optJSONArray("items").rows().take(100)
            .associateBy { it.optString("id") + ":" + it.optString("generation") }
        val key = "baseline.$origin"
        val delta = AlertDelta(keys.prefs.getStringSet(key, null), rows.keys)
        delta.resolved.forEach { manager.cancel(it, 2) }
        val previousSummary = keys.prefs.getStringSet("summary.$origin", emptySet()).orEmpty().intersect(rows.keys)
        val summary = if (delta.raised.size > 1) previousSummary + delta.raised else previousSummary
        if (summary.isEmpty()) manager.cancel(3)
        else if (delta.raised.size > 1 || delta.resolved.isNotEmpty()) {
            manager.notify(3, builder("input").setContentText("Pending updates · " + summary.size)
                .setContentIntent(tap("summary", "inbox")).setAutoCancel(true).build())
        }
        if (delta.raised.size == 1) {
            val id = delta.raised.first()
            val kind = rows.getValue(id).optString("kind")
            if (kind in channels && kind != "monitor") manager.notify(id, 2, builder(kind)
                .setContentText(channels[kind]).setContentIntent(tap(id, kind)).setAutoCancel(true).build())
        }
        val now = DateFormat.getTimeInstance().format(Date())
        keys.prefs.edit().putStringSet(key, rows.keys).putStringSet("summary.$origin", summary)
            .putString("sync.$origin", now).apply()
        manager.notify(1, status("Last sync · $now"))
    }
}
