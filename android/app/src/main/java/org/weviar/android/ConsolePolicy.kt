package org.weviar.android

/** Pure rules shared by the console pages. No Android or JSON types, so they run on a plain JVM. */

/** Main-thread queue. Work that outlives a screen cannot release a new screen's slots. */
internal class SessionReadQueue {
    private val waiting = ArrayDeque<() -> Unit>()
    private var running = 0
    private var epoch = 0
    private var draining = false

    fun clear() {
        epoch++
        running = 0
        waiting.clear()
    }

    fun enqueue(priority: Boolean, start: (finish: () -> Unit) -> Unit) {
        val ticket = epoch
        val launch = {
            running++
            var finished = false
            start {
                if (!finished && ticket == epoch) {
                    finished = true
                    running--
                    drain()
                }
            }
        }
        if (priority) waiting.addFirst(launch) else waiting.addLast(launch)
        drain()
    }

    private fun drain() {
        if (draining) return
        draining = true
        try { while (running < 2 && waiting.isNotEmpty()) waiting.removeFirst()() }
        finally { draining = false }
    }
}

internal enum class ConsoleState { Unknown, Ready, Denied, Outdated, Offline, Failed }

/** A device as seen by the chosen computer. Remote writes carry its current connection. */
internal data class ConsoleDevice(
    val id: String,
    val name: String,
    val platform: String = "",
    val local: Boolean = false,
    val connection: String = "",
    val state: String = "",
    val capabilities: Set<String> = emptySet(),
    val member: String = "",
    val incarnation: String = "",
    val account: String = "",
    val version: String = "",
    val lastSeen: String = "",
    val sessionScope: String = "",
) {
    val phone: Boolean get() = platform == "android"
    val online: Boolean get() = local || (connection.isNotEmpty() && state != "offline" && state != "unpaired")
    /** Cached content belongs to this account on this enrolment, not to the name. */
    val identity: String get() = "$id/$member/$incarnation/$account"
    /** A reconnect may replace the connection token, never the owner of an open page. */
    fun sameOwner(other: ConsoleDevice?): Boolean = identity == other?.identity
    fun sessionOwner(provider: String) = if (provider == "codex") "$identity/$sessionScope" else identity
    fun has(capability: String): Boolean = capability in capabilities
}

/** The first call only lists devices, so its failure tells which kind of computer this is. */
internal fun consoleState(code: String): ConsoleState = when (code) {
    "" -> ConsoleState.Ready
    "permission_denied", "grant_revoked" -> ConsoleState.Denied
    // Older nodes reject the unknown method before they look at its arguments.
    "invalid_request", "unsupported_capability", "unsupported_protocol" -> ConsoleState.Outdated
    "connection_closed", "deadline_exceeded", "service_stopped", "invalid_response", "member_revoked",
    "result_unknown", "cancelled" -> ConsoleState.Offline
    else -> ConsoleState.Failed
}

internal fun consoleStateText(state: ConsoleState, computer: String, message: String = ""): String = when (state) {
    ConsoleState.Ready -> "已连接"
    ConsoleState.Unknown -> "正在连接 $computer…"
    ConsoleState.Denied -> "$computer 还没有允许这部手机直接操作设备。请在它的「设置 → 中控 AI → 手机」打开「直接操作设备」。"
    ConsoleState.Outdated -> "$computer 的织域版本较旧，更新后手机才能直接操作设备。"
    ConsoleState.Offline -> "现在连不上 $computer。请确认它在线并且织域正在运行，恢复后会自动重试。"
    ConsoleState.Failed -> message.ifBlank { "$computer 没有给出设备列表。" }
}

internal fun consoleStateShort(state: ConsoleState): String = when (state) {
    ConsoleState.Ready -> "可用"
    ConsoleState.Unknown -> "检查中"
    ConsoleState.Denied -> "未获准"
    ConsoleState.Outdated -> "需要更新"
    ConsoleState.Offline -> "连不上"
    ConsoleState.Failed -> "不可用"
}

/**
 * Reads that name a device only. They refuse a connection, which every other operation on a further
 * device takes. The node's catalogue test compares this list with its own operations.
 */
