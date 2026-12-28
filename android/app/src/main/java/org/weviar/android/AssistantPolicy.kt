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

// A late receipt belongs to the exact pending send, never to the editor's next draft.
internal fun assistantAckClearsDraft(sent: AssistantPending, current: AssistantPending?, draft: String): Boolean =
    sent == current && draft == sent.text

internal const val ASSISTANT_PENDING_AUTO_RETRY_MS = 2 * 60 * 1000L
internal const val ASSISTANT_DEFERRED_LIMIT = 20
internal const val ASSISTANT_DEFERRED_RECENT_MS = 5_000L

internal data class AssistantDeferredNotice(
    val key: String,
    val kind: String,
    val receivedAt: Long,
    val handled: Boolean = false,
    val withdrawn: Boolean = false,
)

/** Pick suppressed notices that must still be shown when the page really leaves. */
internal fun assistantSelectDeferredNotices(
    notices: List<AssistantDeferredNotice>,
    nowMs: Long,
    recentMs: Long = ASSISTANT_DEFERRED_RECENT_MS,
): List<AssistantDeferredNotice> = notices.filter { notice ->
    if (notice.withdrawn) return@filter false
    if (notice.kind == "approval") !notice.handled
    else nowMs >= notice.receivedAt && nowMs - notice.receivedAt <= recentMs
}

internal enum class AssistantMarkdownStyle { Bold, InlineCode, CodeBlock, Heading }

internal data class AssistantMarkdownSpan(val start: Int, val end: Int, val style: AssistantMarkdownStyle)

internal data class AssistantMarkdown(val text: String, val spans: List<AssistantMarkdownSpan>)

/**
 * Small Markdown subset for assistant replies: bold, inline code, fenced code
 * blocks, ATX headings and unordered list bullets. Links and HTML stay literal.
 * Output text removes only the handled markers; spans index into that text.
 */
internal fun assistantMarkdown(raw: String): AssistantMarkdown {
    if (raw.isEmpty()) return AssistantMarkdown("", emptyList())
    return try {
        parseAssistantMarkdown(raw)
    } catch (_: Exception) {
        AssistantMarkdown(raw, emptyList())
    }
}

private fun parseAssistantMarkdown(raw: String): AssistantMarkdown {
    val out = StringBuilder(raw.length)
    val spans = mutableListOf<AssistantMarkdownSpan>()
    val lines = raw.split('\n')
    var index = 0
    var wroteLine = false
    fun nextLine() {
        if (wroteLine) out.append('\n')
        wroteLine = true
    }
    while (index < lines.size) {
        val line = lines[index]
        val trimmed = line.trimStart()
        if (trimmed.startsWith("```")) {
            var close = index + 1
            while (close < lines.size && !lines[close].trimStart().startsWith("```")) close++
            if (close < lines.size) {
                nextLine()
                val start = out.length
                for (offset in index + 1 until close) {
                    if (offset > index + 1) out.append('\n')
                    out.append(lines[offset])
                }
                if (out.length > start) {
                    spans.add(AssistantMarkdownSpan(start, out.length, AssistantMarkdownStyle.CodeBlock))
                }
                index = close + 1
                continue
            }
        }
        nextLine()
        val indent = line.length - trimmed.length
        val hashes = trimmed.takeWhile { it == '#' }.length
        if (hashes in 1..6 && trimmed.getOrNull(hashes) == ' ') {
            val content = line.substring(indent + hashes + 1)
            val start = out.length
            parseInlineMarkdown(content, out, spans, allowBold = true)
            if (out.length > start) {
                spans.add(AssistantMarkdownSpan(start, out.length, AssistantMarkdownStyle.Heading))
            }
        } else if (trimmed.length >= 2 &&
            (trimmed[0] == '-' || trimmed[0] == '*' || trimmed[0] == '+') && trimmed[1] == ' ') {
            out.append(line, 0, indent)
            out.append("• ")
            parseInlineMarkdown(trimmed.substring(2), out, spans, allowBold = true)
        } else {
            parseInlineMarkdown(line, out, spans, allowBold = true)
        }
        index++
    }
    return AssistantMarkdown(out.toString(), spans)
}

private fun parseInlineMarkdown(
    source: String,
    out: StringBuilder,
    spans: MutableList<AssistantMarkdownSpan>,
    allowBold: Boolean,
) {
    var index = 0
    while (index < source.length) {
        val ch = source[index]
        if (ch == '`') {
            val close = source.indexOf('`', index + 1)
            if (close > index + 1) {
                val start = out.length
                out.append(source, index + 1, close)
                if (out.length > start) {
                    spans.add(AssistantMarkdownSpan(start, out.length, AssistantMarkdownStyle.InlineCode))
                }
                index = close + 1
                continue
            }
            out.append(ch)
            index++
            continue
        }
        if (allowBold && ch == '*' && index + 1 < source.length && source[index + 1] == '*') {
            val close = findBoldClose(source, index + 2)
            if (close >= index + 3) {
                val start = out.length
                parseInlineMarkdown(source.substring(index + 2, close), out, spans, allowBold = false)
                if (out.length > start) {
                    spans.add(AssistantMarkdownSpan(start, out.length, AssistantMarkdownStyle.Bold))
                }
                index = close + 2
                continue
            }
            out.append("**")
            index += 2
            continue
        }
        out.append(ch)
        index++
    }
}

private fun findBoldClose(source: String, from: Int): Int {
    var index = from
    while (index + 1 < source.length) {
        if (source[index] == '`') {
            val close = source.indexOf('`', index + 1)
            if (close > index + 1) {
                index = close + 1
                continue
            }
        }
        if (source[index] == '*' && source[index + 1] == '*') return index
        index++
    }
    return -1
}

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

internal fun assistantNoticeHandled(kind: String, shownAt: Long, started: Long, approvalGone: Boolean, read: Boolean): Boolean =
    shownAt <= started && (if (kind == "approval") approvalGone else read)

// Fresh first-page rows win by id, previously loaded older pages stay, and the
// merged list is ordered by the desktop's update version (newest first). A
// first page covers versions >= next (or everything when next is null), so
// existing rows in that range that are absent from fresh are removed.
internal fun assistantMergeSessionOrder(
    existing: List<AssistantSessionRef>,
    fresh: List<AssistantSessionRef>,
    firstPage: Boolean = false,
    next: Long? = null,
): List<String> {
    val merged = LinkedHashMap<String, Long>()
    when {
        !firstPage -> for (row in existing) merged[row.id] = row.updated
        next == null -> Unit
        else -> for (row in existing) {
            if (row.updated < next) merged[row.id] = row.updated
        }
    }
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

internal fun assistantSubtitleState(state: String?): String = when (state) {
    "WaitingModel" -> "正在思考"
    "WaitingTool" -> "正在操作"
    else -> assistantStateLabel(state.orEmpty())
}

// Sending a new turn would be rejected while an approval or paused turn is
// still waiting for a decision; disable the send button instead of showing
// the desktop's internal error text.
internal fun assistantSendBlocked(state: String?): Boolean =
    state == "WaitingUser" || state == "Paused"

internal fun assistantSendBlockedHint(state: String?): String = when (state) {
    "WaitingUser" -> "请先处理上面的待确认操作"
    "Paused" -> "当前任务已暂停，请先继续或停止"
    else -> ""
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
