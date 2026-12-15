package org.weviar.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Handler
import android.os.Looper

/** Only durable local events reach this adapter. No content or sender on the lock screen. */
internal class StorageNotices(private val context: Context) {
    companion object {
        const val MESSAGES = "inbox"
        const val TRANSFERS = "transfers"
        const val OPEN_INBOX = "org.weviar.android.OPEN_INBOX"
    }
    private val main = Handler(Looper.getMainLooper())
    private val manager = context.getSystemService(NotificationManager::class.java)

    fun register() {
        manager.createNotificationChannels(listOf(
            NotificationChannel(MESSAGES, "新消息与附件", NotificationManager.IMPORTANCE_DEFAULT),
            NotificationChannel(TRANSFERS, "文件与传输结果", NotificationManager.IMPORTANCE_LOW)
        ))
    }

    fun enqueue(event: StorageEvent, id: String) {
        // Never block the storage lock on a system call or change the original receipt.
        main.post { runCatching { show(event, id) } }
    }

    private fun show(event: StorageEvent, id: String) {
        val channel = when (event) {
            StorageEvent.FILE, StorageEvent.COMPLETE, StorageEvent.FAILED -> TRANSFERS
            else -> MESSAGES
        }
        val tag = if (channel == MESSAGES) "message-$id" else "transfer"
        if (event == StorageEvent.READ) { manager.cancel(tag, 1); return }
        if (!manager.areNotificationsEnabled() ||
            manager.getNotificationChannel(channel)?.importance == NotificationManager.IMPORTANCE_NONE) return
        val intent = when (event) {
            StorageEvent.FILE -> Intent(context, StorageActivity::class.java)
            StorageEvent.COMPLETE, StorageEvent.FAILED -> Intent(context, TransfersActivity::class.java)
            else -> Intent(context, ExchangeActivity::class.java).setAction(OPEN_INBOX)
        }.addFlags(Intent.FLAG_ACTIVITY_REORDER_TO_FRONT or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        val action = PendingIntent.getActivity(context, 0, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val title = when (event) {
            StorageEvent.MESSAGE -> "收到新消息"
            StorageEvent.ATTACHMENTS -> "收到消息，正在接收附件"
            StorageEvent.SAVED -> "消息附件已保存"
            StorageEvent.INTERRUPTED -> "附件接收中断，点按查看"
            StorageEvent.FILE -> "文件已写入开放目录"
            StorageEvent.COMPLETE -> "文件传输已完成"
            StorageEvent.FAILED -> "文件传输未完成，点按查看"
            StorageEvent.READ -> return
        }
        val notice = Notification.Builder(context, channel)
            .setSmallIcon(if (channel == MESSAGES) android.R.drawable.ic_dialog_email else android.R.drawable.stat_sys_download_done)
            .setContentTitle(title).setContentIntent(action).setAutoCancel(true)
            .setVisibility(Notification.VISIBILITY_PRIVATE).setOnlyAlertOnce(true)
            .setGroup(channel).build()
        manager.notify(tag, 1, notice)
    }
}