internal val readsWithoutConnection = setOf(
    "device.connection.get", "device.connection.network", "device.connection.probe", "device.directory.get", "device.lifecycle.status",
    "device.logs.read", "device.update.check", "storage.cloud.summary", "system.environment.get", "system.power.get",
    "system.process.list", "system.resources.get",
)

/** An unanswered write may have run. Only an explicit "not started" is safe to repeat. */
internal fun consoleWriteUnknown(code: String, execution: String): Boolean =
    code.isNotEmpty() && execution != "not_started"

/** The last word of every operation that only reads. The catalogue test checks each one. */
internal val readWords = setOf(
    "get", "list", "read", "browse", "summary", "status", "state", "sessions", "history", "messages",
    "live", "options", "limits", "models", "projects", "extensions", "output",
)
internal fun consoleReads(id: String): Boolean = id.substringAfterLast('.') in readWords

/** A read can be asked again. Anything else only when the computer certainly never received it. */
internal fun consoleRetry(id: String, code: String, execution: String): Boolean =
    code == "connection_closed" && (execution == "not_started" || consoleReads(id))

/** Existing assignments never move; a new device takes the first free of eight colours. */
internal fun consoleThreads(assigned: Map<String, Int>, ids: Collection<String>): Map<String, Int> {
    val out = LinkedHashMap(assigned)
    for (id in ids.filter { it.isNotEmpty() }.sorted()) {
        if (id in out) continue
        out[id] = (0 until 8).firstOrNull { it !in out.values } ?: (out.size % 8)
    }
    return out
}

internal fun consoleWhen(time: Long, now: Long): String {
    if (time <= 0) return ""
    val minutes = (now - time) / 60_000
    return when {
        minutes < 1 -> "刚刚"
        minutes < 60 -> "$minutes 分钟前"
        minutes < 24 * 60 -> "${minutes / 60} 小时前"
        minutes < 30 * 24 * 60 -> "${minutes / (24 * 60)} 天前"
        else -> "${minutes / (30 * 24 * 60)} 个月前"
    }
}

internal fun consoleUntil(time: Long, now: Long): String {
    if (time <= 0) return ""
    val minutes = (time - now + 59_999) / 60_000
    return when {
        minutes <= 0 -> "即将"
        minutes < 60 -> "$minutes 分钟后"
        minutes < 24 * 60 -> "${minutes / 60} 小时后"
        else -> "${minutes / (24 * 60)} 天后"
    }
}

internal fun folderName(path: String): String =
    path.trimEnd('/', '\\').substringAfterLast('/').substringAfterLast('\\').ifEmpty { path }

/* ---- 会话 ---- */

internal data class AgentTask(
    val id: String,
    val phase: String,
    val thread: String = "",
    val title: String = "",
    val path: String = "",
    val time: Long = 0,
)

internal data class AgentSession(
    val device: String,
    val provider: String,
    val id: String = "",
    val title: String = "",
    val workspace: String = "",
    val time: Long = 0,
    val phase: String = "",
    val managed: Boolean = false,
    /** Claude Code addresses a session through the directory it was registered under. */
    val project: String = "",
    val projectPath: String = "",
    val model: String = "",
    val archived: Boolean = false,
    val task: AgentTask? = null,
    val offline: Boolean = false,
    val text: String = "",
) {
    val key: String get() = "$device/$provider/" + id.ifEmpty { "task/" + task?.id.orEmpty() }
}

internal data class SessionState(val label: String, val tone: String) {
    val waiting: Boolean get() = label == "等你确认" || label == "待核对"
    val busy: Boolean get() = label == "处理中"
}

private val waitingPhases = setOf("waiting_input", "waiting", "attention")
private val workingPhases = setOf("running", "working", "starting", "stopping", "active", "inProgress")

internal fun blocksGuide(claude: Boolean, approval: Boolean, blocking: Boolean) = claude || approval || blocking

internal fun allowCustomAnswer(claude: Boolean, hasOptions: Boolean, isOther: Boolean) =
    claude || !hasOptions || isOther

internal fun agentWaiting(phase: String): Boolean = phase in waitingPhases
internal fun agentWorking(phase: String): Boolean = phase in workingPhases
internal fun taskOpen(phase: String): Boolean = phase in setOf("queued", "running", "waiting_input", "unknown")

