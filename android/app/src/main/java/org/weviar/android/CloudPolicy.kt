package org.weviar.android

/** Pure rules of the cloud drive page. No Android or JSON types, so they run on a plain JVM. */

internal const val GIB = 1L shl 30
internal const val MIB = 1L shl 20
/** Whole bytes stay exact in JSON up to here. */
private const val EXACT = 9_007_199_254_740_991L

/** What the provider reports. Missing numbers are said to be missing, not shown as zero. */
internal fun cloudSpace(free: Long?, estimated: Boolean, total: Long?, used: Long?): String = listOfNotNull(
    if (free == null) "服务商没有提供剩余容量" else (if (estimated) "约剩 " else "剩 ") + byteSize(free),
    total?.let { "共 ${byteSize(it)}" }, used?.let { "已用 ${byteSize(it)}" }).joinToString("，")

/** The same limit as the desktop page. A limit of zero blocks the direction. */
internal fun quotaNear(used: Long, limit: Long?): Boolean = limit != null && (limit == 0L || used.toDouble() / limit >= .9)

internal fun quotaText(used: Long, limit: Long?, remaining: Long?): String =
    if (limit == null) "${byteSize(used)}，不限" else "剩 ${byteSize(remaining ?: (limit - used).coerceAtLeast(0))}，已用 ${byteSize(used)}"

/** Null means no limit. Text that is no usable number is refused, never taken as "no limit". */
internal class LimitInput(val usable: Boolean, val bytes: Long?)

internal fun limitInput(text: String, unit: Long, minimum: Long): LimitInput {
    val value = text.trim()
    if (value.isEmpty()) return LimitInput(true, null)
    val number = value.toBigDecimalOrNull() ?: return LimitInput(false, null)
    val bytes = number.multiply(unit.toBigDecimal()).setScale(0, java.math.RoundingMode.HALF_UP)
    if (bytes < minimum.toBigDecimal() || bytes > EXACT.toBigDecimal()) return LimitInput(false, null)
    return LimitInput(true, bytes.toLong())
}

/** Shows a saved limit in the unit it is edited in without changing it when nothing is typed. */
internal fun limitField(bytes: Long?, unit: Long): String =
    bytes?.toBigDecimal()?.divide(unit.toBigDecimal())?.stripTrailingZeros()?.toPlainString().orEmpty()

private val zoneShape = Regex("""UTC([+-])(\d{2}):([0-5]\d)""")
private val timeShape = Regex("""([01]\d|2[0-3]):[0-5]\d""")

internal fun cloudZoneUsable(value: String): Boolean {
    val (sign, hour, minute) = zoneShape.matchEntire(value)?.destructured ?: return false
    val offset = (hour.toInt() * 60 + minute.toInt()) * if (sign == "-") -1 else 1
    return offset in -720..840
}

internal fun cloudTimeUsable(value: String): Boolean = timeShape.matches(value)

/** Storage listings carry times as ISO text. Zero when there is none. */
internal fun isoMillis(value: String): Long =
    runCatching { java.time.OffsetDateTime.parse(value).toInstant().toEpochMilli() }.getOrDefault(0)
