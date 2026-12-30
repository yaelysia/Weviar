package org.weviar.android

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import org.json.JSONArray
import org.json.JSONObject
import kotlin.coroutines.resume

internal class ConsoleError(val reply: ConsoleReply) : Exception(reply.message)

internal suspend fun consoleAsk(id: String, arguments: JSONObject, timeoutMs: Long = 25_000): ConsoleReply =
    suspendCancellableCoroutine { waiting ->
        ConsoleHub.call(id, arguments, timeoutMs) { if (waiting.isActive) waiting.resume(it) }
    }

internal suspend fun consoleGet(id: String, arguments: JSONObject, timeoutMs: Long = 25_000): JSONObject =
    consoleAsk(id, arguments, timeoutMs).let { if (it.ok) it.result else throw ConsoleError(it) }

/** A sent message continues to be tracked after its page is closed, so the draft is not sent twice. */
private val sends: CoroutineScope = MainScope()
/** The longest the computer allows, because pictures first have to arrive. */
private const val UPLOAD_MS = 30_000L

internal interface TalkView {
    /** Rows from this index on are replaced. Zero redraws the conversation. */
    fun messages(from: Int, rows: List<AgentMessage>)
    fun earlier(rows: List<AgentMessage>)
    /** Header, progress, questions or composer changed. */
    fun changed()
}

/**
 * One conversation, as the desktop page follows it: read the native history once, then only what
 * was added. Codex runs are followed by task number, Claude Code by its live revision.
 */