internal fun phaseState(phase: String): SessionState? = when (phase) {
    in waitingPhases -> SessionState("等你确认", "warning")
    in workingPhases -> SessionState("处理中", "accent")
    "queued" -> SessionState("排队中", "muted")
    "unknown" -> SessionState("待核对", "warning")
    "error", "failed" -> SessionState("失败", "danger")
    "cancelled" -> SessionState("已停止", "muted")
    else -> null
}

/** The list, the title and the filters read one state. An idle session shows only its time. */
internal fun sessionState(row: AgentSession): SessionState? {
    val task = row.task
    return phaseState(when {
        task != null && taskOpen(task.phase) -> task.phase
        row.phase.isNotEmpty() -> row.phase
        row.id.isEmpty() -> task?.phase.orEmpty()
        else -> ""
    })
}

/** Which agents a device offers. "tasks" is an older node that runs Codex but cannot list its threads. */
internal fun agentSources(device: ConsoleDevice, previews: Boolean = false): List<Pair<String, Boolean>> {
    val pairedOffline = previews && device.state == "offline" && device.connection.isNotEmpty() && device.account.isNotEmpty()
    if (device.phone || !device.online && !pairedOffline) return emptyList()
    val out = mutableListOf<Pair<String, Boolean>>()
    if (device.has("agent.codex.history.v1")) out += "codex" to false
    else if (device.has("agent.codex.owned.v1")) out += "codex" to true
    if (device.has("agent.claude-code.console")) out += "claude" to false
    return out
}

internal fun agentName(provider: String): String = if (provider == "claude") "Claude Code" else "Codex"

internal fun canStartAgent(device: ConsoleDevice, provider: String): Boolean = when {
    device.phone || !device.online -> false
    provider == "claude" -> device.has("agent.claude-code.console")
    else -> device.has("agent.codex.delegate") && device.has("terminal.background.v1")
}

private fun claudeRank(row: AgentSession) =
    (if (row.managed) 2 else 0) + (if (row.projectPath == row.workspace) 1 else 0)

/** One Claude session can appear under several directories. Keep the one Weviar is running, then its own. */
internal fun preferSession(old: AgentSession?, next: AgentSession): AgentSession =
    if (old == null || (next.provider == "claude" && claudeRank(next) > claudeRank(old))) next else old

/**
 * Attach Codex tasks to their threads. A finished task older than the loaded page waits until
 * that page is read, because it would otherwise show up without a title.
 */
internal fun mergeSessions(
    threads: List<AgentSession>, tasks: List<AgentTask>, device: String, morePages: Boolean,
): List<AgentSession> {
    val out = LinkedHashMap<String, AgentSession>()
    for (row in threads) out[row.key] = preferSession(out[row.key], row)
    val oldest = if (morePages) threads.minOfOrNull { it.time } else null
    for (task in tasks) {
        val row = AgentSession(device, "codex", task.thread,
            task.title.ifEmpty { folderName(task.path) + " 里的任务" }, task.path, task.time, task = task)
        val old = out[row.key]
        if (old != null) {
            if (old.task == null || taskOpen(task.phase)) out[row.key] = old.copy(task = task)
        } else if (oldest == null || task.time >= oldest || taskOpen(task.phase)) out[row.key] = row
    }
    return out.values.toList()
}

internal fun sessionMatches(row: AgentSession, query: String, deviceName: String): Boolean {
    val text = query.trim()
    if (text.isEmpty()) return true
    return listOf(row.title, row.workspace, row.id, row.text, deviceName, agentName(row.provider))
        .any { it.contains(text, ignoreCase = true) }
}

internal fun dayGroup(time: Long, startOfToday: Long): String {
    val days = if (time >= startOfToday) 0 else (startOfToday - time + 86_399_999) / 86_400_000
    return when {
        days <= 0 -> "今天"
        days == 1L -> "昨天"
        days < 7 -> "7 天内"
        days < 30 -> "30 天内"
        else -> "更早"
    }
}

/* ---- 会话内容 ---- */

/** The predicted text stays outside the editable draft until the user accepts it. */
internal data class PromptSuggestion(val turn: String, val text: String) {
    fun available(current: String, dismissed: String, draft: CharSequence, attachments: Boolean, busy: Boolean): Boolean =
        turn.isNotEmpty() && turn == current && turn != dismissed && text.isNotBlank() && text.length <= 4096 &&
            draft.isEmpty() && !attachments && !busy
}

