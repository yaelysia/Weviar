package org.weviar.android

fun main() {
    check(canRecheckNetwork(false, false, null, null))
    check(canRecheckNetwork(true, true, null, null))
    check(!canRecheckNetwork(true, false, false, false))
    check(!canRecheckNetwork(true, true, true, false))
    check(!canRecheckNetwork(true, true, false, true))

    val subscriptions = mutableListOf<Boolean>()
    val demand = ControlEventDemand { subscriptions.add(it) }
    demand.stop(reconnected = true)
    demand.stop()
    check(subscriptions == listOf(false))
    val screenshot = Any()
    val input = Any()
    demand.begin(screenshot)
    demand.begin(input)
    demand.finish(input)
    check(subscriptions == listOf(false, true))
    demand.stop()
    val next = Any()
    demand.begin(next)
    demand.finish(screenshot) // old callback after stop and a new session
    check(subscriptions == listOf(false, true, false, true))
    demand.finish(next)
    demand.finish(next)
    check(subscriptions == listOf(false, true, false, true, false))
    val retries = TransferPollSchedule()
    retries.failed("a", "connection_closed", 100)
    check(retries.due("a") == 5100L && retries.due("b") == 0L)
    retries.failed("a", "deadline_exceeded", 5100)
    check(retries.due("a") == 15100L)
    retries.failed("b", "permission_denied", 6000)
    retries.reconnected()
    check(retries.due("a") == 0L && retries.due("b") == Long.MAX_VALUE)
    repeat(10) { retries.failed("a", "connection_closed", 0L) }
    check(retries.due("a") == 60_000L)
    retries.clear("a")
    check(retries.due("a") == 0L)
    retries.reset()
    check(retries.due("b") == 0L)
    println("IdlePolicy OK")
}