internal class SessionTalk(
    var device: ConsoleDevice, val provider: String, private val store: ConsoleStore,
    private val scope: CoroutineScope, private val view: TalkView,
) {
    class Echo(val id: String, val text: String, var label: String, var tone: String, val guide: CodexGuide? = null)
    private class Tail(val source: String, val after: Long, val revision: Long?)

    val claude = provider == "claude"
    var id = ""
    var title = ""
    var dir = ""
    var project = ""
    var projectPath = ""
    var managed = false
    var task = ""
    /** The registered project directory a new session runs in, as Codex and Claude Code expect it. */
    var binding: JSONObject? = null
    var projectName = ""
    var account = device.account
    var fork = false

    var loaded = false; private set
    var reading = false; private set
    var active = false; private set
    var running = false; private set
    var cancelling = false; private set
    var sending = false; private set
    /** The last submission may or may not have arrived. */
    var unsure = false; private set
    var error = ""; private set
    var syncError = ""; private set
    var outcome: SessionState? = null; private set
    var queued = 0; private set
    private var suggestion: PromptSuggestion? = null
    private var dismissedTurn = ""
    private var predictionPending = false

    fun nextPrompt(draft: CharSequence, attachments: Boolean): PromptSuggestion? {
        val value = suggestion ?: return null
        val turn = if (claude) value.turn else latest.lastOrNull()?.key?.substringBefore('/').orEmpty()
        val busy = active || running || sending || cancelling || pending.isNotEmpty() || queued > 0 || fork || unsure
        if (!value.available(turn, dismissedTurn, draft, attachments, busy)) return null
        return value.takeIf { canAct && loaded && previewAt == 0L && provisional.isEmpty() && unconfirmed.isEmpty() &&
            error.isEmpty() && syncError.isEmpty() && historyError.isEmpty() }
    }
    fun dismissPrompt(value: PromptSuggestion) { dismissedTurn = value.turn }
    private fun prediction(data: JSONObject) = data.optJSONObject("suggestion")?.let {
        PromptSuggestion(it.text("turn_id"), it.text("text"))
    }
    var before: Any? = null; private set
    var live = JSONObject(); private set
    var pending: List<JSONObject> = emptyList(); private set
    var pendingMore = 0; private set
    val waitingForAnswer get() = pending.any { blocksGuide(claude, it.optBoolean("approval"), it.optBoolean("blocking", true)) }
    var provisional = ""; private set
    val echoes = mutableListOf<Echo>()
    val messages = mutableListOf<AgentMessage>()
    var git: JSONObject? = null; private set

    var models: List<AgentModel> = emptyList(); private set
    var commands: List<String> = emptyList(); private set
    var modelNote = ""; private set
    var loadingModels = false; private set
    var model = ""
    var effort = ""
    var permission = ""
    var currentModel = ""; private set
    var currentEffort = ""; private set
    var effortFixed = false; private set
    private var mode = ""
    private var resuming = false

    private var recent = 0
    private var latest: List<AgentMessage> = emptyList()
    private var tail: Tail? = null
    private var job: Job? = null
    private var historyJob: Job? = null
    private var olderJob: Job? = null
    private var lastRead = 0L
    private var permanent = false
    var historyError = ""; private set
    var historyWarning = ""; private set
    var previewAt = 0L; private set
    var verified = false; private set
    val viewer = ConsoleHub.sessionViewer
    val owner = device.sessionOwner(provider)
    val currentOwner get() = viewer == ConsoleHub.sessionViewer && owner == ConsoleHub.device(device.id)?.sessionOwner(provider)
    val canAct get() = currentOwner && ConsoleHub.ready && (fresh || verified) && device.online
    private var idle = 0
    private var inputTurn = ""
    private var inputTarget: JSONObject? = null
    private var receiptReads = 0
    private var lastGuide: CodexGuide? = null
    val partial: String get() = if (claude) live.text("partial") else
        codexStreamText(live.text("partial"), live.text("partial_id"), latest, lastGuide)

    val fresh: Boolean get() = id.isEmpty() && task.isEmpty()
    val enhanced: Boolean get() = claude && device.has("agent.claude.panel.v1")
    val panel: Boolean get() = device.has("agent.panel.v1")
    val draftKey: String get() = listOf(device.identity, provider, when {
        id.isNotEmpty() -> id
        task.isNotEmpty() -> "task/$task"
        else -> "new/$dir/" + binding?.text("project_id").orEmpty()
    }).joinToString("/")
    val row: AgentSession get() = AgentSession(device.id, provider, id, title, dir, 0, "", managed, project, projectPath,
        task = task.takeIf { it.isNotEmpty() }?.let { AgentTask(it, if (active) "running" else "") })
    /** Codex accepts another message only while it reports the turn it is working on. */
    val guides: Boolean get() = if (claude) true else inputTarget != null && !cancelling && !fork
    val taskRef: JSONObject get() = jsonOf("owner_device" to device.id, "kind" to "codex", "id" to task, "owner_account" to account)

    private fun ref() = arrayOf<Pair<String, Any?>>("id" to project, "session" to id)

    /* ---- 跟随 ---- */

    fun resume() {
        if (job?.isActive == true || !currentOwner || sending) return
        if (fresh) return
        verified = false
        if (task.isNotEmpty() && (active || !loaded)) taskSeen = false
        job = scope.launch { follow() }
        if (!device.online && id.isNotEmpty() && (!claude || project.isNotEmpty())) {
            val pending = job
            val args = if (claude) device.args(*ref()) else device.args("thread_id" to id, "limit" to 5)
            ConsoleHub.preview(if (claude) "agent.claude.messages" else "agent.codex.history", args) { data, at ->
                if (job === pending && pending?.isActive == true) preview(data, at)
            }
        }
    }
    fun pause() {
        job?.cancel(); job = null
        historyJob?.cancel(); historyJob = null
        olderJob?.cancel(); olderJob = null
        reading = false
        verified = false
    }
    fun restart() { pause(); idle = 0; permanent = false; lastRead = 0; resume() }

    private fun syncHistory(force: Boolean = false) {
        if (id.isEmpty() || reading || permanent || historyJob?.isActive == true) return
        val elapsed = System.currentTimeMillis() - lastRead
        if (!force && elapsed in 0..4_999) return
        historyJob = scope.launch { read(background = loaded) }
    }

    private suspend fun follow() {
        var failures = 0
        while (true) {
            val wait = try {
                val next = when {
                    !currentOwner -> return
                    !device.online -> { syncError = "${device.name} 现在连不上，恢复连接后会继续更新。"; view.changed(); 5_000L }
                    task.isNotEmpty() && (active || unsure || id.isEmpty() || !taskSeen) -> {
                        syncHistory()
                        stepTask()
                    }
                    id.isNotEmpty() -> stepThread()
                    else -> return
                }
                failures = 0
                if (device.online && syncError.isNotEmpty()) { syncError = ""; view.changed() }
                next
            } catch (failure: CancellationException) {
                throw failure
            } catch (failure: Exception) {
                verified = false
                val message = failure.message.orEmpty()
                syncError = if (loaded || task.isNotEmpty()) "更新中断，正在重试。$message" else "没有读到会话内容。$message"
                view.changed()
                minOf(15_000L, 1_000L shl minOf(failures++, 4))
            }
            if (wait < 0) return
            delay(wait)
        }
    }

    private var taskSeen = false
    private val following: Boolean get() = claude && managed && enhanced && project.isNotEmpty()

    private suspend fun stepThread(): Long {
        if (following) {
            if (!loaded && !permanent) syncHistory()
            return stepLive(statusOnly = !loaded || reading)
        }
        if (reading) return 300
        if (permanent) return -1
        if (!loaded) {
            read()
            return if (following && loaded) 0 else if (loaded) 2_000 else 5_000
        }
        read(background = true)
        if (provisional.isNotEmpty() || predictionPending) return 1_500
        return if (running) 3_000 else if (claude) 6_000 else 12_000
    }

    /* ---- 历史 ---- */

    private class History(val rows: List<AgentMessage>, val cursor: Any?, val reset: Boolean, val running: Boolean,
        val title: String, val path: String, val tail: Tail?, val suggestion: PromptSuggestion? = null,
        val predictionPending: Boolean = false)

    private fun preview(data: JSONObject, at: Long) {
        if (loaded || messages.isNotEmpty() || echoes.isNotEmpty() || provisional.isNotEmpty()) return
        val page = runCatching { if (claude) claudePage(data) else codexPage(data) }.getOrNull() ?: return
        if (page.rows.isEmpty() || (dir.isNotEmpty() && page.path.isNotEmpty() && page.path != dir)) return
        previewAt = at
        messages.addAll(page.rows)
        view.messages(0, page.rows)
        view.changed()
    }

    private suspend fun firstPage(op: String, args: JSONObject, cursor: Any?): JSONObject {
        if (cursor != null) return consoleGet(op, args)
        return suspendCancellableCoroutine<ConsoleReply> { waiting ->
            ConsoleHub.call(op, args, preview = { data, at ->
                if (waiting.isActive) preview(data, at)
            }) { if (waiting.isActive) waiting.resume(it) }
        }.let { if (it.ok) it.result else throw ConsoleError(it) }
    }

    private suspend fun history(cursor: Any?): History {
        if (!claude) {
            if (account.isEmpty()) account = consoleGet("agent.codex.sessions", device.args("limit" to 1)).text("owner_account")
            val data = firstPage("agent.codex.history", device.args("thread_id" to id, "owner_account" to account,
                "cursor" to cursor, "limit" to 5), cursor)
            historyWarning = data.text("warning")
            return codexPage(data)
        }
        if (project.isEmpty()) findProject()
        val from = cursor as? JSONObject
        var data = firstPage("agent.claude.messages", device.args(*ref(), "before" to from?.opt("before"), "source" to from?.text("source")), cursor)
        // A run of tool calls can fill the newest page without any text. Look a little further back.
        var tries = 0
        while (from == null && data.rows("messages").isEmpty() && data.optLong("before") > 0 && tries++ < 3) {
            val older = consoleGet("agent.claude.messages", device.args(*ref(), "before" to data.optLong("before"), "source" to data.text("source")))
            if (older.optBoolean("reset") || older.text("source") != data.text("source")) { data = older; break }
            data = jsonOf("source" to data.text("source"), "after" to data.opt("after"),
                "session_id" to data.text("session_id")).put("before", older.opt("before")).put("messages", older.opt("messages"))
        }
        // A session started here can have messages before its log file exists.
        if (from == null && managed && data.text("source").isEmpty() && data.rows("messages").isEmpty())
            data = consoleGet("agent.claude.state", device.args(*ref()))
        return claudePage(data)
    }

    private fun codexPage(data: JSONObject): History {
        val thread = data.child("thread")
        if (thread.text("thread_id") != id || (dir.isNotEmpty() && thread.text("workspace") != dir))
            throw IllegalStateException("运行账户或工作目录已经变化，请从列表里重新打开。")
        val turns = data.rows("turns")
        return History(turns.flatMap { turn ->
            turn.rows("messages").mapIndexed { i, row ->
                AgentMessage(row.text("role"), row.text("text"), turn.text("id").let { if (it.isEmpty()) "" else "$it/$i" },
                    row.text("input_id"), row.text("item_id"))
            }
        }, data.opt("next_cursor").takeUnless { it == null || it == JSONObject.NULL }, false,
            turns.lastOrNull()?.text("status") == "inProgress" || agentWorking(thread.text("status")),
            thread.text("title"), thread.text("workspace"), null,
            prediction(data)?.takeIf { turns.lastOrNull()?.text("status") == "completed" && turns.last().text("id") == it.turn },
            data.optBoolean("prediction_pending"))
    }

    private fun claudePage(data: JSONObject): History {
        val session = data.text("session_id")
        if (session.isNotEmpty() && session != id) throw IllegalStateException("Claude Code 会话已变化，请从列表里重新打开。")
        val source = data.text("source")
        return History(data.rows("messages").map { AgentMessage(it.text("role"), it.text("text")) },
            if (data.optLong("before") > 0) jsonOf("before" to data.optLong("before"), "source" to source) else null,
            data.optBoolean("reset"), false, "", "",
            if (source.isNotEmpty() && !data.isNull("after")) Tail(source, data.optLong("after"), null) else null)
    }

    /** A link from another page knows the session but not the directory Claude Code lists it under. */
    private suspend fun findProject() {
        SessionFeed.find("${device.id}/claude/$id")?.let { row ->
            project = row.project; projectPath = row.projectPath; managed = row.managed
            dir = dir.ifEmpty { row.workspace }
            title = title.ifEmpty { row.title }
            if (project.isNotEmpty()) return
        }
        val projects = consoleGet("agent.claude.projects", device.args()).rows("projects")
        val match = coroutineScope {
            // Two readers at most. One broken directory cannot hide a session in another one.
            val remaining = projects.iterator()
            val results = Channel<Pair<JSONObject, ConsoleReply>>(2)
            val workers = List(2) {
                launch {
                    while (remaining.hasNext()) {
                        val item = remaining.next()
                        results.send(item to consoleAsk("agent.claude.sessions", device.args("id" to item.text("id"))))
                    }
                }
            }
            var failure = ""
            try {
                repeat(projects.size) {
                    val (item, reply) = results.receive()
                    if (!reply.ok) failure = reply.message
                    else {
                        val page = reply.result
                        if (page.text("warning").isNotEmpty()) failure = page.text("warning")
                        if (page.optBoolean("refreshing")) failure = "正在同步目录。"
                        val found = page.rows("sessions").find { it.text("session_id") == id }
                        if (found != null) return@coroutineScope item to found
                    }
                }
                if (failure.isNotEmpty()) throw IllegalStateException("部分目录没有读完。$failure")
                null
            } finally { workers.forEach { it.cancel() } }
        }
        if (match != null) {
            val (item, found) = match
            project = item.text("id")
            projectPath = item.text("workspace")
            managed = found.text("route_id").isNotEmpty()
            dir = dir.ifEmpty { found.text("cwd").ifEmpty { projectPath } }
            title = title.ifEmpty { found.text("title").ifEmpty { found.text("first_prompt") } }
            return
        }
        throw IllegalStateException("没有找到这个会话，它可能已经删除或移走。")
    }

    private suspend fun read(background: Boolean = false) {
        if (reading) return
        reading = true
        if (!background) view.changed()
        try {
            val page = history(null)
            val waiting = echoes.lastOrNull { it.guide != null }?.guide
            if (waiting != null) {
                if (active && !waiting.recorded(page.rows)) return
                echoes.removeAll { it.guide != null }
            }
            val preview = previewAt > 0
            historyError = ""
            previewAt = 0L
            if (!following && (task.isEmpty() || taskSeen && !active)) verified = true
            if (page.title.isNotEmpty()) title = page.title
            if (page.path.isNotEmpty()) dir = page.path
            running = page.running
            // The native log can lag behind the task. Do not drop an answer that is already here.
            if (provisional.isNotEmpty() && !showsReceipt(page.rows, provisional) &&
                (page.running || page.rows == latest || page.rows.lastOrNull()?.role != "assistant") && receiptReads++ < 12) return
            val changed = provisional.isNotEmpty() || page.rows != latest || !loaded || page.reset
            val answered = provisional.isNotEmpty()
            provisional = ""
            if (preview && !page.reset && page.rows == messages) {
                before = page.cursor
                tail = page.tail
            } else if (changed) show(page, background || preview)
            if (answered) echoes.clear()
            latest = page.rows
            if (!claude) {
                suggestion = page.suggestion
                predictionPending = page.predictionPending
            }
            loaded = true
        } catch (failure: CancellationException) {
            throw failure
        } catch (failure: Exception) {
            val reason = failure.message.orEmpty()
            permanent = listOf("超过显示上限", "单轮消息超过", "原生历史响应过大", "原生响应异常或过大", "运行账户或工作目录", "不支持 thread").any { it in reason }
            historyError = "正文读取失败。$reason"
        } finally {
            lastRead = System.currentTimeMillis()
            reading = false
            view.changed()
        }
    }

    private fun show(page: History, background: Boolean) {
        val sameSource = !claude || tail?.source == page.tail?.source
        val align = if (background && !page.reset && sameSource) alignHistory(messages.drop(recent), page.rows) else null
        val from: Int
        val added: List<AgentMessage>
        if (align != null) {
            recent += align.start
            from = recent + align.keep
            added = page.rows.drop(align.keep)
        } else {
            recent = 0
            from = 0
            added = page.rows
            before = page.cursor
        }
        while (messages.size > from) messages.removeAt(messages.lastIndex)
        messages += added
        if (claude) tail = page.tail
        reconcile(added)
        view.messages(from, added)
    }

    fun older() {
        val cursor = before ?: return
        if (reading) return
        reading = true
        view.changed()
        olderJob = scope.launch {
            try {
                val page = history(cursor)
                if (page.reset) show(page, false)
                else {
                    messages.addAll(0, page.rows)
                    recent += page.rows.size
                    before = page.cursor
                    view.earlier(page.rows)
                }
                error = ""
            } catch (failure: CancellationException) { throw failure
            } catch (failure: Exception) { error = "没有读到更早的内容。" + failure.message.orEmpty()
            } finally { reading = false; view.changed() }
        }
    }

    private fun reconcile(rows: List<AgentMessage>) {
        for (message in rows) if (message.role == "user" && echoes.isNotEmpty()) {
            val at = echoes.indexOfFirst { if (message.input.isNotEmpty()) it.id == message.input else it.text.trim() == message.text.trim() }
            if (at >= 0) echoes.removeAt(at)
        }
    }

    /* ---- Claude Code ---- */

    private suspend fun stepLive(statusOnly: Boolean = false): Long {
        val old = tail
        val data = consoleGet("agent.claude.live", device.args(*ref(), "after" to if (statusOnly) null else (old?.after ?: 0L),
            "source" to old?.source, "revision" to old?.revision))
        if (data.text("session_id") != id) throw IllegalStateException("Claude Code 会话已变化，请重新打开。")
        if (!statusOnly && (tail !== old || reading)) return 200
        verified = true
        val phase = data.text("phase")
        val was = active
        queued = data.optInt("queued")
        suggestion = if (phase == "idle" && data.isNull("failed_input")) prediction(data) else null
        pendingMore = data.optInt("pending_more")
        pending = data.rows("pending").onEach { it.put("generation", data.text("generation")) }
        active = agentWorking(phase) || agentWaiting(phase) || phase == "queued" || pending.isNotEmpty() || (phase == "idle" && queued > 0)
        val waiting = data.strings("queued_ids")
        val failed = data.optJSONObject("failed_input")
        for (echo in echoes) when {
            echo.id == data.text("delivered_id") -> { echo.label = "已送达"; echo.tone = "good" }
            echo.id in waiting -> { echo.label = "已排队"; echo.tone = "muted" }
            failed != null && echo.id == failed.text("id") -> { echo.label = failed.text("error").ifEmpty { "没有送达" }; echo.tone = "danger" }
        }
        data.text("mode").let { if (it.isNotEmpty()) mode = it }
        data.text("model").let { if (it.isNotEmpty()) currentModel = it }
        data.text("effort").let { if (it.isNotEmpty()) currentEffort = it }
        var lastText = messages.lastOrNull()?.takeIf { it.role == "assistant" }?.text
        val next = data.optJSONObject("tail")?.takeUnless { statusOnly }
        if (next != null && next.text("source").isNotEmpty() && !next.isNull("after")) {
            val rows = next.rows("messages").map { AgentMessage(it.text("role"), it.text("text"), "", it.text("input_id")) }
            val after = next.optLong("after")
            val more = next.optBoolean("more") && (old == null || after > old.after || next.text("source") != old.source)
            if (next.optBoolean("reset")) {
                messages.clear()
                recent = 0
                before = if (next.optLong("before") > 0) jsonOf("before" to next.optLong("before"), "source" to next.text("source")) else null
                messages += rows
                reconcile(rows)
                view.messages(0, rows)
            } else if (rows.isNotEmpty()) {
                val from = messages.size
                messages += rows
                reconcile(rows)
                view.messages(from, rows)
            }
            tail = Tail(next.text("source"), after, if (active && !more && !data.isNull("revision")) data.optLong("revision") else null)
            if (more) return 0
            lastText = messages.lastOrNull()?.takeIf { it.role == "assistant" }?.text
        } else if (!statusOnly && !active && (was || echoes.isNotEmpty())) syncHistory(true)
        if (lastText != null && lastText == data.text("partial")) data.put("partial", "")
        live = data
        error = if (phase == "error") data.text("error").ifEmpty { "Claude Code 异常停止。" } else error.takeIf { sendFailed }.orEmpty()
        view.changed()
        if (active) {
            idle = 0
            return if (pending.isNotEmpty()) 1_200 else if (tail?.revision != null) 400 else 900
        }
        if (was) {
            SessionFeed.stale(device.id)
            if (!statusOnly && next != null) syncHistory(true)
        }
        return listOf(1_000L, 2_500L).getOrElse(idle++) { 6_000L }
    }

    /* ---- Codex ---- */

    private suspend fun stepTask(): Long {
        val data = if (panel) consoleGet("agent.codex.task_progress", device.args("id" to task))
            else consoleGet("task.record.get", jsonOf("task" to taskRef)).child("record")
        if (data.text("id") != task) throw IllegalStateException("收到的任务编号对不上。")
        val thread = data.text("codex_session_id")
        if (thread.isNotEmpty() && id.isNotEmpty() && thread != id)
            throw IllegalStateException("任务关联的会话已变化，请从列表重新打开。")
        taskSeen = true
        verified = true
        unsure = false
        if (dir.isEmpty()) dir = data.text("cwd").ifEmpty { data.text("workspace") }
        val phase = data.text("phase")
        active = taskOpen(phase)
        cancelling = active && data.optBoolean("cancel_requested")
        val input = data.optJSONObject("live_input")?.takeIf {
            phase in setOf("running", "waiting_input") && !cancelling && it.text("turn_id").isNotEmpty() &&
                it.text("thread_id") == data.text("codex_session_id")
        }
        val turn = inputTurn
        inputTarget = input
        pending = if (!active || cancelling) emptyList() else data.rows("pending") + input.rows("prompts").map { group ->
            // This notification can only be answered by steering its original turn.
            val questions = group.rows("questions").mapIndexed { index, q ->
                jsonOf("id" to index.toString(), "question" to q.text("title"), "isOther" to true,
                    "options" to JSONArray(q.strings("options").map { jsonOf("label" to it) }))
            }
            jsonOf("id" to group.text("id"), "async" to true, "blocking" to false, "questions" to JSONArray(questions),
                "task" to task, "thread_id" to thread, "turn_id" to input?.text("turn_id"))
        }
        if (input != null) {
            inputTurn = input.text("turn_id")
            val waiting = input.strings("queued")
            queued = waiting.size
            for (echo in echoes) if (echo.id !in waiting) { echo.label = "已送达"; echo.tone = "good" }
        } else if (!active) {
            queued = 0
            if (phase != "complete") echoes.filter { it.tone != "good" }.forEach { it.label = "未确认送达"; it.tone = "warning" }
        }
        live = data.child("progress")
        outcome = phaseState(phase).takeIf { !active }
        // The first part is a receipt for programs, the second the answer or why there is none.
        val parts = data.child("result").rows("content").map { it.text("text") }
        error = if (phase == "error" || phase == "failed") taskFailure(data.text("error").ifEmpty { parts.getOrNull(1).orEmpty() })
            else error.takeIf { sendFailed }.orEmpty()
        // A failed or stopped task leaves a session that can go on. Without it the next message would start another one.
        val resumable = !active && runCatching { JSONObject(parts.firstOrNull() ?: "{}") }.getOrNull()?.optBoolean("resumable") == true
        if (id.isEmpty() && thread.isNotEmpty() &&
            (active || phase == "complete" || resumable)) {
            id = thread
            syncHistory(true)
        }
        if (input != null && turn.isNotEmpty() && turn != inputTurn) {
            // A queued message started another turn, so the previous answer is now in the history.
            lastGuide = null
            echoes.removeAll { it.id !in input.strings("queued") }
            syncHistory(true)
        }
        if (!active) {
            inputTurn = ""
            inputTarget = null
            val answer = if (phase == "complete") parts.getOrNull(1).orEmpty() else ""
            if (showsReceipt(latest, answer)) {
                provisional = ""
                echoes.clear()
            } else provisional = answer
            receiptReads = 0
            // Keep the sent message until the history has it, or it would vanish for a moment.
            if (phase == "complete") echoes.forEach { it.label = "" }
            git = null
            SessionFeed.stale(device.id)
        }
        view.changed()
        if (!active) return if (id.isNotEmpty()) 0 else -1
        return if (phase == "running" && panel) 1_300 else 3_000
    }

    /* ---- 模型、权限和工作目录 ---- */

    fun loadModels(refresh: Boolean = false) {
        if (loadingModels || (claude && !enhanced) || (!claude && !panel)) return
        loadingModels = true
        view.changed()
        scope.launch {
            try {
                var tries = 0
                while (true) {
                    val data = if (claude) consoleGet("agent.claude.options", device.args("id" to project.ifEmpty { null },
                        "session" to id.ifEmpty { null }, "refresh" to (refresh && tries == 0)))
                        else consoleGet("agent.codex.models", device.args("workspace" to dir.ifEmpty { null }))
                    applyModels(data)
                    if (!data.optBoolean("refreshing") || tries++ >= 8) break
                    delay(1_500)
                }
            } catch (failure: CancellationException) { throw failure
            } catch (failure: Exception) { modelNote = failure.message.orEmpty()
            } finally { loadingModels = false; view.changed() }
        }
    }

    private fun applyModels(data: JSONObject) {
        models = mergeModels(data.rows("models").map { row ->
            if (claude) {
                val value = row.text("value")
                val (name, note) = modelTitle(if (value == "default") "" else row.text("displayName").ifEmpty { value }, row.text("resolvedModel"))
                AgentModel(value, name, row.text("resolvedModel"), note,
                    if (row.has("supportsEffort") && !row.optBoolean("supportsEffort")) emptyList() else row.strings("supportedEffortLevels"))
            } else {
                val slug = row.text("slug")
                AgentModel(slug, modelTitle(row.text("display_name").ifEmpty { slug }).first, "", "",
                    row.rows("supported_reasoning_levels").map { it.text("effort") }.filter { it.isNotEmpty() },
                    row.text("default_reasoning_level"), slug == data.text("model"))
            }
        })
        commands = data.strings("commands")
        // Codex reports the defaults of a new session; an existing one keeps its own model.
        if (claude || fresh) {
            data.text("model").let { if (it.isNotEmpty()) currentModel = it }
            currentEffort = data.text("effort")
        } else if (currentModel.isEmpty()) currentModel = SessionFeed.find("${device.id}/$provider/$id")?.model.orEmpty()
        effortFixed = data.optBoolean("effort_fixed")
        resuming = data.optBoolean("resuming") && !active
        data.text("mode").let { if (it.isNotEmpty()) mode = it }
        if (model.isNotEmpty() && models.isNotEmpty() && models.none { it.matches(model) }) { model = ""; effort = "" }
        modelNote = data.text("warning").ifEmpty { if (models.isEmpty()) "没有读到模型列表。" else "" }
    }

    val modelNow: AgentModel? get() = when {
        model.isNotEmpty() -> models.find { it.matches(model) } ?: AgentModel(model, modelTitle("", model).first)
        currentModel.isNotEmpty() -> models.find { it.matches(currentModel) } ?: AgentModel(currentModel, modelTitle("", currentModel).first, currentModel)
        fresh -> models.firstOrNull { it.preset }
        else -> null
    }
    val effortNow: String get() {
        if (effort.isNotEmpty() && !effortFixed) return if (effort == "default") "" else effort
        val levels = modelNow?.levels.orEmpty()
        return currentEffort.takeIf { levels.isEmpty() || it in levels }.orEmpty()
    }
    val permissionNow: AgentPermission? get() {
        val all = agentPermissions(provider)
        return all.find { it.key == permission } ?: all.find { it.native == mode && mode.isNotEmpty() }
            ?: if (claude) null else all.find { it.key == "auto" }
    }

    fun inspect() {
        if (!panel || dir.isEmpty() || git != null || !device.online) return
        val path = dir
        scope.launch {
            val reply = consoleAsk("agent.workspace.view", device.args("workspace" to path, "view" to "summary"))
            // An older node or a missing directory explains itself when the task is submitted.
            if (reply.ok && dir == path) { git = reply.result; view.changed() }
        }
    }
    /** Without Git there is no way back from an edit, so Codex needs an explicit go-ahead. */
    val bare: Boolean get() = !claude && binding == null && git?.has("git") == true && !git!!.optBoolean("git")

    /* ---- 发送 ---- */

    private var sendFailed = false
    /** Set when a message left this phone and no answer came back, possibly before the page was closed. */
    val unconfirmed: String get() = if (sending) "" else store.json("sends").optJSONObject(draftKey)?.text("text").orEmpty()
    fun forgetUnconfirmed() { mark(draftKey, null); error = ""; sendFailed = false; view.changed() }

    private fun mark(key: String, text: String?) {
        val all = store.json("sends")
        if (text == null) all.remove(key) else all.put(key, jsonOf("text" to text, "at" to System.currentTimeMillis()))
        store.save("sends", all)
    }

    fun send(text: String, files: List<AgentFile>, steer: Boolean, allowBare: Boolean = false) {
        if (sending || !canAct || (steer && (!active || !guides || waitingForAnswer || syncError.isNotEmpty()))) return
        suggestion?.let(::dismissPrompt)
        suggestion = null
        predictionPending = false
        val again = unconfirmed == text
        sending = true
        sendFailed = false
        error = ""
        pause()
        val key = draftKey
        view.changed()
        sends.launch {
            try {
                if (claude) sendClaude(text, files, steer, key)
                else if (active && inputTarget != null) guideCodex(text, files, steer, key)
                else sendCodex(text, files, allowBare, key)
                mark(key, null)
                if (store.draft(key).trim() == text.trim()) store.saveDraft(key, "")
                if (SessionFiles.of(key) === files) SessionFiles.set(key, emptyList())
            } catch (failure: ConsoleError) {
                sendFailed = true
                if (!failure.reply.unknown && !again) mark(key, null)
                error = failure.message.orEmpty() + if (failure.reply.unknown) " 不确定有没有送到，请先看会话内容再决定是否重发。" else ""
            } catch (failure: CancellationException) { throw failure
            } catch (failure: Exception) {
                sendFailed = true
                error = failure.message.orEmpty()
            } finally {
                sending = false
                if (scope.coroutineContext[Job]?.isActive == true) { view.changed(); restart() }
            }
        }
    }

    private suspend fun sendClaude(text: String, files: List<AgentFile>, steer: Boolean, key: String) {
        val wasFresh = fresh
        val bound = binding
        var session = id
        var folder = project
        if (session.isEmpty() && bound != null) {
            val opened = consoleGet("agent.claude.project_open", device.args("project_id" to bound.text("project_id"),
                "main_directory" to bound.text("directory_id"), "working_directory" to bound.text("working_directory"),
                "member" to bound.text("member"), "incarnation" to bound.text("incarnation"), "request_id" to receipt(key, "open/$text")))
            folder = opened.text("id")
            session = opened.text("session")
        } else if (folder.isEmpty() || (session.isEmpty() && projectPath != dir)) {
            folder = consoleGet("agent.claude.register_project", device.args("workspace" to dir)).text("id")
        }
        if (folder.isEmpty()) throw IllegalStateException("没有收到目录编号，请更新那台设备的织域。")
        if (id.isNotEmpty() && fork) {
            session = consoleGet("agent.claude.fork", device.args("id" to folder, "session" to id)).text("session_id")
            if (session.isEmpty() || session == id) throw IllegalStateException("没有分出新会话，消息没有发送。")
        } else if (session.isEmpty()) {
            session = consoleGet("agent.claude.create", device.args("id" to folder)).text("session_id")
        } else if (id.isNotEmpty() && !managed) {
            val opened = consoleGet("agent.claude.resume", device.args("id" to folder, "session" to id)).text("session_id")
            if (opened != id) throw IllegalStateException("Claude Code 返回的会话与选择不一致。")
        }
        if (session.isEmpty()) throw IllegalStateException("没有收到会话编号，请更新那台设备的织域。")
        val branched = fork
        val settings = claudeSettings()
        if (settings.length() > 0) {
            val args = device.args("id" to folder, "session" to session)
            for (name in settings.keys()) args.put(name, settings.get(name))
            if (!consoleGet("agent.claude.configure", args).optBoolean("ok"))
                throw IllegalStateException("那台设备没有确认模型或权限设置，消息没有发送。")
        }
        mark(key, text)
        val message = device.args("id" to folder, "session" to session, "text" to text,
            "message_mode" to if (steer) "steer" else "queue")
        val sent = if (files.isEmpty()) consoleGet("agent.claude.send", message) else consoleGet("agent.claude.attach",
            message.put("files", JSONArray(files.map { jsonOf("name" to it.name, "data" to it.encoded()) })), UPLOAD_MS)
        if (sent.text("session_id") != session || sent.text("id").isEmpty()) throw IllegalStateException("没有收到发送结果，请先看会话内容再决定是否重发。")
        clearReceipt(key)
        remember()
        val label = if (steer) "引导已提交" else if (active) "已排队" else "已提交"
        modelNow?.let { currentModel = it.resolved.ifEmpty { it.slug } }
        if (settings.has("effort")) currentEffort = settings.text("effort")
        if (settings.has("mode")) mode = settings.text("mode")
        model = ""; effort = ""; permission = ""; resuming = false
        id = session
        project = folder
        projectPath = if (wasFresh) dir else projectPath
        managed = true
        fork = false
        active = true
        if (wasFresh || branched) {
            title = text.trim().lineSequence().first().take(80)
            tail = null
            loaded = false
            latest = emptyList()
            messages.clear()
            echoes.clear()
            recent = 0
            view.messages(0, emptyList())
        }
        // The first read after a write must not wait for the revision that was current before it.
        tail = tail?.let { Tail(it.source, it.after, null) }
        echoes += Echo(sent.text("id"), text + attached(files), label, "muted")
        SessionFeed.stale(device.id)
    }

    /** A restarted CLI only brings back its model, so strength and permission travel with the message. */
    private fun claudeSettings(): JSONObject {
        val out = JSONObject()
        if (!enhanced) return out
        val restart = resuming || fork
        if (model.isNotEmpty()) out.put("model", model)
        if ((effort.isNotEmpty() || model.isNotEmpty() || restart) && !effortFixed)
            out.put("effort", effortNow.ifEmpty { null } ?: JSONObject.NULL)
        val wanted = permissionNow
        if (wanted != null && (permission.isNotEmpty() || restart)) out.put("mode", wanted.native)
        return out
    }

    private fun attached(files: List<AgentFile>) = if (files.isEmpty()) "" else "\n附件：" + files.joinToString("、") { it.name }
    private fun pictures(files: List<AgentFile>) = JSONArray(files.map { it.url() })

    private suspend fun sendCodex(text: String, files: List<AgentFile>, allowBare: Boolean, key: String) {
        val permission = permissionNow?.native ?: "auto_review"
        val args = jsonOf("task" to text, "write" to (permission != "read_only"),
            "approvals_reviewer" to permission.takeIf { it != "read_only" })
        if (device.has("agent.codex.prediction.v1") && ConsoleHub.device("local")?.has("agent.codex.prediction.v1") == true)
            args.put("prompt_suggestions", true)
        val bound = binding
        if (bound != null) {
            args.put("weviar_project", bound)
            args.put("skip_git_repo_check", true)
        } else {
            args.put("workspace", dir)
            if (allowBare || id.isEmpty()) args.put("skip_git_repo_check", allowBare)
        }
        if (id.isNotEmpty()) args.put("session", jsonOf("thread_id" to id, "action" to if (fork) "fork" else "resume"))
        if (model.isNotEmpty()) args.put("model", model)
        effortNow.let { if (it.isNotEmpty()) args.put("reasoning_effort", it) }
        if (files.isNotEmpty()) args.put("inline_images", pictures(files))
        val request = receipt(key, args.toString())
        mark(key, text)
        val sent = consoleGet("agent.codex.submit", device.args().apply { for (name in args.keys()) put(name, args.get(name)) }
            .put("request_id", request), if (files.isEmpty()) 25_000 else UPLOAD_MS)
        val number = "codex_$request"
        if (sent.child("task").text("id") != number) throw IllegalStateException("收到的任务编号对不上，请在列表里核对后再发送。")
        clearReceipt(key)
        remember()
        SessionFeed.start(number, text.take(50))
        if (title.isEmpty() || fork) title = text.trim().lineSequence().first().take(50)
        if (fork) {
            id = ""
            loaded = false
            messages.clear()
            latest = emptyList()
            recent = 0
            view.messages(0, emptyList())
        }
        fork = false
        task = number
        lastGuide = null
        live = JSONObject()
        taskSeen = false
        active = true
        outcome = null
        provisional = ""
        inputTurn = ""
        inputTarget = null
        echoes.clear()
        echoes += Echo(number, text + attached(files), if (sent.text("phase") == "queued") "已排队" else "已提交", "muted")
        error = sent.child("record").text("submission_warning")
        SessionFeed.stale(device.id)
    }

    /** Queue behind the running Codex turn, or correct it right away. */
    private suspend fun guideCodex(text: String, files: List<AgentFile>, steer: Boolean, key: String) {
        val target = inputTarget ?: throw IllegalStateException("当前轮次已变化，请核对后再发送。")
        val intent = jsonOf("id" to task, "thread_id" to target.text("thread_id"), "turn_id" to target.text("turn_id"),
            "mode" to if (steer) "steer" else "queue", "message" to text, "inline_images" to pictures(files))
        val request = receipt(key, intent.toString())
        mark(key, text)
        val reply = submitInput(intent, request, if (files.isEmpty()) 25_000 else UPLOAD_MS)
        val state = reply.result.text("state")
        clearReceipt(key)
        if (state == "rejected") { mark(key, null); throw IllegalStateException(reply.result.text("error").ifEmpty { "Codex 没有接受这条消息。" }) }
        val guide = if (state == "steered") rememberGuide(target.text("turn_id"), request) else null
        echoes += Echo(request, text + attached(files), if (state == "queued") "已排队" else "引导已提交", "muted", guide)
        if (state == "queued") queued++
    }

    private fun rememberGuide(turn: String, request: String): CodexGuide {
        val known = latest.count { it.role == "user" && it.key.startsWith("$turn/") }
        val previous = lastGuide?.takeIf { it.turn == turn }?.count ?: 0
        return CodexGuide(turn, request, maxOf(1, known, previous) + 1, partial, live.text("partial_id")).also { lastGuide = it }
    }

    private suspend fun submitInput(intent: JSONObject, request: String, timeout: Long): ConsoleReply {
        var reply = consoleAsk("agent.codex.task_input", device.args().apply { for (name in intent.keys()) put(name, intent.get(name)) }
            .put("request_id", request), timeout)
        if (!reply.ok && !reply.unknown) throw ConsoleError(reply)
        if (!reply.ok || reply.result.text("state") == "unknown") reply = consoleAsk("agent.codex.task_input_status",
            device.args("id" to intent.text("id"), "thread_id" to intent.text("thread_id"), "request_id" to request))
        val expected = if (intent.text("mode") == "queue") "queued" else "steered"
        if (!reply.ok || reply.result.text("request_id") != request || reply.result.text("state") !in setOf(expected, "rejected"))
            throw IllegalStateException("未收到 Codex 的确认，请核对原会话，勿重复发送。")
        return reply
    }

    private fun receipt(key: String, intent: String): String {
        val all = store.json("receipts")
        val old = all.optJSONObject(key)?.let { AgentReceipt(it.text("intent"), it.text("id")) }
        val digest = java.security.MessageDigest.getInstance("SHA-256").digest(intent.toByteArray()).joinToString("") { "%02x".format(it) }
        val next = agentReceipt(old, digest) { hexId(24) }
        store.save("receipts", all.put(key, jsonOf("intent" to next.intent, "id" to next.id)))
        return next.id
    }
    private fun clearReceipt(key: String) { store.save("receipts", store.json("receipts").apply { remove(key) }) }

    /** Offer the same directory, agent, model and permission next time. */
    private fun remember() {
        if (dir.isEmpty()) return
        val entry = jsonOf("device" to device.id, "path" to dir, "provider" to provider, "name" to projectName,
            "binding" to binding, "model" to model, "model_name" to modelNow?.name.orEmpty(),
            "effort" to effortNow, "permission" to permissionNow?.key.orEmpty(), "at" to System.currentTimeMillis())
        val old = store.json("recents").rows("rows").filterNot {
            it.text("device") == device.id && it.text("path") == dir && it.text("provider") == provider &&
                it.child("binding").text("project_id") == binding?.text("project_id").orEmpty()
        }
        store.save("recents", jsonOf("rows" to JSONArray((listOf(entry) + old).take(12))))
    }

    /* ---- 停止、回答和管理 ---- */

    /** Run a control and read the state again. The error stays next to what caused it. */
    fun act(id: String, arguments: JSONObject, done: (String?) -> Unit) {
        if (!canAct) return done("正在核对会话状态，请稍后再试。")
        scope.launch {
            val reply = consoleAsk(id, arguments)
            done(if (reply.ok) null else reply.message + if (reply.unknown) " 结果不确定，正在重新读取状态。" else "")
            if (reply.ok || reply.unknown) {
                tail = tail?.let { Tail(it.source, it.after, null) }
                restart()
            }
        }
    }

    fun stop() {
        if (!canAct) return
        if (cancelling) return
        cancelling = true
        view.changed()
        val done: (String?) -> Unit = { failure ->
            cancelling = false
            error = failure.orEmpty()
            sendFailed = failure != null
            view.changed()
        }
        if (claude) act("agent.claude.interrupt", device.args(*ref()), done)
        else act("task.record.cancel", jsonOf("task" to taskRef, "connection" to device.connection.takeIf { !device.local }), done)
    }

    fun respond(question: JSONObject, answer: JSONObject?, done: (String?) -> Unit) {
        if (!canAct || cancelling || syncError.isNotEmpty()) return done("正在核对当前任务，请稍后再试。")
        if (pending.none { it.toString() == question.toString() }) return done("提问已变化，请重新核对。")
        val request = question.text("id")
        if (claude) return act("agent.claude.respond", device.args(*ref(), "request_id" to request, "response" to answer,
            "expected_generation" to question.text("generation").takeIf { it.isNotEmpty() }), done)
        if (!question.optBoolean("async")) return act("task.record.respond", jsonOf("task" to taskRef, "request_id" to request,
            "connection" to device.connection.takeIf { !device.local }).put("answers", answer ?: JSONObject.NULL), done)
        if (waitingForAnswer) return done("请先处理需要确认的请求。")
        if (answer == null || !active || !guides || task != question.text("task") || id != question.text("thread_id") ||
            inputTurn != question.text("turn_id")) return done("这一轮已经结束，请核对当前任务。")
        val intent = jsonOf("id" to task, "thread_id" to id, "turn_id" to inputTurn, "mode" to "answer",
            "question_id" to request, "answers" to JSONArray(question.rows("questions").map { answer.text(it.text("id")) }))
        val key = "$draftKey/answer/$task/$inputTurn/$request"
        scope.launch {
            try {
                val input = receipt(key, intent.toString())
                val result = submitInput(intent, input, 25_000).result
                clearReceipt(key)
                if (result.text("state") == "steered") {
                    if (inputTurn == intent.text("turn_id") && latest.none { it.input == input }) {
                        val text = question.rows("questions").joinToString("\n\n") { it.text("question") + "\n" + answer.text(it.text("id")).trim() }
                        echoes += Echo(input, text, "回答已提交", "good", rememberGuide(inputTurn, input))
                    }
                    done(null)
                } else done(result.text("error").ifEmpty { "Codex 没有接受回答。" })
            } catch (failure: CancellationException) { throw failure
            } catch (failure: Exception) { done(failure.message ?: "提交回答失败。") }
            restart()
        }
    }
}