internal data class AgentMessage(val role: String, val text: String, val key: String = "", val input: String = "", val item: String = "")

/** A steer adds a user item to the current turn. Older CLIs can omit clientId.
 * Count inputs in this turn only, since consecutive guides can have identical text. */
internal data class CodexGuide(val turn: String, val request: String, val count: Int, val text: String, val item: String) {
    fun recorded(rows: List<AgentMessage>): Boolean {
        val users = rows.filter { it.role == "user" && it.key.startsWith("$turn/") }
        return users.any { it.input == request } || users.size >= count
    }
}

internal fun codexStreamText(text: String, item: String, rows: List<AgentMessage>, guide: CodexGuide?): String {
    if (text.isEmpty()) return ""
    if (guide != null && (if (item.isNotEmpty() && guide.item.isNotEmpty()) item == guide.item else text == guide.text)) return ""
    if (item.isNotEmpty() && rows.any { it.item == item }) return ""
    val last = rows.lastOrNull()
    if (last?.role == "assistant" && last.text == text && (item.isEmpty() || last.item.isEmpty())) return ""
    return text
}

/** A completion receipt and a final native message can arrive in either order. */
internal fun showsReceipt(rows: List<AgentMessage>, answer: String): Boolean =
    answer.isNotEmpty() && rows.lastOrNull()?.let { it.role == "assistant" && it.text == answer } == true

/** Where a re-read latest page continues what is on screen: rows to leave, rows to reuse. */
internal data class HistoryAlign(val start: Int, val keep: Int)

/**
 * The native history only returns its newest page. Codex numbers its turns; other pages are
 * joined by equal content. Null means nothing overlaps and the page has to be redrawn.
 */
internal fun alignHistory(previous: List<AgentMessage>, next: List<AgentMessage>): HistoryAlign? {
    if (previous.isEmpty() || next.isEmpty()) return null
    fun same(a: AgentMessage, b: AgentMessage) = a.role == b.role && a.text == b.text
    val first = next[0]
    val start = previous.indexOfFirst { if (first.key.isNotEmpty()) it.key == first.key else same(it, first) }
    if (start < 0) return null
    var keep = 0
    while (keep < next.size && start + keep < previous.size &&
        same(previous[start + keep], next[keep]) && previous[start + keep].key == next[keep].key) keep++
    return HistoryAlign(start, keep)
}

private val wrappedMessage = Regex("""^\s*<([a-zA-Z][\w-]*(?: [\w-]+)?)>[\s\S]*</\1>\s*$""")

/** Some agents store environment details as a user message. Name it instead of showing it as speech. */
/** Attachments of one message, with the limits every console uses. */
internal const val AGENT_FILES_LIMIT = 2 * 1024 * 1024

/** Content providers can omit the size or return short reads. Stop at the first excess byte. */
internal fun java.io.InputStream.readAgentFile(name: String): ByteArray {
    val output = java.io.ByteArrayOutputStream()
    val buffer = ByteArray(8192)
    while (true) {
        val remaining = AGENT_FILES_LIMIT - output.size()
        val count = read(buffer, 0, minOf(buffer.size, remaining + 1))
        if (count < 0) return output.toByteArray()
        if (count > remaining) throw IllegalStateException("$name 超过 2 MB。先在「存储」里复制到那台设备，再在消息里写明路径。")
        output.write(buffer, 0, count)
    }
}

internal val agentPictures = setOf("image/jpeg", "image/png", "image/webp")
internal fun agentFilesProblem(files: List<Pair<String, Int>>, claude: Boolean): String = when {
    !claude && files.any { it.first !in agentPictures } -> "Codex 只接受图片。其他文件先在「存储」里复制到那台设备，再在消息里写明路径。"
    files.size > 8 || files.sumOf { it.second.toLong() } > AGENT_FILES_LIMIT ->
        "一次最多 8 个附件，共 2 MB。大文件先在「存储」里复制到那台设备，再在消息里写明路径。"
    else -> ""
}

