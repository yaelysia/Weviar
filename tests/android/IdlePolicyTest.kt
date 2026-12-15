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
    println("IdlePolicy OK")
}
