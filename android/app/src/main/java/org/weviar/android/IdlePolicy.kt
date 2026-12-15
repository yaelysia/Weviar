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