/** The size of a picture whose longer side is at most the limit. */
internal fun fitPicture(width: Int, height: Int, limit: Int): Pair<Int, Int> {
    val edge = maxOf(width, height)
    if (edge <= limit) return width to height
    return maxOf(1, (width.toLong() * limit / edge).toInt()) to maxOf(1, (height.toLong() * limit / edge).toInt())
}

internal fun attachedContext(message: AgentMessage): String? =
    if (message.role == "user") wrappedMessage.find(message.text)?.groupValues?.get(1) else null

internal fun agentToolName(name: String): String {
    if (name.startsWith("mcp__")) return name.split("__").drop(2).joinToString("__").ifEmpty { name }
    return when (name) {
        "Read" -> "读取文件"
        "Edit", "MultiEdit", "fileChange", "文件变更" -> "修改文件"
        "Write" -> "写入文件"
        "NotebookEdit" -> "修改笔记本"
        "Bash", "PowerShell", "commandExecution", "命令" -> "运行命令"
        "BashOutput" -> "读取命令输出"
        "Grep" -> "搜索内容"
        "Glob" -> "查找文件"
        "LS" -> "查看文件夹"
        "WebFetch" -> "读取网页"
        "WebSearch", "webSearch", "搜索" -> "搜索网页"
        "Task", "Agent" -> "交给子任务"
        "TodoWrite" -> "更新计划"
        "AskUserQuestion" -> "向你提问"
        "ExitPlanMode" -> "提交计划"
        "mcpToolCall", "MCP" -> "调用工具"
        else -> name.ifEmpty { "使用工具" }
    }
}

internal fun agentToolState(status: String): SessionState = when (status) {
    "running", "inProgress", "in_progress", "pending" -> SessionState("进行中", "accent")
    "error", "failed" -> SessionState("失败", "danger")
    "declined", "denied", "cancelled", "interrupted" -> SessionState("未执行", "muted")
    else -> SessionState("完成", "muted")
}

internal data class AgentPermission(val key: String, val name: String, val hint: String, val native: String)

internal fun agentPermissions(provider: String): List<AgentPermission> = if (provider == "claude") listOf(
    AgentPermission("ask", "手动确认", "改文件和运行命令前都先问你", "default"),
    AgentPermission("edit", "接受编辑", "直接改文件，运行命令前先问你", "acceptEdits"),
    AgentPermission("look", "计划模式", "先读代码、列出计划，你同意后再动手", "plan"),
    AgentPermission("auto", "自动审核", "不逐项询问，有风险的操作先由后台审查", "auto"),
) else listOf(
    AgentPermission("look", "只读", "读文件、回答问题，不改动任何东西", "read_only"),
    AgentPermission("edit", "人工审批", "可以改工作目录，超出范围的先问你", "user"),
    AgentPermission("auto", "自动审核", "可以改工作目录，超出范围的自动审查", "auto_review"),
)

internal fun effortName(level: String): String = when (level) {
    "minimal" -> "最低"
    "low" -> "低"
    "medium" -> "中"
    "high" -> "高"
    "xhigh" -> "更高"
    "max" -> "最高"
    "ultra" -> "极限"
    "persistent" -> "持续"
    else -> level
}

/** Aliases that resolve to the same model are one row. The name always carries a version. */
internal data class AgentModel(
    val slug: String, val name: String, val resolved: String = "", val note: String = "",
    val levels: List<String> = emptyList(), val usual: String = "", val preset: Boolean = false,
    val slugs: List<String> = listOf(slug),
) {
    fun matches(value: String): Boolean = value.isNotEmpty() && (value in slugs || value == resolved)
}

private val claudeModel = Regex("""claude-(?:(\d)-(\d)-)?([a-zA-Z]+)(?:-(\d{1,2})(?!\d)(?:[-.](\d{1,2})(?!\d))?)?""")
private val wideModel = Regex("""\s*(?:\[1m]|\(1M context\))""", RegexOption.IGNORE_CASE)

