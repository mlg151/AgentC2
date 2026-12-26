package com.agentc2.companion

import android.app.*
import android.content.Intent
import android.os.Bundle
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

private const val MAX_REMEMBERED_ALERTS = 1024
private const val SUMMARY_NOTIFICATION_ID = 3
private const val SUMMARY_DESTINATION_EXTRA = "com.agentc2.companion.summaryDestination"
internal const val ALERT_SUMMARY = "summary"
internal const val REVIEW_SUMMARY_KIND = "review-summary"

/** This connection has no control channel, request API or session handle. */
class AlertService internal constructor(
    internal val openAlerts: (AlertService, DeviceCredentials, ConnectionPolicy, CompanionSocketListener) -> WebSocket
) : Service() {
    constructor() : this({ service, keys, policy, listener ->
        Gateway(keys, policy, service.applicationContext).socket(listener, true)
    })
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
        val saved = keys.prefs.getString("monitor", null)?.let(ConnectionPolicy::parse)
        if (intent?.action == "stop" || saved == null || !manager.areNotificationsEnabled()) {
            // The system may have accepted a foreground start before the user
            // turned monitoring off or revoked notification permission.
            if (origin.isEmpty()) startForeground(1, status("Stopping monitoring…"))
            end()
            return START_NOT_STICKY
        }
        if (origin != saved.origin) {
            disconnect()
            if (origin.isNotEmpty()) manager.cancelAll()
            origin = saved.origin
            startForeground(1, status("Connecting to desktop…"))
            connect(saved)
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

    private fun connect(policy: ConnectionPolicy) {
        if (!manager.areNotificationsEnabled()) return end()
        val attempt = ++generation
        val listener = CompanionSocketListener(
            message = { text ->
                val snapshot = runCatching { JSONObject(text) }.getOrNull()
                if (snapshot?.optString("event") == "alerts:snapshot" && snapshot.has("items")) {
                    handler.post { if (generation == attempt) sync(snapshot) }
                }
            },
            disconnected = { revoked ->
                handler.post {
                    if (generation != attempt) return@post
                    generation++
                    if (revoked && !keys.hasCredential(origin)) {
                        end()
                    } else {
                        retry(policy, "Disconnected · retrying")
                    }
                }
            }
        )
        active = try {
            openAlerts(this, keys, policy, listener)
        } catch (_: VpnRequired) {
            retry(policy, "Waiting for Tailscale…")
            null
        } catch (_: Exception) {
            end()
            null
        }
    }

    private fun retry(policy: ConnectionPolicy, text: String) {
        manager.notify(1, status(text))
        handler.postDelayed({ connect(policy) }, backoff)
        backoff = (backoff * 2).coerceAtMost(60000L)
    }

    internal fun sync(snapshot: JSONObject) {
        if (!manager.areNotificationsEnabled()) return end()
        backoff = 1000L
        val rows = snapshot.optJSONArray("items").rows().take(100)
            .associateBy { it.optString("id") + ":" + it.optString("generation") }
        val key = "baseline.$origin"
        val previous = keys.prefs.getStringSet(key, null)
        val truncated = snapshot.optBoolean("truncated")
        // A bounded snapshot can omit alerts that are still pending. Wait for
        // a complete snapshot before treating an absent identity as resolved.
        val current = if (truncated) rows.keys + previous.orEmpty() else rows.keys
        val remembered = current.take(MAX_REMEMBERED_ALERTS).toSet()
        val delta = AlertDelta(previous, current)
        delta.resolved.forEach { manager.cancel(it, 2) }
        val activeSummary = manager.activeNotifications.firstOrNull { it.id == SUMMARY_NOTIFICATION_ID }?.notification
        val retainedSummary = if (activeSummary == null) emptySet() else
            keys.prefs.getStringSet("summary.$origin", null).orEmpty().intersect(remembered)
        val newGroup = delta.raised.size > 1
        val summary = if (newGroup) retainedSummary + delta.raised else retainedSummary
        val visibleSummary = summary.intersect(rows.keys)
        val kinds = visibleSummary.map { rows.getValue(it).optString("kind") }.toSet()
        val summaryChannel = listOf("review", "failure", "input", "completion").firstOrNull { channel ->
            channel in kinds && (manager.getNotificationChannel(channel)?.importance ?: NotificationManager.IMPORTANCE_NONE) > NotificationManager.IMPORTANCE_NONE
        }
        if (summaryChannel == null) {
            if (activeSummary != null && (!truncated || summary.isEmpty())) manager.cancel(SUMMARY_NOTIFICATION_ID)
        } else {
            val text = "Pending updates · " + visibleSummary.size
            val destination = if (kinds == setOf("review") && visibleSummary.size == summary.size) REVIEW_SUMMARY_KIND else "inbox"
            val presentationChanged = activeSummary != null && (activeSummary.channelId != summaryChannel ||
                activeSummary.extras.getCharSequence(Notification.EXTRA_TEXT)?.toString() != text ||
                activeSummary.extras.getString(SUMMARY_DESTINATION_EXTRA) != destination)
            if (newGroup || presentationChanged) {
                manager.notify(SUMMARY_NOTIFICATION_ID, builder(summaryChannel).setContentText(text)
                    .addExtras(Bundle().apply { putString(SUMMARY_DESTINATION_EXTRA, destination) })
                    .setContentIntent(tap(ALERT_SUMMARY, destination)).setAutoCancel(true).build())
            }
        }
        if (delta.raised.size == 1) {
            val id = delta.raised.first()
            val kind = rows.getValue(id).optString("kind")
            if (kind in channels && kind != "monitor") manager.notify(id, 2, builder(kind)
                .setContentText(channels[kind]).setContentIntent(tap(id, kind)).setAutoCancel(true).build())
        }
        val now = DateFormat.getTimeInstance().format(Date())
        keys.prefs.edit().putStringSet(key, remembered).putStringSet("summary.$origin", summary)
            .putString("sync.$origin", now).apply()
        manager.notify(1, status("Last sync · $now"))
    }
}
