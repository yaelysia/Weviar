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
)

internal fun assistantPollInterval(state: String?): Long = when (state) {
    "Running", "WaitingModel", "WaitingTool", "Recovering" -> 1_500L
    else -> 6_000L
}

// Keep the request_id while the same unsent message is retried so the desktop
// can deduplicate it; editing the text, target or session needs a new identity.
internal fun assistantSendRequest(
    previous: AssistantPending?,
    target: String,
    session: String?,
    text: String,
    freshId: () -> String,
): AssistantPending {
    if (previous != null && previous.target == target && previous.session == session && previous.text == text) {
        return previous
    }
    return AssistantPending(target, session, text, freshId())
}

// Only an explicit RPC answer is a definitive rejection. Timeouts and broken
// connections leave the request pending so it is retried with the same ID.
internal fun assistantSendDefinitive(code: String): Boolean = code in setOf(
    "invalid_request", "unsupported_protocol", "unsupported_capability", "permission_denied",
    "grant_revoked", "member_revoked", "payload_too_large", "not_found", "conflict", "request_conflict",
)

internal fun assistantNoticeKey(memberKey: String, noticeId: String): String = "$memberKey:$noticeId"

internal fun assistantNoticeIsNew(active: Map<String, String>, key: String): Boolean = key !in active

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
