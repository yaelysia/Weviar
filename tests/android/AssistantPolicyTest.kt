package org.weviar.android

fun main() {
    check(assistantPollInterval("Running") == 1_500L)
    check(assistantPollInterval("WaitingModel") == 1_500L)
    check(assistantPollInterval("WaitingTool") == 1_500L)
    check(assistantPollInterval("Recovering") == 1_500L)
    check(assistantPollInterval("Completed") == 6_000L)
    check(assistantPollInterval("Paused") == 6_000L)
    check(assistantPollInterval(null) == 6_000L)

    check(assistantPendingCanAutoRetry(1_000L, 1_000L))
    check(assistantPendingCanAutoRetry(1_000L, 1_000L + ASSISTANT_PENDING_AUTO_RETRY_MS))
    check(!assistantPendingCanAutoRetry(1_000L, 1_001L + ASSISTANT_PENDING_AUTO_RETRY_MS))
    check(!assistantPendingCanAutoRetry(1_000L, 999L))
    check(!assistantPendingCanAutoRetry(1_000L, 0L))

    val first = assistantSendRequest(null, "pc", "s1", "你好", 1_000L) { "id-1" }
    check(first != null && first.requestId == "id-1" && first.target == "pc" && first.session == "s1" && first.firstSentAt == 1_000L)
    val same = assistantSendRequest(first, "pc", "s1", "你好", 9_000L) { "id-2" }
    check(same == first)
    check(assistantSendRequest(first, "pc", "s1", "改过", 9_000L) { "id-3" } == null)
    check(assistantSendRequest(first, "pc", null, "你好", 9_000L) { "id-4" } == null)
    check(assistantSendRequest(first, "other", "s1", "你好", 9_000L) { "id-5" }?.requestId == "id-5")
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

    val existing = listOf(AssistantSessionRef("a", 1), AssistantSessionRef("b", 2), AssistantSessionRef("old", 2))
    val fresh = listOf(AssistantSessionRef("a", 3), AssistantSessionRef("c", 4), AssistantSessionRef("a", 3))
    check(assistantMergeSessionOrder(existing, fresh) == listOf("c", "a", "b", "old"))
    check(assistantMergeSessionOrder(emptyList(), fresh) == listOf("c", "a"))
    check(assistantMergeSessionOrder(existing, emptyList()) == listOf("b", "old", "a"))

    check(assistantDevicesLabel(emptyList()) == "未能识别设备，请看参数")
    check(assistantDevicesLabel(listOf("电脑", "手机")) == "电脑、手机")
    check(assistantStateLabel("Running") == "运行中")
    check(assistantStateLabel("WaitingUser") == "等待确认")

    check(assistantFormatParams(mapOf("path" to "/sdcard/a/b.txt")) == "path\n/sdcard/a/b.txt")
    check(assistantFormatParams(mapOf("command" to "echo one\necho two")) == "command\necho one\necho two")
    val nested = assistantFormatParams(mapOf(
        "request" to linkedMapOf("path" to "/a/b", "ok" to true, "count" to 2),
    ))
    check(nested == "request\n{\n  \"path\": \"/a/b\",\n  \"ok\": true,\n  \"count\": 2\n}")
    check(!nested.contains("\\/"))
    val nestedArray = assistantFormatParams(mapOf("items" to listOf("/a/b", linkedMapOf("path" to "/c/d"))))
    check(nestedArray.contains("  \"/a/b\","))
    check(nestedArray.contains("    \"path\": \"/c/d\""))
    check(!nestedArray.contains("\\/"))
    check(assistantFormatParams(emptyMap<String, Any?>()) == "{}")
    check(assistantFormatParams(linkedMapOf("empty" to emptyMap<String, Any?>())) == "empty\n{}")
    check(assistantFormatParams("hello\n/world") == "hello\n/world")
    check(assistantFormatParams(42) == "42")
    check(assistantFormatParams(listOf("/a/b", 1, true)) == "[\n  \"/a/b\",\n  1,\n  true\n]")
    check(assistantFormatParams(mapOf("a\nb" to "x")) == "a\\nb\nx")
    val long = "x".repeat(5_000)
    check(assistantFormatParams(mapOf("text" to long)) == "text\n$long")
    println("AssistantPolicy OK")
}
