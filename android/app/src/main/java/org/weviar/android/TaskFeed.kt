package org.weviar.android

import android.app.Dialog
import android.widget.LinearLayout
import org.json.JSONObject

/** One background task on the device that owns it. The reference is passed back unchanged. */
internal class TaskItem(val device: ConsoleDevice, row: JSONObject, val title: String) {
    val reference: JSONObject = row.child("task")
    val record: JSONObject = row.child("record")
    val id: String = reference.text("id")
    val kind: String = reference.text("kind")
    val phase: String = row.text("phase")
    val operations: List<String> = row.strings("operations")
    val streams: List<String> = row.strings("streams")
    val message: String = record.text("message").ifEmpty { record.text("error") }
    val time: Long = (record.optDouble("created", 0.0).takeIf { it.isFinite() }?.times(1000) ?: 0.0).toLong()
        .takeIf { it > 0 } ?: parseTime(record.text("created_at"))
    val key: String get() = "${device.id}/$kind/$id"
    val busy: Boolean get() = jobBusy(phase)
}

internal fun taskKind(kind: String): String = when (kind) {
    "command" -> "后台命令"; "transfer" -> "文件复制"; "management" -> "安装和更新"; "github" -> "GitHub 事件"
    "codex" -> "Codex"; else -> kind
}

/**
 * Commands, copies and installs on every device the chosen computer reaches. Codex and Claude Code
 * work is listed under sessions and is not repeated here.
 */
internal object TaskFeed {
    private class Source(var device: ConsoleDevice, val kind: String) {
        var rows: List<TaskItem> = emptyList()
        var error = ""
        var at = 0L
        var loading = false
        var next: Any? = null
    }

    private val kinds = listOf("command", "transfer", "management")
    private val sources = LinkedHashMap<String, Source>()
    private val listeners = LinkedHashSet<() -> Unit>()
    private val waiting = LinkedHashMap<Source, () -> Unit>()
    private var running = 0
    private var epoch = 0
    /** An installed update of the node itself has no task record. Its phase comes from the status. */
    var updates: Map<String, Pair<String, String>> = emptyMap(); private set

    fun observe(listener: () -> Unit) { listeners.add(listener) }
    fun removeObserver(listener: () -> Unit) { listeners.remove(listener); if (listeners.isEmpty()) waiting.clear() }
    private fun changed() = listeners.toList().forEach { it() }

    fun reset() { epoch++; waiting.clear(); running = 0; sources.clear(); updates = emptyMap() }

    private fun next() {
        while (running < 2) {
            val source = waiting.keys.firstOrNull() ?: return
            waiting.remove(source)?.invoke()
        }
    }

    fun update(device: ConsoleDevice, phase: String, message: String) {
        val value = if (jobBusy(phase)) phase to message else null
        if (updates[device.id] == value) return
        updates = if (value == null) updates - device.id else updates + (device.id to value)
        changed()
    }

    /** Devices with something running are read often, the rest about twice a minute. */
    fun refresh(force: Boolean = false, only: String? = null) {
        if (!ConsoleHub.ready) return
        val now = System.currentTimeMillis()
        val known = HashSet<String>()
        for (device in ConsoleHub.devices) {
            if (device.phone || !device.has("node.task-access.v1")) continue
            for (kind in kinds) {
                val key = "${device.identity}/$kind"
                known += key
                val source = sources.getOrPut(key) { Source(device, kind) }
                source.device = device
                if (!device.online || source.loading || (only != null && only != device.id)) continue
                val wait = if (source.rows.any { it.busy }) 4_000 else 30_000
                if (force || now - source.at > wait) read(source)
            }
        }
        sources.keys.retainAll(known)
        waiting.keys.retainAll(sources.values)
    }

    private fun read(source: Source, more: Boolean = false) {
        if (source in waiting) return
        val ticket = epoch
        waiting[source] = {
            // Leaving the page discards the queue. Only running reads have a callback to clear this flag.
            source.loading = true
            running++
            ConsoleHub.call("task.record.list", jsonOf("owner_device" to source.device.id, "kind" to source.kind, "limit" to 30,
                "cursor" to if (more) source.next else null, "connection" to source.device.connection.ifEmpty { null })) { reply ->
                if (ticket != epoch) return@call
                running--
                source.loading = false
                source.at = System.currentTimeMillis()
                source.error = if (reply.ok) "" else reply.message
                if (reply.ok) {
                    val rows = reply.result.rows("tasks").map { TaskItem(source.device, it, title(it)) }
                    source.rows = if (more) (source.rows + rows).distinctBy { it.id } else rows
                    source.next = reply.result.opt("next_cursor").takeUnless { it == null || it == JSONObject.NULL }
                }
                next()
                changed()
            }
        }
        next()
    }

