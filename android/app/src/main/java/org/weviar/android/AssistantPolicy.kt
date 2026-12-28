package org.weviar.android

internal data class AssistantComputer(
    val endpoint: String,
    val member: String,
    val incarnation: String,
    val name: String,
    val native: Boolean = true,
) {
    val key: String get() = "$endpoint/$member/$incarnation"
}

internal data class AssistantPending(
    val target: String,
    val session: String?,
    val text: String,
    val requestId: String,
    val firstSentAt: Long,
)

internal data class AssistantSessionRef(val id: String, val updated: Long)

internal const val ASSISTANT_PENDING_AUTO_RETRY_MS = 2 * 60 * 1000L

internal fun assistantPollInterval(state: String?): Long = when (state) {
    "Running", "WaitingModel", "WaitingTool", "Recovering" -> 1_500L
    else -> 6_000L
}

// A clock rollback is treated as expired: automatic retry must never fire from
// a negative age. Exactly two minutes is still inside the retry window.
internal fun assistantPendingCanAutoRetry(firstSentAt: Long, nowMs: Long): Boolean =
    nowMs >= firstSentAt && nowMs - firstSentAt <= ASSISTANT_PENDING_AUTO_RETRY_MS

// Keep the request_id while the same unsent message is retried so the desktop
// can deduplicate it. An unconfirmed pending message must be retried or
// abandoned before a different message may replace it.
internal fun assistantSendRequest(
    previous: AssistantPending?,
    target: String,
    session: String?,
    text: String,
    nowMs: Long,
    freshId: () -> String,
): AssistantPending? {
    if (previous != null && previous.target == target) {
        if (previous.session == session && previous.text == text) return previous
        return null
    }
    return AssistantPending(target, session, text, freshId(), nowMs)
}

// Only an explicit RPC answer is a definitive rejection. Timeouts and broken
// connections leave the request pending so it is retried with the same ID.
internal fun assistantSendDefinitive(code: String): Boolean = code in setOf(
    "invalid_request", "unsupported_protocol", "unsupported_capability", "permission_denied",
    "grant_revoked", "member_revoked", "payload_too_large", "not_found", "conflict", "request_conflict",
)

internal fun assistantNoticeKey(memberKey: String, noticeId: String): String = "$memberKey:$noticeId"

internal fun assistantNoticeIsNew(active: Map<String, String>, key: String): Boolean = key !in active

// Fresh first-page rows win by id, previously loaded older pages stay, and the
// merged list is ordered by the desktop's update version (newest first).
internal fun assistantMergeSessionOrder(
    existing: List<AssistantSessionRef>,
    fresh: List<AssistantSessionRef>,
): List<String> {
    val merged = LinkedHashMap<String, Long>()
    for (row in existing) merged[row.id] = row.updated
    for (row in fresh) merged[row.id] = row.updated
    return merged.entries
        .sortedWith(compareByDescending<Map.Entry<String, Long>> { it.value }.thenBy { it.key })
        .map { it.key }
}

internal fun assistantDevicesLabel(devices: List<String>): String =
    if (devices.isEmpty()) "未能识别设备，请看参数" else devices.joinToString("、")

internal fun assistantStateLabel(state: String): String = when (state) {
    "Running" -> "运行中"
    "WaitingModel" -> "等待模型"
    "WaitingTool" -> "执行操作"
    "WaitingUser" -> "等待确认"
    "Paused" -> "已暂停"
    "Completed" -> "已完成"
    "Cancelled" -> "已停止"
    "Failed" -> "失败"
    "Recovering" -> "恢复中"
    else -> state.ifBlank { "未知状态" }
}

/**
 * Human-readable single-operation approval parameters. Top-level strings stay
 * verbatim (including newlines); nested objects and arrays use indented JSON
 * without Android's `\/` escaping. Nothing is shortened.
 */
internal fun assistantFormatParams(params: Any?): String {
    val fields = params as? Map<*, *> ?: return assistantFormatParamValue(params)
    if (fields.isEmpty()) return "{}"
    return fields.entries.joinToString("\n\n") { (key, value) ->
        assistantFieldName(key?.toString().orEmpty()) + "\n" + assistantFormatParamValue(value)
    }
}

private fun assistantFieldName(value: String): String = buildString {
    for (ch in value) when (ch) {
        '\n' -> append("\\n")
        '\r' -> append("\\r")
        '\t' -> append("\\t")
        else -> if (ch.code < 0x20) append("\\u").append(ch.code.toString(16).padStart(4, '0')) else append(ch)
    }
}

private fun assistantFormatParamValue(value: Any?): String = when (value) {
    null -> "null"
    is String -> value
    is Map<*, *> -> assistantPrettyJson(value)
    is List<*> -> assistantPrettyJson(value)
    is Number, is Boolean -> value.toString()
    else -> value.toString()
}

private fun assistantPrettyJson(value: Any?, depth: Int = 0): String = when (value) {
    null -> "null"
    is String -> assistantJsonString(value)
    is Number, is Boolean -> value.toString()
    is Map<*, *> -> {
        if (value.isEmpty()) "{}"
        else {
            val pad = "  ".repeat(depth)
            val child = "  ".repeat(depth + 1)
            val body = value.entries.joinToString(",\n") { (key, item) ->
                "$child${assistantJsonString(key?.toString().orEmpty())}: ${assistantPrettyJson(item, depth + 1)}"
            }
            "{\n$body\n$pad}"
        }
    }
    is List<*> -> {
        if (value.isEmpty()) "[]"
        else {
            val pad = "  ".repeat(depth)
            val child = "  ".repeat(depth + 1)
            val body = value.joinToString(",\n") { item ->
                "$child${assistantPrettyJson(item, depth + 1)}"
            }
            "[\n$body\n$pad]"
        }
    }
    else -> assistantJsonString(value.toString())
}

private fun assistantJsonString(value: String): String = buildString {
    append('"')
    for (ch in value) when (ch) {
        '"' -> append("\\\"")
        '\\' -> append("\\\\")
        '\n' -> append("\\n")
        '\r' -> append("\\r")
        '\t' -> append("\\t")
        '\b' -> append("\\b")
        '\u000c' -> append("\\f")
        else -> if (ch.code < 0x20) append("\\u").append(ch.code.toString(16).padStart(4, '0')) else append(ch)
    }
    append('"')
}
