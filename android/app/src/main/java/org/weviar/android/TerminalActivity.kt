package org.weviar.android

import android.app.Activity
import android.content.Intent
import android.graphics.Paint
import android.graphics.Typeface
import android.os.Bundle
import android.text.SpannableString
import android.text.Spanned
import android.text.style.BackgroundColorSpan
import android.text.style.ForegroundColorSpan
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONObject

/**
 * A persistent terminal on another device. The device keeps the screen; the phone reads it and
 * queues input. Leaving the page changes nothing there.
 */
class TerminalActivity : ConsoleActivity() {
    private lateinit var screen: UiScreen
    private lateinit var output: TextView
    private lateinit var vertical: ScrollView
    private lateinit var input: EditText
    private lateinit var notice: LinearLayout
    private lateinit var keys: LinearLayout
    private lateinit var send: View
    private lateinit var deviceId: String
    private lateinit var session: String
    private var account = ""
    private var name = ""
    private var known: ConsoleDevice? = null
    private var text = ""
    private var row = 0
    private var col = 0
    private var revision = -1L
    private var rows = 0
    private var cols = 0
    private var attached = false
    private var closed = false
    private var error = ""
    private var control = false
    private var clearing = false
    private var sized = false
    private var reading = false
    private var writing = false
    private var lastWrite = 0L
    private var lastChange = 0L
    private val queue = ArrayDeque<String>()
    private val poll = Runnable { read() }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        deviceId = intent.getStringExtra(DEVICE).orEmpty()
        session = intent.getStringExtra(SESSION).orEmpty()
        account = intent.getStringExtra(ACCOUNT).orEmpty()
        name = intent.getStringExtra(NAME).orEmpty()
        known = ConsoleHub.device(deviceId)
        screen = ui.screen(known?.name ?: name, " ", onRefresh = { ConsoleHub.refresh(force = true); read() }, onBack = { goBack() })
        val head = screen.root.getChildAt(0) as LinearLayout
        head.addView(ui.iconButton("more", "更多操作") { menu() })
        screen.root.removeView(screen.scroll)
        notice = ui.column().apply { setPadding(ui.dp(16), 0, ui.dp(16), ui.dp(8)) }
        screen.root.addView(notice)
        output = ui.text("", TEXT, ui.colors.text).apply {
            typeface = Typeface.MONOSPACE
            setLineSpacing(0f, 1f)
            setTextIsSelectable(true)
            layoutParams = ViewGroup.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        }
        val wide = HorizontalScrollView(this).apply { isHorizontalScrollBarEnabled = false; isFillViewport = true; addView(output) }
        vertical = ScrollView(this).apply {
            background = ui.rounded(ui.colors.surface, 0)
            setPadding(ui.dp(PADDING), ui.dp(PADDING), ui.dp(PADDING), ui.dp(PADDING))
            clipToPadding = false
            addView(wide)
        }
        screen.root.addView(vertical, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        keys = ui.column().apply { setPadding(ui.dp(10), ui.dp(8), ui.dp(10), 0) }
        screen.root.addView(keys)
        val line = ui.row().apply { setPadding(ui.dp(12), ui.dp(8), ui.dp(12), ui.dp(10)) }
        input = ui.field("输入命令", state?.getString("input").orEmpty(), 4) { typed(it) }.apply {
            typeface = Typeface.MONOSPACE
            imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
            setHorizontallyScrolling(false)
        }
        line.addView(input, grow())
        send = ui.button("发送", primary = true) { submit() }
        line.addView(send, wrap(ui.dp(8)))
        screen.root.addView(line)
        AndroidNavigation.setDetailContent(this, screen.root)
        vertical.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> if (!sized) vertical.post { fit(false) } }
        draw()
    }

    override fun onSaveInstanceState(state: Bundle) { state.putString("input", input.text.toString()); super.onSaveInstanceState(state) }
    override fun onResume() { super.onResume(); schedule(0) }
    override fun onPause() { main.removeCallbacks(poll); super.onPause() }

    private var usable = false
    override fun consoleChanged() {
        if (!::send.isInitialized) return
        val current = ConsoleHub.device(deviceId)
        if (known != null && ConsoleHub.ready && known?.sameOwner(current) != true) {
            queue.clear()
            ui.toast("设备或执行账户已变化，请重新打开终端")
            finish()
            return
        }
        if (known == null || known?.sameOwner(current) == true) known = current
        val next = ConsoleHub.ready && current?.online == true
        if (!next) queue.clear()
        if (next && !usable) schedule(0)
        usable = next
        draw()
    }

    private fun args(vararg extra: Pair<String, Any?>): JSONObject =
        (known ?: ConsoleDevice(deviceId, name)).args("session_id" to session, "owner_account" to account, *extra)

    private fun schedule(delay: Long) {
        main.removeCallbacks(poll)
        if (visible && !closed) main.postDelayed(poll, delay)
    }

    private fun read() {
        if (reading || closed || !ConsoleHub.ready || known?.online != true) return schedule(2_000)
        reading = true
        call("terminal.session.read", args(), 12_000) { reply ->
            reading = false
            val now = System.currentTimeMillis()
            if (reply.ok) {
                error = ""
                val value = reply.result
                val next = value.optLong("revision")
                if (next != revision) lastChange = now
                revision = next
                text = value.text("text")
                row = value.child("cursor").optInt("row")
                col = value.child("cursor").optInt("col")
                rows = value.optInt("rows")
                cols = value.optInt("cols")
                attached = value.optBoolean("attached")
                closed = value.optBoolean("output_closed")
                if (!sized) fit(false)
            } else error = reply.message
            draw()
            // Fast while something answers, slow when the screen has been still for a while.
            schedule(when {
                !reply.ok -> 4_000
                now - lastWrite < 4_000 -> 300
                now - lastChange < 15_000 -> 900
                else -> 2_500
            })
        }
    }

    private var shown: Any? = null
    private fun draw() {
        val state = when {
            closed -> "已经结束"
            !ConsoleHub.ready -> entryLine()
            known?.online != true -> "设备离线，恢复后自动继续"
            revision < 0 -> "正在读取画面…"
            else -> listOf("终端 ${session.take(8)}", if (attached) "电脑上也开着" else "", "$cols×$rows").filter { it.isNotEmpty() }.joinToString(" · ")
        }
        screen.title.text = known?.name ?: name
        screen.subtitle?.text = state
        val writable = !closed && ConsoleHub.ready && known?.online == true
        send.isEnabled = writable
        notice.redraw(listOf(closed, error)) {
            if (closed) addView(ui.note("里面的程序已经退出，下面是最后的画面。"))
            else if (error.isNotEmpty()) addView(ui.note("没有读到最新画面，正在重试。$error", "warning"))
        }
        keys.redraw(listOf(control, writable)) {
            if (closed) return@redraw
            fun key(label: String, value: String) = ui.chip(label) { push(value) }.also { enable(it, writable) }
            addView(ui.chips(key("回车", "\r"), key("Esc", "\u001b"), key("Tab", "\t"),
                ui.chip("Ctrl", control) { control = !control; draw() }.also { enable(it, writable); it.contentDescription = "Ctrl，点亮后输入一个字母发送组合键" },
                key("Ctrl+C", "\u0003"), key("↑", "\u001b[A"), key("↓", "\u001b[B"), key("←", "\u001b[D"), key("→", "\u001b[C"),
                key("退格", "\u007f"), key("Ctrl+D", "\u0004"), key("Home", "\u001b[H"), key("End", "\u001b[F"),
                key("PgUp", "\u001b[5~"), key("PgDn", "\u001b[6~")))
        }
        val stamp = listOf(revision, text, row, col, closed)
        if (stamp == shown) return
        shown = stamp
        val (value, cursor) = terminalCursor(text, row, col)
        output.text = SpannableString(value).apply {
            if (!closed && cursor < value.length) {
                val end = cursor + Character.charCount(value.codePointAt(cursor))
                setSpan(BackgroundColorSpan(ui.colors.accent), cursor, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
                setSpan(ForegroundColorSpan(ui.colors.onAccent), cursor, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            }
        }
        output.post { follow(cursor) }
    }

    /** Keep the cursor line in view, also when the keyboard takes half of the page. */
    private fun follow(offset: Int) {
        val layout = output.layout ?: return
        val line = layout.getLineForOffset(offset.coerceIn(0, output.text.length))
        val bottom = layout.getLineBottom(line)
        val height = vertical.height - vertical.paddingTop - vertical.paddingBottom
        if (bottom > vertical.scrollY + height || layout.getLineTop(line) < vertical.scrollY) vertical.scrollTo(0, (bottom - height).coerceAtLeast(0))
    }

    private fun enable(view: View, value: Boolean) { view.isEnabled = value; view.alpha = if (value) 1f else .5f }

    private fun typed(value: String) {
        if (clearing || !control || value.isEmpty()) return
        val code = controlKey(value.last())
        control = false
        clearing = true
        input.setText(value.dropLast(1))
        input.setSelection(input.text.length)
        clearing = false
        if (code == null) ui.toast("这个按键没有对应的 Ctrl 组合") else push(code)
        draw()
    }

    private fun submit() {
        if (closed || !usable) return ui.toast("恢复连接后再输入")
        val value = input.text.toString()
        clearing = true
        input.setText("")
        clearing = false
        // A terminal takes carriage return for Enter, also between pasted lines.
        push(value.replace("\r\n", "\n").replace('\n', '\r') + "\r")
    }

    private fun push(value: String) {
        if (closed || !usable) return ui.toast("恢复连接后再输入")
        queue.addAll(terminalChunks(value))
        flush()
    }

    /** One write at a time keeps the order. A lost answer stops the queue; repeating could type it twice. */
    private fun flush() {
        if (writing) return
        if (closed || !ConsoleHub.ready || known?.sameOwner(ConsoleHub.device(deviceId)) != true) {
            queue.clear()
            return
        }
        val next = queue.removeFirstOrNull() ?: return
        writing = true
        lastWrite = System.currentTimeMillis()
        call("terminal.session.write", args("input" to next), 12_000) { reply ->
            writing = false
            lastWrite = System.currentTimeMillis()
            if (reply.ok) flush() else {
                queue.clear()
                if (reply.unknown) ui.toast("没有收到结果，输入可能已经送到。先看画面再继续。")
                else {
                    ui.toast("没有送到：${reply.message}")
                    if (input.text.isEmpty() && next.length > 1 && !next.startsWith("\u001b")) {
                        clearing = true
                        input.setText(next.trimEnd('\r'))
                        input.setSelection(input.text.length)
                        clearing = false
                    }
                }
            }
            schedule(120)
        }
    }

    /** A viewer on a computer sees the new size too, so an attached terminal is only fitted on request. */
    private fun fit(asked: Boolean) {
        if (vertical.width == 0 || cols == 0 || closed) return
        if (!asked && (sized || attached)) { sized = true; return }
        sized = true
        val (nextRows, nextCols) = phoneTerminal(vertical.width, vertical.height)
        if (nextRows == rows && nextCols == cols) return
        call("terminal.session.resize", args("rows" to nextRows, "cols" to nextCols), 12_000) { reply ->
            if (!reply.ok && asked) ui.toast(reply.message)
            schedule(0)
        }
    }

    private fun menu() = ui.choose("终端 ${session.take(8)}", listOf(
        UiChoice("适应手机屏幕", if (attached) "电脑上打开的窗口也会跟着变" else "按现在的画面大小重新排列", "phone", enabled = !closed) { fit(true) },
        UiChoice("复制画面内容", icon = "copy") { ui.copy("画面内容", text.trimEnd()) },
        UiChoice("后台活动", icon = "tasks") { openPage(ActivitiesActivity::class.java) },
        UiChoice("结束终端", "里面正在运行的程序会退出", "trash", enabled = ConsoleHub.ready && !closed, danger = true) {
            endTerminal(known ?: return@UiChoice, session, account) { closed = true; finish() }
        },
    ))

    companion object {
        private const val DEVICE = "device"
        private const val SESSION = "session"
        private const val ACCOUNT = "account"
        private const val NAME = "name"
        private const val PADDING = 10
        private const val TEXT = 12.5f

        internal fun intent(activity: Activity, device: ConsoleDevice, session: String, account: String): Intent =
            Intent(activity, TerminalActivity::class.java).putExtra(DEVICE, device.id).putExtra(SESSION, session)
                .putExtra(ACCOUNT, account).putExtra(NAME, device.name)

        /** Rows and columns that fill the given area with this page's font. */
        internal fun ConsoleActivity.phoneTerminal(width: Int, height: Int): Pair<Int, Int> {
            val paint = Paint().apply { typeface = Typeface.MONOSPACE; textSize = TEXT * resources.displayMetrics.scaledDensity }
            val edge = ui.dp(PADDING) * 2
            return terminalSize(width - edge, height - edge, paint.measureText("M"), paint.fontMetrics.run { bottom - top })
        }
    }
}

internal fun ConsoleActivity.endTerminal(device: ConsoleDevice, session: String, account: String, done: () -> Unit) =
    ui.confirm("结束终端", "结束 ${device.name} 上的终端 ${session.take(8)}？里面正在运行的程序会退出。", "结束终端", true) {
        call("terminal.session.close", device.args("session_id" to session, "owner_account" to account)) { reply ->
            if (reply.ok) done() else if (reply.unknown) ui.toast("没有收到结果，请刷新列表核对") else ui.tell("没有完成", reply.message)
        }
    }

/** Create a terminal in a folder and open it. Windows computers may offer several WSL systems. */
internal fun ConsoleActivity.newTerminal(device: ConsoleDevice, folder: String = "") {
    fun create(wsl: String?) {
        val size = resources.displayMetrics
        val (rows, cols) = with(TerminalActivity) { phoneTerminal(size.widthPixels, (size.heightPixels * .62f).toInt()) }
        ui.toast("正在新建终端…")
        call("terminal.session.create", device.args("rows" to rows, "cols" to cols, "cwd" to folder.ifEmpty { null }, "wsl_distribution" to wsl)) { reply ->
            val id = reply.result.child("session").text("id")
            when {
                reply.ok && id.isNotEmpty() -> startActivity(TerminalActivity.intent(this, device, id, reply.result.text("owner_account")))
                reply.unknown -> ui.tell("没有收到结果", "终端可能已经建好。请先刷新终端列表，没有再新建。")
                else -> ui.tell("没有新建终端", reply.message)
            }
        }
    }
    if (!device.has("terminal.wsl.v1") || folder.isNotEmpty()) return create(null)
    call("terminal.shells.list", device.args()) { reply ->
        val systems = reply.result.strings("wsl_distributions")
        if (!reply.ok || systems.isEmpty()) return@call create(null)
        val ready = reply.result.optBoolean("persistent_wsl")
        ui.choose("打开哪种终端", listOf(UiChoice("Windows PowerShell", icon = "terminal") { create(null) }) + systems.map { system ->
            UiChoice("WSL $system", if (ready) "" else "更新这台设备的织域后才能使用", "terminal", enabled = ready) { create(system) }
        })
    }
}

/** Short commands, persistent terminals and commands that keep running. */
internal class TerminalPanel(page: DeviceActivity) : DevicePanel(page) {
    private val runBox = ui.column()
    private val result = ui.column()
    private val listBox = ui.column()
    private val tasks = ui.column()
    private lateinit var command: EditText
    private val draftKey = "command/${page.device?.identity ?: page.deviceId}"
    private var shells: List<String> = emptyList()
    private var shell = ""
    private var shellsRead = false
    private var folder = ""
    private var running = false
    private var outcome: ConsoleReply? = null
    private var ran = ""
    private var sessions: List<JSONObject>? = null
    private var account = ""
    private var error = ""
    private var loading = false
    private var at = 0L
    private val feed: () -> Unit = { if (!page.isDestroyed) drawTasks() }

    init {
        TaskFeed.open(page.store)
        listOf(runBox, result, listBox, tasks).forEach { view.addView(it) }
        TaskFeed.observe(feed)
    }

    override fun close() { TaskFeed.removeObserver(feed) }

    override fun show() {
        drawRun()
        drawList()
        drawTasks()
        if (at == 0L && page.usable) reload()
    }

    override fun tick() {
        if (System.currentTimeMillis() - at > 12_000) reload()
        TaskFeed.refresh(only = page.deviceId)
    }

    override fun reload() {
        val target = device ?: return
        if (loading || !page.usable) return
        TaskFeed.refresh(force = at == 0L, only = target.id)
        if (!shellsRead && target.has("terminal.wsl.v1")) read("terminal.shells.list") { reply ->
            if (!reply.ok) return@read
            shellsRead = true
            shells = reply.result.strings("wsl_distributions")
            drawRun()
        }
        if (!target.has("terminal.sessions")) { at = System.currentTimeMillis(); return }
        loading = true
        read("terminal.session.list") { reply ->
            loading = false
            at = System.currentTimeMillis()
            error = if (reply.ok) "" else reply.message
            if (reply.ok) { sessions = reply.result.rows("sessions"); account = reply.result.text("owner_account") }
            drawList()
        }
    }

    private fun drawRun() {
        val target = device
        val able = target != null && canRunCommand(target)
        val background = target?.has("terminal.background.v1") == true
        runBox.redraw(listOf(able, background, shells, shell, folder, running, page.usable)) {
            if (!able) return@redraw
            addView(ui.sectionTitle("运行命令"))
            // Keep what is being typed: this block is rebuilt when the shell or folder changes.
            val value = if (::command.isInitialized) command.text.toString() else page.store.draft(draftKey)
            command = ui.field(if (target?.platform == "windows" && shell.isEmpty()) "PowerShell 命令" else "命令", value, 8) { page.store.saveDraft(draftKey, it) }
                .apply { typeface = Typeface.MONOSPACE }
            addView(command)
            val options = ArrayList<View>()
            if (shells.isNotEmpty()) options += ui.chip(if (shell.isEmpty()) "PowerShell" else "WSL $shell", icon = "terminal") {
                ui.choose("用哪种 Shell", listOf(UiChoice("PowerShell", selected = shell.isEmpty()) { shell = ""; folder = ""; drawRun() }) +
                    shells.map { UiChoice("WSL $it", selected = shell == it) { shell = it; folder = ""; drawRun() } })
            }
            options += ui.chip(if (folder.isEmpty()) "主目录" else folderName(folder), icon = "folder") {
                val now = page.device ?: return@chip
                if (shell.isNotEmpty()) ui.ask("WSL 里的完整路径", "例如 /home/me/demo", folder) { folder = it; drawRun() }
                else page.pickDirectory(now, folder) { folder = it; drawRun() }
            }
            if (folder.isNotEmpty()) options += ui.chip("改回主目录") { folder = ""; drawRun() }
            addView(ui.chips(*options.toTypedArray()), fill(ui.dp(8)))
            addView(ui.row().apply {
                addView(ui.button(if (running) "正在运行…" else "运行", primary = true) { run() }.apply { isEnabled = page.usable && !running }, grow())
                if (background) addView(ui.button("放到后台") { start() }.apply { isEnabled = page.usable && !running }, grow(ui.dp(8)))
            }, fill(ui.dp(10)))
            addView(ui.note("「运行」最多等 25 秒。时间更长的命令放到后台，断开手机也会继续。"), fill(ui.dp(8)))
        }
    }

    private fun options() = arrayOf<Pair<String, Any?>>("cwd" to folder.ifEmpty { null }, "wsl_distribution" to shell.ifEmpty { null })

    private fun run() {
        val text = command.text.toString()
        if (text.isBlank()) return ui.toast("先写要运行的命令")
        val target = device ?: return
        running = true
        outcome = null
        ran = text
        drawRun()
        drawResult()
        page.call("terminal.command.run", target.args("command" to text, "timeout_seconds" to 25, "output_limit" to 65_536, *options()), 29_000) { reply ->
            running = false
            outcome = reply
            drawRun()
            drawResult()
        }
    }

    private fun drawResult() = result.redraw(listOf(running, outcome)) {
        val reply = outcome ?: return@redraw
        val value = reply.result
        addView(ui.card(12).apply {
            val code = value.opt("exit_code").takeUnless { it == null || it == JSONObject.NULL }
            val phase = value.text("phase")
            addView(ui.row().apply {
                addView(ui.note(ran.trim().lineSequence().first()).apply { maxLines = 1 }, grow())
                addView(when {
                    !reply.ok -> ui.badge(if (reply.unknown) "结果待核对" else "没有运行", "warning")
                    phase == "timed_out" -> ui.badge("超过时间", "warning")
                    code == 0 -> ui.badge("完成", "good")
                    else -> ui.badge(if (code != null) "退出码 $code" else jobName(phase), "warning")
                }, wrap(ui.dp(8)))
            })
            if (!reply.ok) {
                addView(ui.note(if (reply.unknown) "没有收到结果，命令可能已经执行。请先核对再决定要不要重做。" else reply.message, "warning"), fill(ui.dp(8)))
                return@apply
            }
            val out = value.text("stdout").trimEnd()
            val err = value.text("stderr").trimEnd()
            value.text("message").takeIf { it.isNotEmpty() }?.let { addView(ui.note(it), fill(ui.dp(8))) }
            if (out.isNotEmpty()) addView(ui.code(out), fill(ui.dp(8)))
            if (err.isNotEmpty()) { addView(ui.note("错误输出"), fill(ui.dp(8))); addView(ui.code(err), fill(ui.dp(4))) }
            if (out.isEmpty() && err.isEmpty()) addView(ui.note("没有输出。"), fill(ui.dp(8)))
            else addView(ui.button("复制输出") { ui.copy("输出", listOf(out, err).filter { it.isNotEmpty() }.joinToString("\n")) }, fill(ui.dp(10)))
            if (value.optBoolean("stdout_truncated") || value.optBoolean("stderr_truncated") || value.optBoolean("truncated"))
                addView(ui.note("输出太长，只显示了一部分。"), fill(ui.dp(8)))
        }, fill(ui.dp(12)))
    }

    private fun start() {
        val text = command.text.toString()
        if (text.isBlank()) return ui.toast("先写要运行的命令")
        launch(text, hexId(32), device ?: return)
    }

    private fun launch(text: String, id: String, target: ConsoleDevice) {
        TaskFeed.start(id, text)
        page.call("terminal.background.start", target.args("command" to text, "request_id" to id, *options())) { reply ->
            when {
                reply.ok -> {
                    ui.toast("已放到后台")
                    TaskFeed.refresh(force = true, only = target.id)
                    val task = reply.result.optJSONObject("task")
                    if (task != null) TaskSheet(page, target, task, text.trim().lineSequence().first().take(40)).open()
                }
                // The id is the task id, so the device recognises a repeated request.
                reply.unknown -> ui.confirm("没有收到结果", "可以再发一次。同一个请求不会运行两遍。", "再发一次") { launch(text, id, target) }
                else -> ui.tell("没有放到后台", reply.message)
            }
        }
    }

    private fun drawList() {
        val target = device
        val rows = sessions
        listBox.redraw(listOf(target?.has("terminal.sessions"), rows?.toString(), error, page.usable)) {
            if (target?.has("terminal.sessions") != true) return@redraw
            addView(ui.sectionTitle("持久终端"))
            if (error.isNotEmpty()) addView(ui.note("没有读到终端列表。$error", "warning"))
            when {
                rows == null -> if (error.isEmpty()) addView(ui.note(if (page.usable) "正在读取…" else "设备恢复连接后显示。"))
                rows.isEmpty() -> addView(ui.note("还没有持久终端。新建一个，离开手机后里面的程序也会继续运行。"))
                else -> addView(ui.card(4).apply {
                    rows.forEachIndexed { index, row ->
                        if (index > 0) addView(ui.divider())
                        val id = row.text("id")
                        val detail = listOf(row.text("wsl_distribution").takeIf { it.isNotEmpty() }?.let { "WSL $it" } ?: "",
                            if (row.optBoolean("attached")) "电脑上开着" else "", if (row.isNull("pid")) "" else "进程 ${row.optLong("pid")}")
                            .filter { it.isNotEmpty() }.joinToString(" · ")
                        addView(ui.actionRow("终端 ${id.take(8)}", detail, "terminal") {
                            page.startActivity(TerminalActivity.intent(page, page.device ?: target, id, account))
                        }.view.apply {
                            setOnLongClickListener { page.endTerminal(page.device ?: target, id, account) { reload() }; true }
                        })
                    }
                })
            }
            addView(ui.button("新建终端") { page.device?.let { page.newTerminal(it) } }.apply { isEnabled = page.usable }, fill(ui.dp(12)))
        }
    }

    private fun drawTasks() {
        val rows = TaskFeed.rows().filter { it.device.id == page.deviceId && it.kind == "command" }.take(6)
        val now = System.currentTimeMillis()
        tasks.redraw(rows.map { listOf(it.key, it.phase, it.title, consoleWhen(it.time, now)) }) {
            if (rows.isEmpty()) return@redraw
            addView(ui.sectionTitle("后台命令"))
            addView(ui.card(4).apply {
                rows.forEachIndexed { index, item -> if (index > 0) addView(ui.divider()); addView(page.taskLine(item, now, false)) }
                addView(ui.divider())
                addView(ui.actionRow("全部后台活动", null, "tasks") { page.openPage(ActivitiesActivity::class.java) }.view)
            })
        }
    }
}
