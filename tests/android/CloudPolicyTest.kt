package org.weviar.android

fun main() {
    check(cloudSpace(null, false, null, null) == "服务商没有提供剩余容量")
    check(cloudSpace(GIB, true, 2 * GIB, GIB) == "约剩 1 GB，共 2 GB，已用 1 GB")
    check(cloudSpace(0, false, GIB, null) == "剩 0 B，共 1 GB")

    // A limit of zero blocks the direction, so it is always at its limit.
    check(quotaNear(0, 0) && quotaNear(90, 100) && !quotaNear(89, 100) && !quotaNear(Long.MAX_VALUE, null))
    check(quotaText(MIB, null, null) == "1 MB，不限" && quotaText(MIB, GIB, 5 * MIB) == "剩 5 MB，已用 1 MB")
    check(quotaText(3 * GIB, GIB, null).startsWith("剩 0 B"))

    // Only an empty field means no limit. Anything unreadable is refused.
    check(limitInput(" ", GIB, 0).let { it.usable && it.bytes == null })
    check(limitInput("0", GIB, 0).bytes == 0L && limitInput("1.5", GIB, 0).bytes == GIB + GIB / 2)
    check(listOf("abc", "-1", "NaN", "1e30", "1 GB").none { limitInput(it, GIB, 0).usable })
    check(!limitInput("0", MIB, 1).usable && limitInput("0.5", MIB, 1).bytes == MIB / 2)
    // Saving an untouched form keeps the exact bytes.
    for (bytes in listOf(0L, 1L, 123_456_789L, 5 * GIB, 9_007_199_254_740_991L)) check(limitInput(limitField(bytes, GIB), GIB, 0).bytes == bytes)
    check(limitField(null, GIB) == "" && limitField(5 * GIB, GIB) == "5" && limitField(100 * GIB, GIB) == "100")

    check(listOf("UTC+00:00", "UTC+08:00", "UTC+05:45", "UTC-12:00", "UTC+14:00").all(::cloudZoneUsable))
    check(listOf("", "UTC+8", "UTC+14:30", "UTC-13:00", "UTC+05:60", "GMT+08:00").none(::cloudZoneUsable))
    check(cloudTimeUsable("00:00") && cloudTimeUsable("23:59") && !cloudTimeUsable("24:00") && !cloudTimeUsable("8:30"))
    check(isoMillis("1970-01-01T09:00:01.500000000+09:00") == 1_500L && isoMillis("1970-01-01T00:00:01Z") == 1_000L)
    check(isoMillis("") == 0L && isoMillis("昨天") == 0L)
    println("Android cloud policy passed")
}