    fun more() { sources.values.filter { it.next != null && !it.loading && it.device.online }.forEach { read(it, true) }; changed() }
    val hasMore: Boolean get() = sources.values.any { it.next != null }
    val loading: Boolean get() = sources.values.any { it.loading }
    val failed: List<Pair<String, String>> get() = sources.values.filter { it.error.isNotEmpty() }
        .map { "${it.device.name} 的${taskKind(it.kind)}" to it.error }

    fun rows(): List<TaskItem> = sources.values.flatMap { it.rows }.distinctBy { it.key }.sortedByDescending { it.time }

    private fun title(row: JSONObject): String {
        val record = row.child("record")
        return when (row.child("task").text("kind")) {
            "management" -> {
                val name = when (record.text("category")) { "claude-code" -> "Claude Code"; "codex" -> "Codex"; "power" -> "电源"; else -> record.text("category") }
                when (record.text("action")) {
                    "install" -> "安装 $name"; "update" -> "更新 $name"; "install-sdk" -> "安装 Claude Agent SDK"
                    else -> name + (powerName(record.text("action")).takeIf { it.isNotEmpty() }?.let { "：$it" } ?: "")
                }
            }
            "transfer" -> record.text("name").ifEmpty { "文件复制" }
            else -> started(row.child("task").text("id")).ifEmpty { "后台命令" }
        }
    }

    /** The owner does not list the command text. The phone remembers what it started itself. */
    private var store: ConsoleStore? = null
    fun open(store: ConsoleStore) { if (this.store == null) this.store = store }
    private fun started(id: String): String = store?.json("commands")?.optJSONObject(id)?.text("text").orEmpty()
    fun start(id: String, command: String) {
        val saved = store?.json("commands") ?: return
        saved.put(id, jsonOf("text" to command.trim().lineSequence().first().take(120), "at" to System.currentTimeMillis()))
        saved.keys().asSequence().toList().sortedByDescending { saved.child(it).optLong("at") }.drop(60).forEach { saved.remove(it) }
        store?.save("commands", saved)
    }
}