internal fun modelTitle(label: String, id: String = ""): Pair<String, String> {
    val wide = if (wideModel.containsMatchIn(id) || wideModel.containsMatchIn(label)) " 1M" else ""
    val name = label.replace(wideModel, "").trim()
    val ref = id.replace(wideModel, "")
    val found = claudeModel.find(ref)?.groupValues
    val family = found?.get(3).orEmpty()
    val version = found?.let { listOf(it[4].ifEmpty { it[1] }, if (it[4].isEmpty()) it[2] else it[5]) }
        ?.filter { it.isNotEmpty() }?.joinToString(".").orEmpty()
    val full = if (found != null) listOf(family.replaceFirstChar { it.uppercase() }, version)
        .filter { it.isNotEmpty() }.joinToString(" ") else ref.substringAfterLast('/')
    if (name.isEmpty() || (found != null && name.equals(family, true))) return full + wide to ""
    if (id.isEmpty() || (found != null && name.any { it.isDigit() })) return name + wide to ""
    // A third-party service can point an alias at its own model. Show what actually runs.
    if (found != null) return name + wide to full
    return full + wide to if (name.equals(ref, true) || name.equals(full, true)) "" else name
}

internal fun mergeModels(rows: List<AgentModel>): List<AgentModel> {
    val out = mutableListOf<AgentModel>()
    for (row in rows.sortedBy { it.slug == "default" }) {
        val preset = row.preset || row.slug == "default"
        val at = if (row.resolved.isEmpty()) -1 else out.indexOfFirst { it.resolved == row.resolved }
        if (at >= 0) {
            val old = out[at]
            out[at] = old.copy(slugs = old.slugs + row.slug, preset = old.preset || preset,
                note = listOf(old.note, row.note).filter { it.isNotEmpty() }.distinct().joinToString("、"))
        } else {
            val next = row.copy(name = row.name.ifEmpty { "默认模型" }, preset = preset)
            if (preset) out.add(0, next) else out.add(next)
        }
    }
    return out
}

/** A reused number makes the desktop return the first submission instead of starting another. */
internal data class AgentReceipt(val intent: String, val id: String)

internal fun agentReceipt(previous: AgentReceipt?, intent: String, fresh: () -> String): AgentReceipt =
    if (previous != null && previous.intent == intent) previous else AgentReceipt(intent, fresh())

internal data class DiffFile(val name: String, val fresh: Boolean = false, val plus: Int = 0, val minus: Int = 0, val text: String = "")

/** Split a unified diff by file. Files outside Git only have a name. */
internal fun diffFiles(entries: List<String>, diff: String): List<DiffFile> {
    val out = LinkedHashMap<String, DiffFile>()
    for (line in entries) if (line.length > 3) line.substring(3).let { out[it] = DiffFile(it, line.startsWith("??")) }
    fun path(prefix: String, header: List<String>): String? = header.firstOrNull { it.startsWith(prefix) }
        ?.removePrefix(prefix)?.substringBefore('\t')?.trim('"')
    for (part in diff.split(Regex("(?m)^(?=diff --git )"))) {
        if (!part.startsWith("diff --git ")) continue
        val lines = part.trimEnd('\n').split('\n')
        val hunk = lines.indexOfFirst { it.startsWith("@@") }
        val header = if (hunk < 0) lines else lines.subList(0, hunk)
        val to = path("+++ ", header)
        val from = path("--- ", header)
        val name = path("rename to ", header) ?: path("copy to ", header)
            ?: (if (to != null && to != "/dev/null") to.removePrefix("b/") else from?.removePrefix("a/"))
            ?: Regex("""^diff --git a/(.+) b/\1$""").find(lines[0])?.groupValues?.get(1) ?: continue
        val body = if (hunk < 0) emptyList() else lines.subList(hunk, lines.size)
        out[name] = (out[name] ?: DiffFile(name)).copy(text = body.joinToString("\n"),
            plus = body.count { it.startsWith("+") }, minus = body.count { it.startsWith("-") })
    }
    return out.values.toList()
}

/** Why a Codex task failed, in one line. The program prints colours and timestamps for terminals. */
internal fun taskFailure(raw: String): String {
    val reason = raw.replace(Regex("\u001b\\[[0-9;]*[A-Za-z]"), "").lineSequence().map { it.trim() }.firstOrNull { it.isNotEmpty() }.orEmpty()
    return if (reason.isEmpty()) "Codex 没有完成这个任务。" else "Codex 没有完成这个任务：${reason.take(300)}"
}
