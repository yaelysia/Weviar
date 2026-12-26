package org.weviar.android

// Missing telemetry and an unvalidated LAN are not proof that the route is unusable.
internal fun canRecheckNetwork(monitored: Boolean, available: Boolean, blocked: Boolean?, suspended: Boolean?) =
    !monitored || (available && blocked != true && suspended != true)

// Main thread only. A late screenshot callback must not release a newer operation.
internal class ControlEventDemand(private val subscribe: (Boolean) -> Unit) {
    private val requests = mutableSetOf<Any>()

    fun begin(token: Any) {
        if (requests.add(token) && requests.size == 1) subscribe(true)
    }

    fun finish(token: Any) {
        if (requests.remove(token) && requests.isEmpty()) subscribe(false)
    }

    fun stop(reconnected: Boolean = false) {
        if (requests.isEmpty() && !reconnected) return
        requests.clear()
        subscribe(false)
    }
}

// Only idempotent task lookups are scheduled. A definitive rejection waits
// for a manual refresh, while transient failures back off independently.
internal class TransferPollSchedule {
    private data class Retry(val delay: Long, val due: Long)
    private val failures = mutableMapOf<String, Retry>()

    fun failed(id: String, code: String, now: Long) {
        val transient = code in setOf("connection_closed", "deadline_exceeded", "capability_unavailable", "result_unknown", "internal")
        val delay = ((failures[id]?.delay ?: 2500L) * 2).coerceAtMost(60_000)
        failures[id] = Retry(delay, if (transient) now + delay else Long.MAX_VALUE)
    }

    fun due(id: String) = failures[id]?.due ?: 0L
    fun nextDeadline(ids: List<String>, now: Long, scheduled: Long): Long {
        val earliest = ids.minOfOrNull { due(it) } ?: return Long.MAX_VALUE
        if (earliest == Long.MAX_VALUE) return Long.MAX_VALUE
        // Unrelated storage updates must not keep deferring the same query.
        return minOf(scheduled, maxOf(now + 5_000L, earliest))
    }
    fun clear(id: String) { failures.remove(id) }
    fun reset() = failures.clear()
    fun reconnected() { failures.entries.removeAll { it.value.due != Long.MAX_VALUE } }
}
