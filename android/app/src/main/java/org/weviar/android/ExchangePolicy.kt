package org.weviar.android

internal enum class Delivery { DRAFT, SENDING, UNKNOWN, RECORDED, RECEIVING, SAVED, INTERRUPTED }

/** A successful query can carry an explicit miss. Never treat a transfer
 * receipt as a read receipt, or an acknowledged file reference as a local file. */
internal object ExchangePolicy {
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
