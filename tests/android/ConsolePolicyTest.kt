package org.weviar.android

private fun device(id: String, vararg caps: String, local: Boolean = false, connection: String = "c", state: String = "online", platform: String = "linux") =
    ConsoleDevice(id, id, platform, local, if (local) "" else connection, state, caps.toSet(), "m", "i", "me")

private fun session(id: String, time: Long, provider: String = "codex", managed: Boolean = false, path: String = "/a", project: String = "/a") =
    AgentSession("pc", provider, id, "标题 $id", path, time, managed = managed, project = "p", projectPath = project)

fun main() {
    val original = device("entry", local = true)
    check(original.sameOwner(original.copy(local = false, connection = "new")))
    check(!original.sameOwner(null) && !original.sameOwner(device("another", local = true)))
    check(!original.sameOwner(original.copy(incarnation = "rejoined")))
    check(!original.sameOwner(original.copy(account = "other")))

    // A reconnect may reuse the page. A different generation, OS user or provider profile cannot.
    check(original.sessionOwner("codex") == original.copy(connection = "new").sessionOwner("codex"))
    check(original.sessionOwner("codex") != original.copy(incarnation = "again").sessionOwner("codex"))
    check(original.sessionOwner("codex") != original.copy(account = "other").sessionOwner("codex"))
    check(original.sessionOwner("codex") != original.copy(sessionScope = "new-profile").sessionOwner("codex"))
    check(original.sessionOwner("claude") == original.copy(sessionScope = "new-profile").sessionOwner("claude"))
    check(showsReceipt(listOf(AgentMessage("assistant", "完成")), "完成"))
    check(!showsReceipt(listOf(AgentMessage("user", "完成")), "完成"))
    check(!showsReceipt(listOf(AgentMessage("assistant", "尚在处理")), "完成"))
    check(consoleRetry("agent.session.read", "connection_closed", "unknown"))
    val away = device("cached", "agent.codex.history.v1", state = "offline")
    check(agentSources(away).isEmpty() && agentSources(away, previews = true).isNotEmpty())
    check(agentSources(away.copy(state = "unpaired"), previews = true).isEmpty())

    // Stop while two calls have not replied. Reopening starts two more immediately.
    val reads = SessionReadQueue()
    val active = mutableListOf<() -> Unit>()
    val order = mutableListOf<String>()
    fun request(name: String, urgent: Boolean = false) = reads.enqueue(urgent) {
        order.add(name)
        active.add(it)
    }
    repeat(3) { request("old") }
    reads.clear()
    repeat(2) { request("new") }
    request("scan")
    request("search", true)
    active[0]()
    check(order == listOf("old", "old", "new", "new"))
    active[2]()
    active[2]()
    check(order.last() == "search")
    active[3]()
    check(order.last() == "scan")

    // Which kind of computer answered.
    check(consoleState("") == ConsoleState.Ready)
    check(consoleState("permission_denied") == ConsoleState.Denied)
    check(consoleState("invalid_request") == ConsoleState.Outdated)
    check(consoleState("unsupported_capability") == ConsoleState.Outdated)
    check(consoleState("deadline_exceeded") == ConsoleState.Offline)
    check(consoleState("internal") == ConsoleState.Failed)
    check(consoleStateText(ConsoleState.Denied, "HY").contains("直接操作设备"))
    check(ConsoleState.entries.all { consoleStateText(it, "HY").isNotBlank() && consoleStateShort(it).isNotBlank() })
    check(!consoleWriteUnknown("", ""))
    check(!consoleWriteUnknown("internal", "not_started"))
    check(consoleWriteUnknown("result_unknown", "unknown"))
    check(consoleWriteUnknown("connection_closed", ""))

    val write = "terminal.command.run"
    check(consoleRetry(write, "connection_closed", "not_started") && !consoleRetry(write, "connection_closed", "unknown"))
    check(!consoleRetry(write, "connection_closed", "") && !consoleRetry(write, "permission_denied", "not_started") && !consoleRetry(write, "", ""))
    // Reading twice changes nothing, whatever happened to the first request.
    check(consoleRetry("project.workspace.list", "connection_closed", "unknown") && consoleRetry("agent.claude.live", "connection_closed", ""))
    check(!consoleRetry("project.workspace.list", "deadline_exceeded", "unknown") && !consoleRetry("agent.claude.send", "connection_closed", "unknown"))

    // Attachments follow the limits of the console on the computer.
    val exact = ByteArray(AGENT_FILES_LIMIT) { it.toByte() }
    val shortReads = object : java.io.ByteArrayInputStream(exact) {
        override fun read(b: ByteArray, off: Int, len: Int) = super.read(b, off, minOf(len, 377))
    }
    check(shortReads.readAgentFile("photo").contentEquals(exact))
    val excess = ByteArray(AGENT_FILES_LIMIT + 40).inputStream()
    check(runCatching { excess.readAgentFile("large") }.exceptionOrNull() is IllegalStateException)
    check(excess.available() == 39)
    val photo = "image/jpeg" to 300_000
    check(agentFilesProblem(List(6) { photo }, false).isEmpty() && agentFilesProblem(emptyList(), true).isEmpty())
    check(agentFilesProblem(listOf("application/pdf" to 10), false).startsWith("Codex") && agentFilesProblem(listOf("application/pdf" to 10), true).isEmpty())
    check(agentFilesProblem(List(9) { "image/png" to 1 }, true).contains("8 个") && agentFilesProblem(List(8) { photo }, true).contains("2 MB"))
    check(agentFilesProblem(listOf("image/png" to AGENT_FILES_LIMIT), false).isEmpty() && agentFilesProblem(listOf("image/gif" to 1), false).isNotEmpty())
    check(fitPicture(4000, 3000, 1568) == (1568 to 1176) && fitPicture(1080, 2376, 1568) == (712 to 1568))
    check(fitPicture(800, 600, 1568) == (800 to 600) && fitPicture(20_000, 3, 1568) == (1568 to 1))

    // Device colours stay with their device.
    val first = consoleThreads(emptyMap(), listOf("b", "a", ""))
    check(first == mapOf("a" to 0, "b" to 1))
    check(consoleThreads(first, listOf("0", "a", "b")) == mapOf("a" to 0, "b" to 1, "0" to 2))
    check(consoleThreads(mapOf("b" to 1), listOf("a", "b"))["a"] == 0)
    val many = consoleThreads(emptyMap(), (10..19).map { "d$it" })
    check(many.size == 10 && many.values.all { it in 0..7 } && many.values.take(8).toSet().size == 8)

    check(consoleWhen(0, 10) == "" && consoleWhen(1_000, 2_000) == "刚刚")
    check(consoleWhen(1, 5 * 60_000L) == "4 分钟前" && consoleWhen(1, 3 * 3_600_000L + 1) == "3 小时前")
    check(consoleUntil(90 * 60_000L, 1) == "1 小时后" && consoleUntil(5, 10) == "即将")
    check(folderName("/home/me/demo/") == "demo" && folderName("C:\\code\\demo") == "demo" && folderName("/") == "/")

    // What a device can do.
    val pc = device("pc", "agent.codex.history.v1", "agent.codex.owned.v1", "agent.claude-code.console", "agent.codex.delegate", "terminal.background.v1")
    check(agentSources(pc) == listOf("codex" to false, "claude" to false))
    check(agentSources(device("old", "agent.codex.owned.v1")) == listOf("codex" to true))
    check(agentSources(pc.copy(state = "offline")).isEmpty() && agentSources(pc.copy(connection = "")).isEmpty())
    check(agentSources(pc.copy(platform = "android")).isEmpty())
    check(pc.copy(local = true, connection = "", state = "local").online)
    check(canStartAgent(pc, "codex") && canStartAgent(pc, "claude"))
    check(!canStartAgent(device("x", "agent.codex.delegate"), "codex") && !canStartAgent(pc.copy(state = "offline"), "claude"))

    // One state for the list, the title and the filters.
    val idle = session("1", 10)
    check(sessionState(idle) == null)
    check(sessionState(idle.copy(phase = "waiting_input"))!!.waiting)
    check(sessionState(idle.copy(phase = "working"))!!.busy)
    check(sessionState(idle.copy(phase = "completed", task = AgentTask("t", "waiting_input")))!!.waiting)
    check(sessionState(idle.copy(task = AgentTask("t", "error"))) == null)
    check(sessionState(idle.copy(id = "", task = AgentTask("t", "error")))!!.label == "失败")
    check(idle.key == "pc/codex/1" && idle.copy(id = "", task = AgentTask("t", "")).key == "pc/codex/task/t")

    // Tasks join their thread; an old finished one waits for its page.
    val merged = mergeSessions(listOf(session("1", 100), session("2", 50)), listOf(
        AgentTask("a", "running", "1", time = 100), AgentTask("b", "complete", "1", time = 90),
        AgentTask("c", "complete", "9", time = 10), AgentTask("d", "running", "", "新任务", "/x", 5)), "pc", true)
    check(merged.find { it.id == "1" }!!.task!!.id == "a")
    check(merged.none { it.id == "9" } && merged.any { it.title == "新任务" })
    check(mergeSessions(emptyList(), listOf(AgentTask("c", "complete", "9", path = "/x/demo", time = 10)), "pc", false).single().title == "demo 里的任务")
    val copy = session("1", 10, "claude", managed = true)
    check(preferSession(session("1", 99, "claude"), copy) === copy && preferSession(copy, session("1", 99, "claude")) === copy)
    check(sessionMatches(idle, "PC", "pc") && sessionMatches(idle, "标题", "x") && !sessionMatches(idle, "没有", "x"))
    check(dayGroup(100, 50) == "今天" && dayGroup(49, 50) == "昨天" && dayGroup(0, 40 * 86_400_000L) == "更早")

    // Steering while a question is on screen must not move it below the reply.
    val beforeGuide = listOf(AgentMessage("user", "同文", "turn/0"),
        AgentMessage("assistant", "问题", "turn/1", item = "ask"))
    // Optional questions keep steering available. Legacy Codex choices default to a closed list.
    check(!blocksGuide(false, false, false))
    check(blocksGuide(false, false, true) && blocksGuide(false, true, false) && blocksGuide(true, false, false))
    check(!allowCustomAnswer(false, true, false))
    check(allowCustomAnswer(true, true, false) && allowCustomAnswer(false, true, true) && allowCustomAnswer(false, false, false))

    val suggestion = PromptSuggestion("turn", "再检查一次")
    check(suggestion.available("turn", "", "", false, false))
    check(!suggestion.available("old", "", "", false, false))
    check(!suggestion.available("turn", "turn", "", false, false))
    check(!suggestion.available("turn", "", " ", false, false))
    check(!suggestion.available("turn", "", "", true, false))
    check(!suggestion.available("turn", "", "", false, true))

    val guide = CodexGuide("turn", "input", 2, "问题", "ask")
    check(!guide.recorded(beforeGuide + AgentMessage("user", "同文", "other/0")))
    check(codexStreamText("问题", "ask", emptyList(), guide).isEmpty())
    val afterGuide = beforeGuide + AgentMessage("user", "同文", "turn/2")
    check(guide.recorded(afterGuide))
    check(!guide.copy(count = 3).recorded(afterGuide))
    check(guide.copy(count = 3).recorded(afterGuide + AgentMessage("user", "同文", "turn/3", "input")))
    check(codexStreamText("回答", "reply", afterGuide, guide) == "回答")
    check(codexStreamText("回答", "reply", afterGuide + AgentMessage("assistant", "回答", "turn/3", item = "reply"), guide).isEmpty())

    // History pages overlap by turn number, or by content where there is none.
    fun rows(vararg text: String) = text.map { AgentMessage("user", it, "k$it") }
    check(alignHistory(rows("1", "2", "3"), rows("2", "3", "4")) == HistoryAlign(1, 2))
    check(alignHistory(rows("1", "2"), rows("3")) == null && alignHistory(emptyList(), rows("1")) == null)
    val grown = alignHistory(listOf(AgentMessage("assistant", "a", "t/0")), listOf(AgentMessage("assistant", "ab", "t/0")))
    check(grown == HistoryAlign(0, 0))
    val plain = listOf(AgentMessage("user", "a"), AgentMessage("assistant", "b"))
    check(alignHistory(plain, plain.drop(1) + AgentMessage("user", "c")) == HistoryAlign(1, 1))
    check(attachedContext(AgentMessage("user", "<environment_context>\nx\n</environment_context>")) == "environment_context")
    check(attachedContext(AgentMessage("user", "看 <b>这里</b> 吧")) == null)
    check(attachedContext(AgentMessage("assistant", "<a>x</a>")) == null)

    check(agentToolName("mcp__wevia__run_command") == "run_command" && agentToolName("Bash") == "运行命令" && agentToolName("") == "使用工具")
    check(agentPermissions("claude").map { it.native } == listOf("default", "acceptEdits", "plan", "auto"))
    check(agentPermissions("codex").map { it.native } == listOf("read_only", "user", "auto_review"))

    // A model name always says which version runs.
    check(modelTitle("Opus", "claude-opus-5-6") == ("Opus 5.6" to ""))
    check(modelTitle("Sonnet 5", "claude-sonnet-5-20260101").first == "Sonnet 5")
    check(modelTitle("Opus (1M context)", "claude-opus-5-6[1m]").first == "Opus 5.6 1M")
    check(modelTitle("", "claude-3-5-haiku-20241022").first == "Haiku 3.5")
    check(modelTitle("opus", "vendor/big-model") == ("big-model" to "opus"))
    check(modelTitle("GPT-6.3 Astra") == ("GPT-6.3 Astra" to ""))
    val models = mergeModels(listOf(AgentModel("default", "Opus 5.6", "claude-opus-5-6"), AgentModel("opus", "Opus 5.6", "claude-opus-5-6"),
        AgentModel("haiku", "Haiku 5.5", "claude-haiku-5-5")))
    check(models.size == 2 && models[0].preset && models[0].matches("default") && models[0].matches("claude-opus-5-6"))

    // A retry of the same message reuses its number; another message does not.
    val receipt = agentReceipt(null, "a") { "1" }
    check(agentReceipt(receipt, "a") { "2" }.id == "1" && agentReceipt(receipt, "b") { "2" }.id == "2")

    val files = diffFiles(listOf(" M a.txt", "?? new file.txt", "R  after.txt"), """
diff --git a/a.txt b/a.txt
index 1..2 100644
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
-old
+new
 same
diff --git a/before.txt b/after.txt
similarity index 90%
rename from before.txt
rename to after.txt
--- a/before.txt
+++ b/after.txt
@@ -1 +1,2 @@
 x
+y
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-z
""".trimStart('\n')).associateBy { it.name }
    check(files.keys == setOf("a.txt", "new file.txt", "after.txt", "gone.txt")) { files.keys.toString() }
    check(files["a.txt"]!!.plus == 1 && files["a.txt"]!!.minus == 1 && files["a.txt"]!!.text.startsWith("@@"))
    check(files["new file.txt"]!!.fresh && files["after.txt"]!!.plus == 1 && files["gone.txt"]!!.minus == 1)
    check(taskFailure("") == "Codex 没有完成这个任务。" && taskFailure("\n \u001b[31mbad key\u001b[0m\nmore") == "Codex 没有完成这个任务：bad key")
    println("ConsolePolicyTest: ok")
}
