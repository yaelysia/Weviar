package org.weviar.android

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import org.json.JSONObject
import org.weviar.core.PlatformAssistant

internal data class AssistantPresenceLeave(val computer: String, val session: String)

/** The page currently showing a session suppresses its system notification. */
internal object AssistantPresence {
    internal val lock = Any()
    private data class State(val visible: Boolean, val computer: String, val session: String)
    private var state = State(false, "", "")

    /** Updates the visible page and returns the ended context, if a visible session ended. */
    fun update(visible: Boolean, computer: String, session: String): AssistantPresenceLeave? = synchronized(lock) {
        val previous = state
        state = State(visible, computer, session)
        if (previous.visible && (!visible || previous.computer != computer || previous.session != session)) {
            AssistantPresenceLeave(previous.computer, previous.session)
        } else {
            null
        }
    }

    fun matches(computer: String, session: String): Boolean = synchronized(lock) {
        val current = state
        current.visible && current.computer == computer && current.session == session
    }
}

/** Android 中控 channel, lock-screen public version, and desktop notification calls. */
internal class AssistantNotifier(context: Context) {
    companion object {
        const val CHANNEL = "assistant"
        const val EXTRA_ENDPOINT = "assistant_endpoint"
        const val EXTRA_MEMBER = "assistant_member"
        const val EXTRA_INCARNATION = "assistant_incarnation"
        const val EXTRA_SESSION = "assistant_session"
        private const val NOTIFICATION_ID = 2101
        private const val PREFERENCES = "weviar_assistant_notices"
        private const val MAX_RECORDS = 200
        private const val RECORD_TTL_MS = 48 * 60 * 60 * 1000L

        private data class SuppressedNotice(
            val noticeKey: String,
            val computerKey: String,
            val endpoint: String,
            val member: String,
            val incarnation: String,
            val session: String,
            val noticeId: String,
            val kind: String,
            val title: String,
            val summary: String,
            val receivedAt: Long,
        )

        private val suppressed = mutableListOf<SuppressedNotice>()

        private fun rememberSuppressedLocked(item: SuppressedNotice) {
            if (suppressed.any { it.noticeKey == item.noticeKey }) return
            suppressed.add(item)
            while (suppressed.size > ASSISTANT_DEFERRED_LIMIT) suppressed.removeAt(0)
        }

        fun register(context: Context) {
            context.getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(CHANNEL, "中控", NotificationManager.IMPORTANCE_DEFAULT)
                    .apply { description = "中控需要确认、完成或主动提醒。" },
            )
        }
    }

    private val app = context.applicationContext
    private val manager = app.getSystemService(NotificationManager::class.java)
    private val prefs = app.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE)

    init { register(app) }

    private fun stored(): JSONObject = try {
        JSONObject(prefs.getString("active", "{}") ?: "{}")
    } catch (_: Exception) {
        JSONObject()
    }

    private fun save(records: JSONObject) {
        prefs.edit().putString("active", records.toString()).commit()
    }

    /** Drop expired completed/message records and cap the rest; approvals still in the shade stay. */
    private fun cleanup(records: JSONObject, now: Long): Boolean {
        var changed = false
        val expired = mutableListOf<String>()
        val names = records.keys()
        while (names.hasNext()) {
            val name = names.next()
            val row = records.optJSONObject(name) ?: continue
            if (row.optString("kind") == "approval" && !row.optBoolean("cleared", false)) continue
            val shownAt = row.optLong("shown_at", 0L)
            if (shownAt <= 0L || now - shownAt > RECORD_TTL_MS) expired.add(name)
        }
        for (name in expired) {
            records.remove(name)
            manager.cancel(name, NOTIFICATION_ID)
            changed = true
        }
        if (records.length() > MAX_RECORDS) {
            val candidates = mutableListOf<Pair<String, Long>>()
            val rest = records.keys()
            while (rest.hasNext()) {
                val name = rest.next()
                val row = records.optJSONObject(name) ?: continue
                if (row.optString("kind") == "approval" && !row.optBoolean("cleared", false)) continue
                candidates.add(name to row.optLong("shown_at", Long.MAX_VALUE))
            }
            candidates.sortBy { it.second }
            for ((name, _) in candidates) {
                if (records.length() <= MAX_RECORDS) break
                records.remove(name)
                manager.cancel(name, NOTIFICATION_ID)
                changed = true
            }
        }
        return changed
    }

    private fun memberKey(request: JSONObject): String {
        val member = request.optJSONObject("member") ?: JSONObject()
        return "${member.optString("endpoint")}/${member.optString("member")}/${member.optString("incarnation")}"
    }

    private fun disabledReason(): String {
        val granted = Build.VERSION.SDK_INT < 33 ||
            app.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        if (!granted || !manager.areNotificationsEnabled()) return "系统通知已关闭"
        register(app)
        val channel = manager.getNotificationChannel(CHANNEL)
        if (channel?.importance == NotificationManager.IMPORTANCE_NONE) return "中控通知已关闭"
        return ""
    }

    fun show(request: JSONObject, operation: JSONObject): Pair<Boolean, String?> {
        val member = request.optJSONObject("member") ?: JSONObject()
        val endpoint = member.optString("endpoint")
        val memberId = member.optString("member")
        val incarnation = member.optString("incarnation")
        val computerKey = "$endpoint/$memberId/$incarnation"
        val session = operation.optString("session")
        val noticeId = operation.optString("id")
        val noticeKey = assistantNoticeKey(computerKey, noticeId)
        val now = System.currentTimeMillis()
        var bufferedWhileVisible = false
        val duplicateWhileVisible = synchronized(AssistantPresence.lock) {
            if (!AssistantPresence.matches(computerKey, session)) {
                false
            } else {
                val records = stored()
                val cleaned = cleanup(records, now)
                if (records.has(noticeKey)) {
                    // Keep the dedup record and any existing notification so a
                    // desktop retry cannot alert again or be replayed on leave.
                    if (cleaned) save(records)
                    true
                } else {
                    if (cleaned) save(records)
                    rememberSuppressedLocked(SuppressedNotice(
                        noticeKey = noticeKey,
                        computerKey = computerKey,
                        endpoint = endpoint,
                        member = memberId,
                        incarnation = incarnation,
                        session = session,
                        noticeId = noticeId,
                        kind = operation.optString("kind"),
                        title = operation.optString("title"),
                        summary = operation.optString("summary"),
                        receivedAt = now,
                    ))
                    bufferedWhileVisible = true
                    false
                }
            }
        }
        if (duplicateWhileVisible) return true to null
        if (bufferedWhileVisible) {
            manager.cancel(noticeKey, NOTIFICATION_ID)
            return true to null
        }
        val reason = disabledReason()
        if (reason.isNotEmpty()) {
            synchronized(AssistantPresence.lock) {
                val records = stored()
                if (cleanup(records, now)) save(records)
            }
            return false to reason
        }
        synchronized(AssistantPresence.lock) {
            val records = stored()
            val cleaned = cleanup(records, now)
            val activeKeys = records.keys().asSequence().associateWith { "shown" }
            if (!assistantNoticeIsNew(activeKeys, noticeKey)) {
                if (cleaned) save(records)
                return true to null
            }
            val title = operation.optString("title").ifBlank { "中控" }
            val summary = operation.optString("summary")
            val intent = Intent(app, AssistantActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                .putExtra(EXTRA_ENDPOINT, endpoint)
                .putExtra(EXTRA_MEMBER, memberId)
                .putExtra(EXTRA_INCARNATION, incarnation)
                .putExtra(EXTRA_SESSION, session)
            val pending = PendingIntent.getActivity(app, noticeKey.hashCode(), intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
            val publicVersion = Notification.Builder(app, CHANNEL)
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentTitle("中控有新消息")
                .build()
            val notice = Notification.Builder(app, CHANNEL)
                .setSmallIcon(android.R.drawable.stat_notify_sync)
                .setContentTitle(title)
                .setContentText(summary)
                .setStyle(Notification.BigTextStyle().bigText(summary))
                .setContentIntent(pending)
                .setAutoCancel(true)
                .setOnlyAlertOnce(true)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setPublicVersion(publicVersion)
                .setGroup(CHANNEL)
                .build()
            records.put(noticeKey, JSONObject().put("computer", computerKey)
                .put("endpoint", endpoint).put("member", memberId)
                .put("incarnation", incarnation).put("session", session)
                .put("kind", operation.optString("kind")).put("shown_at", now))
            save(records)
            manager.notify(noticeKey, NOTIFICATION_ID, notice)
        }
        return true to null
    }

    /** Replay notices suppressed only because their session was visible on screen. */
    fun flushSuppressed(computerKey: String, session: String, now: Long = System.currentTimeMillis()) {
        synchronized(AssistantPresence.lock) {
            val leaving = suppressed.filter { it.computerKey == computerKey && it.session == session }
            if (leaving.isEmpty()) return
            val selected = assistantSelectDeferredNotices(
                leaving.map { AssistantDeferredNotice(it.noticeKey, it.kind, it.receivedAt) },
                now,
            ).map { it.key }.toSet()
            val replay = leaving.filter { it.noticeKey in selected }
            suppressed.removeAll { it.computerKey == computerKey && it.session == session }
            for (item in replay) {
                val request = JSONObject().put("member", JSONObject()
                    .put("endpoint", item.endpoint)
                    .put("member", item.member)
                    .put("incarnation", item.incarnation))
                val operation = JSONObject()
                    .put("method", "assistant.notify")
                    .put("id", item.noticeId)
                    .put("kind", item.kind)
                    .put("session", item.session)
                    .put("title", item.title)
                    .put("summary", item.summary)
                show(request, operation)
            }
        }
    }

    fun withdraw(request: JSONObject, operation: JSONObject) {
        val key = assistantNoticeKey(memberKey(request), operation.optString("id"))
        synchronized(AssistantPresence.lock) {
            suppressed.removeAll { it.noticeKey == key }
            val records = stored()
            cleanup(records, System.currentTimeMillis())
            records.remove(key)
            save(records)
        }
        manager.cancel(key, NOTIFICATION_ID)
    }

    /**
     * Content was read in the visible session: clear its notices from the shade once, keeping dedup records.
     * An approval notice stays until the session no longer has an approval, which also covers a lost withdrawal.
     */
    fun cancelSessionRead(
        endpoint: String, member: String, incarnation: String, session: String, approvalGone: Boolean,
    ) {
        val computerKey = "$endpoint/$member/$incarnation"
        synchronized(AssistantPresence.lock) {
            val records = stored()
            var changed = false
            val names = records.keys()
            while (names.hasNext()) {
                val name = names.next()
                val row = records.optJSONObject(name) ?: continue
                if (row.optString("computer") == computerKey && row.optString("session") == session &&
                    (approvalGone || row.optString("kind") != "approval") && !row.optBoolean("cleared", false)) {
                    manager.cancel(name, NOTIFICATION_ID)
                    row.put("cleared", true)
                    changed = true
                }
            }
            if (changed) save(records)
        }
    }

    /** The user already handled this session's confirmation in the app. */
    fun cancelSession(endpoint: String, member: String, incarnation: String, session: String) {
        val computerKey = "$endpoint/$member/$incarnation"
        synchronized(AssistantPresence.lock) {
            suppressed.removeAll {
                it.computerKey == computerKey && it.session == session && it.kind == "approval"
            }
            val records = stored()
            val cleaned = cleanup(records, System.currentTimeMillis())
            val remove = mutableListOf<String>()
            val names = records.keys()
            while (names.hasNext()) {
                val name = names.next()
                val row = records.optJSONObject(name) ?: continue
                if (row.optString("computer") == computerKey && row.optString("session") == session &&
                    row.optString("kind") == "approval") remove.add(name)
            }
            for (name in remove) {
                records.remove(name)
                manager.cancel(name, NOTIFICATION_ID)
            }
            if (remove.isNotEmpty() || cleaned) save(records)
        }
    }
}

/** PlatformAssistant callback registered on the phone's one service-owned core. */
internal class NativeAssistantBridge(context: Context) : PlatformAssistant {
    private val notifier = AssistantNotifier(context)

    override fun control(requestJson: String): String = try {
        val request = JSONObject(requestJson)
        val operation = request.getJSONObject("operation")
        when (operation.getString("method")) {
            "assistant.notify" -> {
                val (shown, reason) = notifier.show(request, operation)
                val result = JSONObject().put("shown", shown)
                if (!shown && reason != null) result.put("reason", reason)
                success(result)
            }
            "assistant.withdraw" -> {
                notifier.withdraw(request, operation)
                success(JSONObject())
            }
            else -> failure("unsupported_capability", "只支持中控通知。")
        }
    } catch (error: Exception) {
        failure("internal", error.message ?: "通知处理失败。")
    }

    private fun success(result: JSONObject) = JSONObject().put("ok", true).put("result", result).toString()
    private fun failure(code: String, message: String) = JSONObject().put("ok", false)
        .put("error", JSONObject().put("code", code).put("message", message).put("execution", "not_started"))
        .toString()
}
