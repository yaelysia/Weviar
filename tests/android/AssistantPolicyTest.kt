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
    val sent = requireNotNull(first)
    check(assistantAckClearsDraft(sent, sent, sent.text))
    check(!assistantAckClearsDraft(sent, sent, "下一条草稿"))
    check(!assistantAckClearsDraft(sent, sent.copy(requestId = "new"), sent.text))
    check(!assistantAckClearsDraft(sent, null, sent.text))
    check(assistantSendDefinitive("permission_denied"))
    check(assistantSendDefinitive("member_revoked"))
    check(assistantSendDefinitive("conflict"))
    check(!assistantSendDefinitive("deadline_exceeded"))
    check(!assistantSendDefinitive("connection_closed"))
    check(!assistantSendDefinitive("internal"))

    val key = assistantNoticeKey("pc", "n1")
    check(assistantNoticeIsNew(emptyMap(), key))
    check(!assistantNoticeIsNew(mapOf(key to "shown"), key))
    check(!assistantNoticeIsNew(mapOf(key to "cleared"), key))
    check(!assistantNoticeHandled("approval", 101, 100, approvalGone = true, read = true))
    check(!assistantNoticeHandled("approval", 99, 100, approvalGone = false, read = true))
    check(assistantNoticeHandled("approval", 99, 100, approvalGone = true, read = false))
    check(!assistantNoticeHandled("message", 99, 100, approvalGone = true, read = false))
    check(assistantNoticeHandled("message", 99, 100, approvalGone = false, read = true))
    check(assistantNoticeIsNew(mapOf("pc:n0" to "shown"), key))

    val existing = listOf(AssistantSessionRef("a", 1), AssistantSessionRef("b", 2), AssistantSessionRef("old", 2))
    val fresh = listOf(AssistantSessionRef("a", 3), AssistantSessionRef("c", 4), AssistantSessionRef("a", 3))
    check(assistantMergeSessionOrder(existing, fresh) == listOf("c", "a", "b", "old"))
    check(assistantMergeSessionOrder(emptyList(), fresh) == listOf("c", "a"))
    check(assistantMergeSessionOrder(existing, emptyList()) == listOf("b", "old", "a"))
    check(assistantMergeSessionOrder(existing, fresh, firstPage = false, next = 2L) == listOf("c", "a", "b", "old"))
    val pageExisting = listOf(
        AssistantSessionRef("kept", 1),
        AssistantSessionRef("covered", 5),
        AssistantSessionRef("updated", 10),
        AssistantSessionRef("same", 5),
    )
    val pageFresh = listOf(
        AssistantSessionRef("updated", 12),
        AssistantSessionRef("new", 11),
        AssistantSessionRef("same", 7),
    )
    check(assistantMergeSessionOrder(pageExisting, pageFresh, firstPage = true, next = 5L) ==
        listOf("updated", "new", "same", "kept"))
    check(assistantMergeSessionOrder(pageExisting, pageFresh, firstPage = true, next = null) ==
        listOf("updated", "new", "same"))
    check(assistantMergeSessionOrder(existing, emptyList(), firstPage = true, next = null).isEmpty())

    check(assistantDevicesLabel(emptyList()) == "未能识别设备，请看参数")
    check(assistantDevicesLabel(listOf("电脑", "手机")) == "电脑、手机")
    check(assistantStateLabel("Running") == "运行中")
    check(assistantStateLabel("WaitingUser") == "等待确认")
    check(assistantSubtitleState("WaitingModel") == "正在思考")
    check(assistantSubtitleState("WaitingTool") == "正在操作")
    check(assistantSubtitleState("Completed") == "已完成")
    check(assistantSendBlocked("WaitingUser"))
    check(assistantSendBlocked("Paused"))
    check(!assistantSendBlocked("Running"))
    check(!assistantSendBlocked(null))
    check(assistantSendBlockedHint("WaitingUser") == "请先处理上面的待确认操作")
    check(assistantSendBlockedHint("Paused") == "当前任务已暂停，请先继续或停止")
    check(assistantSendBlockedHint("Completed") == "")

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

    val deferredNow = 100_000L
    check(assistantSelectDeferredNotices(emptyList(), deferredNow).isEmpty())
    val pendingApproval = AssistantDeferredNotice("approval-1", "approval", deferredNow - 60_000L)
    val recentCompleted = AssistantDeferredNotice("done-1", "completed", deferredNow - ASSISTANT_DEFERRED_RECENT_MS)
    val oldCompleted = AssistantDeferredNotice("done-2", "completed", deferredNow - ASSISTANT_DEFERRED_RECENT_MS - 1L)
    val withdrawn = AssistantDeferredNotice("done-3", "completed", deferredNow, withdrawn = true)
    val withdrawnApproval = AssistantDeferredNotice("approval-3", "approval", deferredNow, withdrawn = true)
    val handledApproval = AssistantDeferredNotice("approval-2", "approval", deferredNow, handled = true)
    val picked = assistantSelectDeferredNotices(
        listOf(pendingApproval, recentCompleted, oldCompleted, withdrawn, withdrawnApproval, handledApproval),
        deferredNow,
    )
    check(picked.map { it.key } == listOf("approval-1", "done-1"))

    check(assistantMarkdown("") == AssistantMarkdown("", emptyList()))
    val unmatched = "**未闭合 `代码"
    check(assistantMarkdown(unmatched) == AssistantMarkdown(unmatched, emptyList()))
    val markdown = assistantMarkdown("# 标题\n- 第一项 **重点** 和 `code`\n```\n**原样**\n```")
    check(markdown.text == "标题\n• 第一项 重点 和 code\n**原样**")
    fun styled(result: AssistantMarkdown, style: AssistantMarkdownStyle): List<String> =
        result.spans.filter { it.style == style }.map { result.text.substring(it.start, it.end) }
    check(styled(markdown, AssistantMarkdownStyle.Heading) == listOf("标题"))
    check(styled(markdown, AssistantMarkdownStyle.Bold) == listOf("重点"))
    check(styled(markdown, AssistantMarkdownStyle.InlineCode) == listOf("code"))
    check(styled(markdown, AssistantMarkdownStyle.CodeBlock) == listOf("**原样**"))
    val literal = "<b>不是粗体</b> [链接](https://example.test)"
    check(assistantMarkdown(literal) == AssistantMarkdown(literal, emptyList()))
    val longReply = buildString { repeat(2_000) { append("**粗体** `code` ") } }
    val parsedLong = assistantMarkdown(longReply)
    check(parsedLong.spans.count { it.style == AssistantMarkdownStyle.Bold } == 2_000)
    check(parsedLong.spans.count { it.style == AssistantMarkdownStyle.InlineCode } == 2_000)
    check(parsedLong.spans.all { it.start >= 0 && it.start < it.end && it.end <= parsedLong.text.length })
    println("AssistantPolicy OK")
}