/** State, output and cancellation of one task. It keeps reading until the task has ended. */
internal class TaskSheet(private val page: ConsoleActivity, private val device: ConsoleDevice, private val reference: JSONObject,
                         private val title: String) {
    private val ui = page.ui
    private val state = ui.column()
    private val output = ui.column()
    private val actions = ui.column()
    private var dialog: Dialog? = null
    private var phase = ""
    private var stream = ""
    private var streams: List<String> = emptyList()
    private var shown = StringBuilder()
    private var offset = 0L
    private var reading = false
    private var fetched = false
    private var record = JSONObject()
    private var operations: List<String> = emptyList()
    private val clock = Runnable { poll() }

    fun open() {
        val body = ui.column()
        body.addView(state)
        body.addView(output)
        body.addView(actions)
        dialog = ui.sheet(title, body).apply { setOnDismissListener { state.removeCallbacks(clock) } }
        state.addView(ui.note("正在读取…"))
        poll()
    }

    private val open: Boolean get() = dialog?.isShowing == true

    private fun poll() {
        if (!open) return
        page.call("task.record.get", jsonOf("task" to reference)) { reply ->
            if (!open) return@call
            if (reply.ok) {
                record = reply.result.child("record").takeIf { it.length() > 0 } ?: reply.result
                phase = reply.result.text("phase").ifEmpty { record.text("phase") }
                operations = reply.result.strings("operations")
                val next = reply.result.strings("streams")
                if (next.isNotEmpty() && next != streams) { streams = next; if (stream !in next) pick(next.first()) }
                TaskFeed.refresh(only = device.id)
            }
            draw(if (reply.ok) "" else reply.message)
            if (stream.isNotEmpty()) read()
            if (!reply.ok || jobBusy(phase) || phase == "unknown") state.postDelayed(clock, if (reply.ok) 2_500 else 6_000)
        }
    }

    private fun draw(error: String) {
        state.redraw(listOf(phase, error, record.toString())) {
            addView(ui.row().apply {
                addView(ui.deviceTag(device), grow())
                addView(ui.badge(jobName(phase).ifEmpty { "未知" }, jobTone(phase)))
            })
            val facts = listOfNotNull(
                record.text("message").ifEmpty { record.text("error") }.takeIf { it.isNotEmpty() },
                record.opt("exit_code").takeUnless { it == null || it == JSONObject.NULL }?.let { "退出码 $it" },
                place(record.child("source"))?.let { "从 $it" }, place(record.child("destination"))?.let { "到 $it" },
                record.text("version").takeIf { it.isNotEmpty() },
            )
            for (fact in facts) addView(ui.note(fact), fill(ui.dp(6)))
            if (phase == "unknown") addView(ui.note("暂时不能确认结果。会继续查询原任务，不会重新执行。", "warning"), fill(ui.dp(6)))
            if (error.isNotEmpty()) addView(ui.note("没有读到最新状态，正在重试。$error", "warning"), fill(ui.dp(6)))
        }
        actions.redraw(listOf("cancel" in operations && jobBusy(phase))) {
            if ("cancel" in operations && jobBusy(phase)) addView(ui.button("停止任务", danger = true) { cancel() }, fill(ui.dp(12)))
            addView(ui.diagnosis(listOf("设备" to device.id, "任务" to reference.text("id"), "账户" to reference.text("owner_account"))), fill(ui.dp(8)))
        }
    }

    private fun place(value: JSONObject): String? {
        val path = value.text("path").ifEmpty { return null }
        return listOf(value.text("name"), path).filter { it.isNotEmpty() }.joinToString(" · ")
    }

    private fun pick(next: String) {
        stream = next
        shown = StringBuilder()
        offset = 0
        fetched = false
        drawOutput("")
        read()
    }

    private fun read() {
        if (reading || !open || stream.isEmpty()) return
        reading = true
        val wanted = stream
        // Command output is a byte range that keeps growing, copy results are pages, and logs are only a tail.
        val command = reference.text("kind") == "command"
        val pages = wanted == "results"
        page.call("task.record.output", jsonOf("task" to reference, "stream" to wanted,
            "offset" to if ((command || pages) && offset > 0) offset else null, "limit" to if (command) 32_768 else null)) { reply ->
            reading = false
            // Another output was chosen while this one was on its way.
            if (stream != wanted) return@call read()
            if (!open) return@call
            fetched = true
            var more = false
            if (reply.ok) when {
                command -> {
                    shown.append(reply.result.text("data"))
                    offset = reply.result.optLong("next_offset", offset)
                    more = reply.result.optBoolean("more")
                }
                pages -> {
                    if (offset == 0L) shown = StringBuilder()
                    reply.result.rows("entries").forEach { shown.append(it.text("name")).append("  ").append(it.text("message")).append('\n') }
                    val next = reply.result.optLong("next", 0)
                    more = next > offset
                    // The list is read again from the start while the copy is still adding to it.
                    offset = if (more) next else 0
                }
                else -> shown = StringBuilder(reply.result.text("text"))
            }
            if (more && shown.length < 200_000) read()
            drawOutput(if (reply.ok) "" else reply.message)
        }
    }

    private fun drawOutput(error: String) = output.redraw(listOf(stream, shown.length, error, streams, fetched, jobBusy(phase))) {
        val names = mapOf("stdout" to "输出", "stderr" to "错误输出", "results" to "逐个文件", "log" to "日志", "result" to "结果", "events" to "过程")
        addView(ui.chips(*streams.map { name -> ui.chip(names[name] ?: name, name == stream) { if (name != stream) pick(name) } }.toTypedArray()), fill(ui.dp(12)))
        when {
            error.isNotEmpty() -> addView(ui.note("没有读到内容。$error", "warning"), fill(ui.dp(8)))
            shown.isEmpty() -> addView(ui.note(if (!fetched) "正在读取…" else if (jobBusy(phase)) "还没有内容。" else "没有内容。"), fill(ui.dp(8)))
            else -> {
                val text = shown.toString()
                if (text.length > 60_000) addView(ui.note("只显示最近的内容。"), fill(ui.dp(8)))
                addView(ui.code(text.takeLast(60_000).trimEnd()), fill(ui.dp(8)))
                addView(ui.button("复制") { ui.copy(names[stream] ?: "内容", text) }, fill(ui.dp(8)))
            }
        }
    }

    private fun cancel() = ui.confirm("停止这个任务？", if (reference.text("kind") == "transfer") "已经复制的文件会保留。" else "正在运行的命令会被结束。",
        "停止任务", true) {
        page.call("task.record.cancel", jsonOf("task" to reference, "connection" to ConsoleHub.device(device.id)?.connection?.ifEmpty { null })) { reply ->
            if (reply.ok || reply.unknown) ui.toast(if (reply.ok) "已请求停止" else "没有收到结果，正在查询原任务") else ui.tell("没有停止", reply.message)
            state.removeCallbacks(clock)
            poll()
        }
    }
}
