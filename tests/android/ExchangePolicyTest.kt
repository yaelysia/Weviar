package org.weviar.android

// JVM checks using the same policy as StorageStore and ExchangeRepository.
fun main() {
    check(!ExchangePolicy.confirms("a", false, "a", "id", true))
    check(!ExchangePolicy.confirms("a", true, "b", "id", true))
    check(!ExchangePolicy.confirms("a", true, "a", "", true))
    check(!ExchangePolicy.confirms("a", true, "a", "id", false))
    check(ExchangePolicy.confirms("a", true, "a", "id", true))
    check(ExchangePolicy.delivery("unknown", "complete", 1, null) == Delivery.UNKNOWN)
    check(ExchangePolicy.delivery("received", null, 2, null) == Delivery.RECORDED)
    check(ExchangePolicy.delivery("received", "pending", 2, null) == Delivery.RECEIVING)
    check(ExchangePolicy.delivery("received", "complete", 2, 1) == Delivery.INTERRUPTED)
    check(ExchangePolicy.delivery("received", "complete", 2, 2) == Delivery.SAVED)
    check(ExchangePolicy.delivery("received", "complete", 2, null) == Delivery.SAVED)
    check(ExchangePolicy.delivery("received", "complete", 0, null) == Delivery.RECORDED)
    println("ExchangePolicy OK")
}
