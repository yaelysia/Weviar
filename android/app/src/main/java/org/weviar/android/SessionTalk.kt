package org.weviar.android

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.delay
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
    class Echo(val id: String, val text: String, var label: String, var tone: String)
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
    var before: Any? = null; private set
    var live = JSONObject(); private set
    var pending: List<JSONObject> = emptyList(); private set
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
    private var idle = 0
    private var inputTurn = ""
    private var inputTarget: JSONObject? = null
    private var receiptReads = 0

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
        if (job?.isActive == true) return
        if (fresh) return
        job = scope.launch { follow() }
    }
    fun pause() { job?.cancel(); job = null }
    fun restart() { pause(); idle = 0; resume() }

    private suspend fun follow() {
        var failures = 0
        while (true) {
            val wait = try {
                val next = when {
                    !device.online -> { syncError = "${device.name} 现在连不上，恢复连接后会继续更新。"; view.changed(); 5_000L }
                    task.isNotEmpty() && (active || unsure || id.isEmpty() || !taskSeen) -> stepTask()
                    id.isNotEmpty() -> stepThread()
                    else -> return
                }
                failures = 0
                if (device.online && syncError.isNotEmpty()) { syncError = ""; view.changed() }
                next
            } catch (failure: CancellationException) {
                throw failure
            } catch (failure: Exception) {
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
        if (!loaded) {
            read()
            return if (following && loaded) 0 else 2_000
        }
        if (following) return stepLive()
        read(background = true)
        if (provisional.isNotEmpty()) return 1_500
        return if (running) 3_000 else if (claude) 6_000 else 12_000
    }

    /* ---- 历史 ---- */

    private class History(val rows: List<AgentMessage>, val cursor: Any?, val reset: Boolean, val running: Boolean,
        val title: String, val path: String, val tail: Tail?)

    private suspend fun history(cursor: Any?): History {
        if (!claude) {
            if (account.isEmpty()) account = consoleGet("agent.codex.sessions", device.args("limit" to 1)).text("owner_account")
            val data = consoleGet("agent.codex.history", device.args("thread_id" to id, "owner_account" to account,
                "cursor" to cursor, "limit" to 5))
            val thread = data.child("thread")
            if (thread.text("thread_id") != id) throw IllegalStateException("运行账户或工作目录已经变化，请从列表里重新打开。")
            val turns = data.rows("turns")
            return History(turns.flatMap { turn ->
                turn.rows("messages").mapIndexed { i, row ->
                    AgentMessage(row.text("role"), row.text("text"), turn.text("id").let { if (it.isEmpty()) "" else "$it/$i" })
                }
            }, data.opt("next_cursor").takeUnless { it == null || it == JSONObject.NULL }, false,
                turns.lastOrNull()?.text("status") == "inProgress" || agentWorking(thread.text("status")),
                thread.text("title"), thread.text("workspace"), null)
        }
        if (project.isEmpty()) findProject()
        val from = cursor as? JSONObject
        var data = consoleGet("agent.claude.messages", device.args(*ref(), "before" to from?.opt("before"), "source" to from?.text("source")))
        // A run of tool calls can fill the newest page without any text. Look a little further back.
        var tries = 0
        while (from == null && data.rows("messages").isEmpty() && data.optLong("before") > 0 && tries++ < 3) {
            val older = consoleGet("agent.claude.messages", device.args(*ref(), "before" to data.optLong("before"), "source" to data.text("source")))
            if (older.optBoolean("reset") || older.text("source") != data.text("source")) { data = older; break }
            data.put("before", older.opt("before")).put("messages", older.opt("messages"))
        }
        // A session started here can have messages before its log file exists.
        if (from == null && managed && data.text("source").isEmpty() && data.rows("messages").isEmpty())
            data = consoleGet("agent.claude.state", device.args(*ref()))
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
        for (item in consoleGet("agent.claude.projects", device.args()).rows("projects")) {
            val found = consoleGet("agent.claude.sessions", device.args("id" to item.text("id"))).rows("sessions")
                .find { it.text("session_id") == id } ?: continue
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
        if (!background) { reading = true; view.changed() }
        try {
            val page = history(null)
            if (page.title.isNotEmpty()) title = page.title
            if (page.path.isNotEmpty()) dir = page.path
            running = page.running
            // The native log can lag behind the task. Do not drop an answer that is already here.
            if (provisional.isNotEmpty() && page.rows == latest && receiptReads++ < 12) return
            val changed = provisional.isNotEmpty() || page.rows != latest || !loaded || page.reset
            val answered = provisional.isNotEmpty()
            provisional = ""
            if (changed) show(page, background)
            if (answered) echoes.clear()
            latest = page.rows
            loaded = true
        } finally {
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
        scope.launch {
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

    private suspend fun stepLive(): Long {
        val old = tail
        val data = consoleGet("agent.claude.live", device.args(*ref(), "after" to (old?.after ?: 0L),
            "source" to old?.source, "revision" to old?.revision))
        if (data.text("session_id") != id) throw IllegalStateException("Claude Code 会话已变化，请重新打开。")
        if (tail !== old) return 200
        val phase = data.text("phase")
        val was = active
        queued = data.optInt("queued")
        pending = data.rows("pending")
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
        val next = data.optJSONObject("tail")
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
        } else if (was && !active || echoes.isNotEmpty() && !active) read(background = true)
        if (lastText != null && lastText == data.text("partial")) data.put("partial", "")
        live = data
        error = if (phase == "error") data.text("error").ifEmpty { "Claude Code 异常停止。" } else error.takeIf { sendFailed }.orEmpty()
        view.changed()
        if (active) {
            idle = 0
            return if (pending.isNotEmpty()) 1_200 else if (tail?.revision != null) 400 else 900
        }
        if (was) SessionFeed.stale(device.id)
        return listOf(1_000L, 2_500L).getOrElse(idle++) { 6_000L }
    }

    /* ---- Codex ---- */

    private suspend fun stepTask(): Long {
        val data = if (panel) consoleGet("agent.codex.task_progress", device.args("id" to task))
            else consoleGet("task.record.get", jsonOf("task" to taskRef)).child("record")
        if (data.text("id") != task) throw IllegalStateException("收到的任务编号对不上。")
        taskSeen = true
        unsure = false
        if (dir.isEmpty()) dir = data.text("cwd").ifEmpty { data.text("workspace") }
        val phase = data.text("phase")
        active = taskOpen(phase)
        pending = data.rows("pending")
        cancelling = active && data.optBoolean("cancel_requested")
        val input = data.optJSONObject("live_input")?.takeIf {
            phase in setOf("running", "waiting_input") && !cancelling && it.text("turn_id").isNotEmpty() &&
                it.text("thread_id") == data.text("codex_session_id")
        }
        val turn = inputTurn
        inputTarget = input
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
        val thread = data.text("codex_session_id")
        // A failed or stopped task leaves a session that can go on. Without it the next message would start another one.
        val resumable = !active && runCatching { JSONObject(parts.firstOrNull() ?: "{}") }.getOrNull()?.optBoolean("resumable") == true
        if (id.isEmpty() && thread.isNotEmpty() &&
            (input != null && turn.isNotEmpty() && turn != inputTurn || phase == "complete" || resumable)) id = thread
        if (input != null && turn.isNotEmpty() && turn != inputTurn) {
            // A queued message started another turn, so the previous answer is now in the history.
            echoes.removeAll { it.id !in input.strings("queued") }
            read(background = loaded)
        }
        if (!active) {
            inputTurn = ""
            inputTarget = null
            provisional = if (phase == "complete") parts.getOrNull(1) ?: parts.firstOrNull().orEmpty() else ""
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
        if (sending) return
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
        var reply = consoleAsk("agent.codex.task_input", device.args().apply { for (name in intent.keys()) put(name, intent.get(name)) }
            .put("request_id", request), if (files.isEmpty()) 25_000 else UPLOAD_MS)
        if (!reply.ok && !reply.unknown) throw ConsoleError(reply)
        if (!reply.ok || reply.result.text("state") == "unknown") reply = consoleAsk("agent.codex.task_input_status",
            device.args("id" to task, "thread_id" to target.text("thread_id"), "request_id" to request))
        val state = reply.result.text("state")
        if (state !in setOf("queued", "steered", "rejected")) throw IllegalStateException("未收到 Codex 的确认，请核对会话内容后再决定是否重发。")
        clearReceipt(key)
        if (state == "rejected") { mark(key, null); throw IllegalStateException(reply.result.text("error").ifEmpty { "Codex 没有接受这条消息。" }) }
        echoes += Echo(request, text + attached(files), if (state == "queued") "已排队" else "引导已提交", "muted")
        if (state == "queued") queued++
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

    fun respond(request: String, answer: JSONObject?, done: (String?) -> Unit) {
        if (claude) act("agent.claude.respond", device.args(*ref(), "request_id" to request, "response" to answer), done)
        else act("task.record.respond", jsonOf("task" to taskRef, "request_id" to request,
            "connection" to device.connection.takeIf { !device.local }).put("answers", answer ?: JSONObject.NULL), done)
    }
}
