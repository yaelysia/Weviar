package org.weviar.android

internal data class ExchangeInput(val text: String = "", val uris: List<String> = emptyList(),
    val mime: String = "", val plain: Boolean = false)
internal data class Recipient(val endpoint: String, val member: String, val incarnation: String, val label: String)
internal data class Attachment(val token: String, val name: String, val type: String, val bytes: Long)
internal data class Message(val id: String, val incoming: Boolean, val peer: Recipient?, val time: Long,
    val unread: Boolean, val link: Boolean, val text: String, val count: Int,
    val files: List<Attachment>, val status: Delivery, val peerRead: Boolean)
internal data class Mailbox(val peers: List<Recipient>, val messages: List<Message>, val unread: Int, val active: Boolean, val more: Boolean = false, val historical: Boolean = false)

internal enum class Delivery { DRAFT, SENDING, UNKNOWN, RECORDED, RECEIVING, SAVED, INTERRUPTED }

/** A successful query can carry an explicit miss. Never treat a transfer
 * receipt as a read receipt, or an acknowledged file reference as a local file. */
internal object ExchangePolicy {
    fun isWebLink(text: String): Boolean {
        if (text.any { it.isWhitespace() || it.isISOControl() }) return false
        return runCatching {
            val uri = java.net.URI(text)
            uri.scheme?.lowercase() in setOf("http", "https") && !uri.host.isNullOrBlank()
        }.getOrDefault(false)
    }

    fun inputError(text: String, fileCount: Int, link: Boolean): String? {
        if (fileCount !in 0..128) return "一次最多选择 128 个文件。"
        if (fileCount == 0 && text.isBlank()) return "请输入消息或选择文件。"
        val bytes = text.toByteArray(Charsets.UTF_8).size
        return when {
            fileCount > 0 && bytes > 8192 -> "附件说明超过 8 KiB，请缩短后再试。"
            link && bytes > 8192 -> "链接超过 8 KiB，请改发文本。"
            bytes > 48 * 1024 -> "文本超过 48 KiB，请缩短或改发文件。"
            else -> null
        }
    }

    fun confirms(expected: String, found: Boolean, requestId: String, itemId: String, persisted: Boolean) =
        found && persisted && expected == requestId && itemId.isNotBlank()

    fun delivery(state: String, attachment: String?, count: Int, localFiles: Int?): Delivery = when (state) {
        "pending" -> Delivery.DRAFT
        "sending" -> Delivery.SENDING
        "received" -> if (count == 0) Delivery.RECORDED else when (attachment) {
            "complete" -> if (localFiles == null || count == localFiles) Delivery.SAVED else Delivery.INTERRUPTED
            "pending", "receiving" -> Delivery.RECEIVING
            "interrupted" -> Delivery.INTERRUPTED
            else -> Delivery.RECORDED
        }
        else -> Delivery.UNKNOWN
    }
}

/** Bounded, foreground-only receipt lookups. No loop over idle history. */
internal class ReceiptSchedule {
    private data class Check(val phase: Delivery, val count: Int, val due: Long)
    private val pending = mutableMapOf<String, Check>()
    private val delays = longArrayOf(1500, 3000, 6000, 12000, 20000, 30000, 45000, 60000)

    fun next(rows: List<Message>, now: Long, wallTime: Long = System.currentTimeMillis()): Pair<String, Long>? {
        val candidates = rows.filter { row ->
            !row.incoming && (row.status == Delivery.RECEIVING ||
                (wallTime - row.time in 0..120000L && (row.status == Delivery.UNKNOWN ||
                    (!row.peerRead && row.status in setOf(Delivery.RECORDED, Delivery.SAVED)))))
        }
        pending.keys.retainAll(candidates.map { it.id }.toSet())
        return candidates.mapNotNull { message ->
            val check = pending[message.id]?.takeIf { it.phase == message.status }
                ?: Check(message.status, 0, now + delays[0]).also { pending[message.id] = it }
            val limit = when (message.status) {
                Delivery.RECEIVING -> delays.size
                Delivery.UNKNOWN -> 3
                else -> 6
            }
            if (check.count < limit) message.id to check.due else null
        }.minByOrNull { it.second }
    }
    fun attempted(id: String, now: Long) {
        val current = pending[id] ?: return
        val count = current.count + 1
        pending[id] = current.copy(count = count, due = now + delays[count.coerceAtMost(delays.lastIndex)])
    }
    fun clear() = pending.clear()
}
