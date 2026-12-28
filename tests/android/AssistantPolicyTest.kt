package org.weviar.android

fun main() {
    check(assistantPollInterval("Running") == 1_500L)
    check(assistantPollInterval("WaitingModel") == 1_500L)
    check(assistantPollInterval("WaitingTool") == 1_500L)
    check(assistantPollInterval("Recovering") == 1_500L)
    check(assistantPollInterval("Completed") == 6_000L)
    check(assistantPollInterval("Paused") == 6_000L)
    check(assistantPollInterval(null) == 6_000L)

    val first = assistantSendRequest(null, "pc", "s1", "你好") { "id-1" }
    check(first.requestId == "id-1" && first.target == "pc" && first.session == "s1")
    val retried = assistantSendRequest(first, "pc", "s1", "你好") { "id-2" }
    check(retried.requestId == "id-1")
    check(assistantSendRequest(first, "pc", "s1", "改过") { "id-3" }.requestId == "id-3")
    check(assistantSendRequest(first, "pc", null, "你好") { "id-4" }.requestId == "id-4")
    check(assistantSendRequest(first, "other", "s1", "你好") { "id-5" }.requestId == "id-5")
    check(assistantSendDefinitive("permission_denied"))
    check(assistantSendDefinitive("member_revoked"))
    check(assistantSendDefinitive("conflict"))
    check(!assistantSendDefinitive("deadline_exceeded"))
    check(!assistantSendDefinitive("connection_closed"))
    check(!assistantSendDefinitive("internal"))

    val key = assistantNoticeKey("pc", "n1")
    check(assistantNoticeIsNew(emptyMap(), key))
    check(!assistantNoticeIsNew(mapOf(key to "shown"), key))
    check(assistantNoticeIsNew(mapOf("pc:n0" to "shown"), key))

    check(assistantDevicesLabel(emptyList()) == "未能识别设备，请看参数")
    check(assistantDevicesLabel(listOf("电脑", "手机")) == "电脑、手机")
    check(assistantStateLabel("Running") == "运行中")
    check(assistantStateLabel("WaitingUser") == "等待确认")
    println("AssistantPolicy OK")
}
