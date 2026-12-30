package org.weviar.android

import android.app.Activity
import android.app.Dialog
import android.content.Intent
import android.os.Bundle
import android.text.TextUtils
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/** One Codex or Claude Code conversation, or the place to start one. */
class SessionActivity : ConsoleActivity() {
    private val scope = MainScope()
    private var talk: SessionTalk? = null
    private lateinit var screen: UiScreen
    private lateinit var entryBox: LinearLayout
    private lateinit var originBox: LinearLayout
    private lateinit var freshBox: LinearLayout
    private lateinit var older: Button
    private lateinit var newest: Button
    private lateinit var items: LinearLayout
    private lateinit var tailBox: LinearLayout
    private lateinit var liveBox: LinearLayout
    private lateinit var askBox: LinearLayout
    private val askViews = mutableMapOf<String, View>()
    private val guideButtons = mutableMapOf<View, Button>()
    private lateinit var noteBox: LinearLayout
    private lateinit var composer: LinearLayout
    private lateinit var options: LinearLayout
    private lateinit var hint: TextView
    private lateinit var suggestion: LinearLayout
    private lateinit var suggestedText: TextView
    private lateinit var fileBox: LinearLayout
    private lateinit var input: EditText
    private lateinit var actions: LinearLayout
    private var draftKey = ""
    private var loadingDraft = false
    private var toolsOpen = false
    private var sheet: Dialog? = null

    private fun SessionTalk.positionKey() = "$viewer/$owner/${row.key}"
    private fun AgentMessage.anchorKey() = key.ifEmpty { "$role/${text.hashCode()}" }

    private fun savePosition() {
        val current = talk ?: return
        if (current.messages.isEmpty() || items.height == 0) return
        val top = screen.scroll.scrollY - items.top
        val first = (0 until items.childCount).firstOrNull { items.getChildAt(it).bottom > top }
        val anchor = if (first == null || !screen.scroll.canScrollVertically(1)) null else
            current.messages.getOrNull(first)?.let { SessionFeed.Anchor(it.anchorKey(), top - items.getChildAt(first).top) }
        SessionFeed.remember(current.positionKey(), anchor)
    }

    private val view = object : TalkView {
        override fun messages(from: Int, rows: List<AgentMessage>) {
            val first = items.childCount == 0
            val current = talk ?: return
            val anchor = if (first) SessionFeed.anchor(current.positionKey()) else null
            stick(first) {
                if (rows.isNotEmpty() && !first && screen.scroll.canScrollVertically(1))
                    newest.visibility = View.VISIBLE
                while (items.childCount > from) items.removeViewAt(items.childCount - 1)
                rows.forEach { items.addView(message(it)) }
            }
            if (anchor != null) screen.scroll.post {
                val index = current.messages.indexOfFirst { it.anchorKey() == anchor.message }
                if (current === talk && index in 0 until items.childCount)
                    screen.scroll.scrollTo(0, items.top + items.getChildAt(index).top + anchor.offset)
            }
        }

        override fun earlier(rows: List<AgentMessage>) {
            val scroll = screen.scroll
            val height = items.height
            rows.forEachIndexed { index, row -> items.addView(message(row), index) }
            // Keep the line being read in place while older content appears above it.
            scroll.post { scroll.scrollBy(0, items.height - height) }
        }

        override fun changed() = stick { draw() }
    }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        screen = ui.screen("会话", "", onRefresh = { ConsoleHub.refresh(force = true); talk?.let { it.restart(); it.loadModels() } },
            onBack = { goBack() })
        screen.title.apply { textSize = 18f; maxLines = 2; ellipsize = TextUtils.TruncateAt.END }
        (screen.root.getChildAt(0) as LinearLayout).addView(ui.iconButton("more", "更多操作") { menu() })
        entryBox = ui.column()
        originBox = ui.column()
        freshBox = ui.column()
        older = ui.button("查看更早的内容") { talk?.older() }
        items = ui.column()
        tailBox = ui.column()
        liveBox = ui.column()
        askBox = ui.column()
        noteBox = ui.column()
        listOf(entryBox, originBox, freshBox, older, items, tailBox, liveBox, askBox, noteBox).forEach { screen.body.addView(it) }
        buildComposer()
        AndroidNavigation.setDetailContent(this, screen.root)
        val source = state?.getBundle("talk") ?: intent.extras ?: Bundle()
        pendingOpen = source
        openPending()
        draw()
    }

    /** The device list may still be on its way when a page is restored or opened from a link. */
    private var pendingOpen: Bundle? = null
    private fun openPending() {
        val source = pendingOpen ?: return
        val wanted = source.getString("device").orEmpty()
        if (wanted.isEmpty()) {
            if (ConsoleHub.devices.isEmpty()) return
            pendingOpen = null
            startFresh(null)
            return
        }
        val device = ConsoleHub.device(wanted) ?: return
        pendingOpen = null
        val provider = source.getString("provider").orEmpty()
        if (source.getString("viewer")?.let { it != ConsoleHub.sessionViewer } == true ||
            source.getString("owner")?.let { it != device.sessionOwner(provider) } == true) {
            ui.toast("接入电脑或执行账户已变化，请重新打开会话")
            finish()
            return
        }
        if (provider.isEmpty()) return startFresh(device)
        val next = SessionTalk(device, provider, store, scope, view).apply {
            id = source.getString("id").orEmpty()
            title = source.getString("title").orEmpty()
            dir = source.getString("dir").orEmpty()
            project = source.getString("project").orEmpty()
            projectPath = source.getString("projectPath").orEmpty()
            managed = source.getBoolean("managed")
            task = source.getString("task").orEmpty()
            projectName = source.getString("projectName").orEmpty()
            binding = source.getString("binding")?.let { runCatching { JSONObject(it) }.getOrNull() }
            model = source.getString("model").orEmpty()
            effort = source.getString("effort").orEmpty()
            permission = source.getString("permission").orEmpty()
        }
        enter(next)
    }

    override fun onSaveInstanceState(state: Bundle) {
        saveDraft()
        (talk?.let { bundle(it.row, it) } ?: pendingOpen)?.let { state.putBundle("talk", it) }
        super.onSaveInstanceState(state)
    }

    private fun enter(next: SessionTalk) {
        saveDraft()
        talk?.pause()
        talk = next
        items.removeAllViews()
        askViews.clear()
        guideButtons.clear()
        newest.visibility = View.GONE
        listOf(tailBox, liveBox, askBox, noteBox, freshBox).forEach { it.tag = null; it.removeAllViews() }
        loadDraft()
        if (next.fresh) screen.scroll.scrollTo(0, 0)
        if (visible) next.resume()
        // onCreate can precede onResume. Reserve the first calls for progress and history.
        main.postDelayed({
            if (talk === next && !isDestroyed && !isFinishing) {
                next.loadModels()
                next.inspect()
            }
        }, if (next.fresh) 0L else 250L)
        if (next.fresh) ProjectCatalog.read { if (!isDestroyed && talk === next) { checkProject(next); draw() } }
        draw()
    }

    /** The project can have been changed or removed since this directory was last used. */
    private fun checkProject(talk: SessionTalk) {
        val saved = talk.binding ?: return
        if (!talk.fresh || talk.sending) return
        val now = ProjectCatalog.current(saved)
        if (now?.toString() == saved.toString()) return
        begin(ConsolePlace(talk.device, now?.text("working_directory") ?: talk.dir, now, if (now == null) "" else talk.projectName), talk.provider) {
            model = talk.model; effort = talk.effort; permission = talk.permission
        }
    }

    /** Directories used before. A removed project leaves its directory behind. */
    private fun recents(): List<JSONObject> = store.json("recents").rows("rows").filter { row ->
        ConsoleHub.device(row.text("device"))?.let { canStartAgent(it, row.text("provider")) } == true
    }.map { row ->
        val gone = row.optJSONObject("binding")?.let { ProjectCatalog.current(it) == null } == true
        if (gone) JSONObject(row.toString()).apply { remove("binding"); put("name", "") } else row
    }.distinctBy { listOf(it.text("device"), it.text("path"), it.text("provider"), it.child("binding").text("project_id")) }

    override fun onResume() { super.onResume(); talk?.resume() }
    override fun onPause() { savePosition(); talk?.pause(); saveDraft(); super.onPause() }
    override fun onStop() { sheet?.dismiss(); super.onStop() }
    override fun onDestroy() { scope.cancel(); super.onDestroy() }

    override fun consoleChanged() {
        if (!::noteBox.isInitialized) return
        openPending()
        val current = talk
        if (current != null) {
            val next = ConsoleHub.device(current.device.id)
            if (ConsoleHub.status.state == ConsoleState.Denied || current.viewer != ConsoleHub.sessionViewer ||
                ConsoleHub.ready && !current.currentOwner) {
                current.pause()
                ui.toast("设备或执行账户已变化，请重新打开会话")
                finish()
                return
            }
            if (next != null && current.device.sameOwner(next) && next != current.device) {
                val moved = next.connection != current.device.connection || next.online != current.device.online
                current.device = next
                // A new connection replaces the token that writes must carry.
                if (moved && visible) current.restart()
            }
        }
        draw()
    }

    /* ---- 草稿 ---- */

    private fun saveDraft() { if (draftKey.isNotEmpty() && ::input.isInitialized) store.saveDraft(draftKey, input.text.toString()) }
    private fun loadDraft() {
        draftKey = talk?.draftKey.orEmpty()
        loadingDraft = true
        val text = if (draftKey.isEmpty()) "" else store.draft(draftKey)
        input.setText(text)
        input.setSelection(text.length)
        loadingDraft = false
    }

    /* ---- 新建 ---- */

    private fun startFresh(wanted: ConsoleDevice?) {
        val recent = recents().firstOrNull { wanted == null || ConsoleHub.device(it.text("device"))?.id == wanted.id }
        if (recent != null) return use(recent)
        val hosts = listOfNotNull(wanted) + ConsoleHub.devices
        val device = hosts.firstOrNull { canStartAgent(it, "claude") || canStartAgent(it, "codex") } ?: return draw()
        val folder = SessionFeed.directories().firstOrNull { it.device == device.id }?.workspace.orEmpty()
        begin(ConsolePlace(device, folder), if (canStartAgent(device, "codex")) "codex" else "claude")
    }

    private fun use(row: JSONObject) {
        val device = ConsoleHub.device(row.text("device")) ?: return
        begin(ConsolePlace(device, row.text("path"), row.optJSONObject("binding"), row.text("name")), row.text("provider")) {
            model = row.text("model"); effort = row.text("effort"); permission = row.text("permission")
        }
    }

    private fun begin(place: ConsolePlace, provider: String, set: SessionTalk.() -> Unit = {}) {
        // Text already typed belongs to its author, not to the directory chosen before it.
        val typed = if (talk?.fresh == true) input.text.toString() else ""
        val files = if (talk?.fresh == true) SessionFiles.of(draftKey) else emptyList()
        if (files.isNotEmpty()) SessionFiles.set(draftKey, emptyList())
        if (typed.isNotEmpty()) { store.saveDraft(draftKey, ""); draftKey = "" }
        enter(SessionTalk(place.device, provider, store, scope, view).apply {
            dir = place.path
            binding = place.binding
            projectName = place.name
            projectPath = place.path
            if (claude && binding == null) project = SessionFeed.claudeProject(place.device.id, place.path)
            set()
        })
        if (typed.isNotEmpty()) input.setText(typed)
        if (files.isNotEmpty()) addFiles(files)
    }

    private fun choosePlace() = PlacePicker(this) { place ->
        val now = talk?.provider ?: "codex"
        begin(place, if (canStartAgent(place.device, now)) now else if (now == "codex") "claude" else "codex")
    }.open()

    /** A task the hub handed out links back to the conversation it came from. */
    private fun drawOrigin(talk: SessionTalk?) {
        val origin = talk?.task?.let(HubOrigins::of)
        originBox.redraw(origin ?: "") {
            if (origin == null) return@redraw
            addView(ui.link("由中控发起") {
                startActivity(AssistantNotifier.target(this@SessionActivity, origin.computer.endpoint, origin.computer.member,
                    origin.computer.incarnation, origin.session))
            })
        }
    }

    private fun drawFresh(talk: SessionTalk?) {
        val recents = recents().take(5)
        val show = talk == null && pendingOpen == null || talk?.fresh == true && !talk.sending
        val lost = talk == null && pendingOpen != null && ConsoleHub.ready
        val stamp = if (lost) "lost" else if (!show) "" else listOf(talk?.device?.name, talk?.dir, talk?.provider, talk?.projectName, talk?.git?.text("branch"),
            talk?.bare, recents.map { it.toString() }, ConsoleHub.devices.map { it.id to it.online })
        freshBox.redraw(stamp) {
            if (lost) addView(ui.note("${ConsoleHub.entryName} 的设备列表里没有这台设备，暂时打不开这个会话。", "warning"), fill(ui.dp(12)))
            if (!show) return@redraw
            if (talk == null) {
                addView(ui.note(if (ConsoleHub.ready) "现在没有能运行 Codex 或 Claude Code 的在线设备。" else "连上电脑后可以新建会话。"), fill(ui.dp(12)))
                return@redraw
            }
            addView(ui.sectionTitle("在哪里做、谁来做"))
            addView(ui.card(4).apply {
                val place = ui.actionRow(talk.projectName.ifEmpty { folderName(talk.dir) }.ifEmpty { "选择目录" }, talk.dir.ifEmpty { "先选一个工作目录" }, "folder") { choosePlace() }
                addView(place.view)
                (place.title.parent as LinearLayout).addView(ui.deviceTag(talk.device), wrap(0, ui.dp(6)))
                addView(ui.divider())
                addView(ui.actionRow(agentName(talk.provider), if (talk.git?.text("branch").orEmpty().isEmpty()) null else "分支 ${talk.git?.text("branch")}", "sessions") { chooseAgent() }.view)
            })
            if (talk.bare) addView(ui.note("这个目录没有 Git 记录，Codex 的改动撤不回来。发送前会再确认一次。", "warning"), fill(ui.dp(8)))
            if (recents.isNotEmpty()) {
                addView(ui.sectionTitle("最近用过"))
                addView(ui.card(4).apply {
                    recents.forEachIndexed { index, row ->
                        if (index > 0) addView(ui.divider())
                        val device = ConsoleHub.device(row.text("device"))!!
                        val line = ui.actionRow(row.text("name").ifEmpty { folderName(row.text("path")) },
                            listOf(agentName(row.text("provider")), row.text("model_name"), effortName(row.text("effort")),
                                agentPermissions(row.text("provider")).find { it.key == row.text("permission") }?.name.orEmpty())
                                .filter { it.isNotEmpty() }.joinToString("，")) { use(row) }
                        (line.title.parent as LinearLayout).addView(ui.deviceTag(device), wrap(0, ui.dp(6)))
                        addView(line.view)
                    }
                })
            }
        }
    }

    private fun chooseAgent() {
        val talk = talk ?: return
        ui.choose("由谁来做", listOf("codex", "claude").map { id ->
            val can = canStartAgent(talk.device, id)
            UiChoice(agentName(id), if (can) "" else "${talk.device.name} 上没有安装，或版本太旧", selected = id == talk.provider, enabled = can) {
                if (id != talk.provider) begin(ConsolePlace(talk.device, talk.dir, talk.binding, talk.projectName), id)
            }
        })
    }

    /* ---- 正文 ---- */

    private fun message(row: AgentMessage): View {
        val context = attachedContext(row)
        if (context != null) return ui.column().apply {
            val body = ui.code(row.text).apply { visibility = View.GONE }
            addView(ui.note("附带的信息：$context").apply {
                isFocusable = true
                setPadding(0, ui.dp(10), 0, ui.dp(4))
                setOnClickListener { body.visibility = if (body.visibility == View.GONE) View.VISIBLE else View.GONE }
            })
            addView(body)
        }
        return if (row.role == "user") bubble(row.text) else ui.markdown(row.text).apply { layoutParams = fill(ui.dp(14)) }
    }

    private fun bubble(value: String): View = ui.column().apply {
        layoutParams = fill(ui.dp(14))
        addView(ui.text(value, 15f).apply {
            setTextIsSelectable(true)
            background = ui.rounded(ui.colors.soft, 14)
            setPadding(ui.dp(12), ui.dp(9), ui.dp(12), ui.dp(9))
            maxWidth = (resources.displayMetrics.widthPixels * .82f).toInt()
        }, wrap().apply { gravity = Gravity.END })
    }

    /** Follow the end only when the reader is already there. A new session starts at its choices. */
    private fun stick(force: Boolean = false, change: () -> Unit) {
        val choosing = talk?.let { it.fresh && !it.sending && it.error.isEmpty() } == true
        val end = force || !choosing && !screen.scroll.canScrollVertically(1)
        val previous = screen.scroll.scrollY
        change()
        if (end) {
            val current = talk
            screen.scroll.post {
                if (talk === current && (force || screen.scroll.scrollY == previous))
                    screen.scroll.scrollTo(0, screen.body.height)
            }
        }
    }

    private fun draw() {
        val talk = talk
        drawEntry(entryBox)
        val state = when {
            talk == null -> null
            !talk.device.online -> SessionState("离线", "muted")
            talk.syncError.isNotEmpty() || talk.historyError.isNotEmpty() -> SessionState("同步中断", "warning")
            talk.waitingForAnswer -> SessionState("等你确认", "warning")
            talk.sending -> SessionState("正在发送", "accent")
            talk.active || talk.running -> SessionState("处理中", "accent")
            else -> talk.outcome
        }
        screen.title.text = when {
            talk == null -> "新建会话"
            talk.fresh -> "新建会话"
            else -> talk.title.ifEmpty { if (talk.dir.isEmpty()) "会话" else folderName(talk.dir) + " 里的任务" }
        }
        screen.subtitle?.text = if (talk == null) entryLine() else listOfNotNull(talk.device.name, agentName(talk.provider),
            talk.projectName.ifEmpty { folderName(talk.dir) }.ifEmpty { null }, talk.git?.text("branch")?.ifEmpty { null }, state?.label).joinToString(" · ")
        drawOrigin(talk)
        drawFresh(talk)
        older.visibility = if (talk?.before != null) View.VISIBLE else View.GONE
        older.isEnabled = talk?.reading == false
        drawTail(talk)
        drawLive(talk)
        drawAsks(talk)
        drawNotes(talk)
        drawComposer(talk)
    }

    private fun drawTail(talk: SessionTalk?) {
        tailBox.redraw(listOf(talk?.provisional, talk?.echoes?.map { listOf(it.id, it.label) }, talk?.loaded, talk?.messages?.isEmpty(), talk?.reading, talk?.historyError, talk?.syncError)) {
            if (talk == null || talk.fresh) return@redraw
            if (talk.messages.isEmpty() && talk.echoes.isEmpty() && talk.provisional.isEmpty() && talk.id.isNotEmpty() && talk.historyError.isEmpty() && talk.syncError.isEmpty())
                addView(ui.note(if (talk.loaded) "这个会话还没有可以显示的内容。" else "正在读取…"), fill(ui.dp(12)))
            for (echo in talk.echoes) {
                echo.guide?.text?.takeIf { it.isNotEmpty() }?.let { addView(ui.markdown(it), fill(ui.dp(14))) }
                addView(bubble(echo.text))
                addView(ui.badge(echo.label, echo.tone), wrap(0, ui.dp(6)).apply { gravity = Gravity.END })
            }
            if (talk.provisional.isNotEmpty()) addView(ui.markdown(talk.provisional), fill(ui.dp(14)))
        }
    }

    private fun drawLive(talk: SessionTalk?) {
        val live = talk?.live ?: JSONObject()
        val show = talk != null && talk.active
        val partial = talk?.partial.orEmpty()
        val tools = live.rows("tools")
        val tasks = live.rows("tasks")
        liveBox.redraw(if (!show) "" else listOf(partial, tools.toString(), tasks.toString(), talk!!.queued, toolsOpen, talk.cancelling)) {
            if (!show) return@redraw
            if (partial.isNotEmpty()) addView(ui.markdown(partial), fill(ui.dp(14)))
            addView(ui.card(12).apply {
                val total = if (live.isNull("tool_count")) tools.size else live.optInt("tool_count", tools.size)
                val head = ui.row()
                head.addView(ui.text(if (talk!!.cancelling) "正在停止" else "正在处理", 14f, ui.colors.accent, true), grow())
                if (talk.queued > 0) head.addView(ui.note("已排队 ${talk.queued} 条"), wrap(ui.dp(8)))
                addView(head)
                val rows = if (talk.claude) tools.reversed() else tools
                for (tool in if (toolsOpen) rows else rows.takeLast(3)) addView(toolRow(tool, talk), fill(ui.dp(8)))
                if (tools.size > 3) addView(ui.chip(if (toolsOpen) "收起" else "查看全部 $total 步") { toolsOpen = !toolsOpen; draw() }, wrap(0, ui.dp(10)))
                for (row in tasks.filter { it.text("status") == "running" })
                    addView(ui.note("后台：${row.text("description").ifEmpty { "任务" }}"), fill(ui.dp(8)))
            }, fill(ui.dp(14)))
        }
    }

    private fun toolRow(tool: JSONObject, talk: SessionTalk): View = ui.row().apply {
        val state = agentToolState(tool.text("status"))
        val name = agentToolName(tool.text("name"))
        minimumHeight = ui.dp(32)
        addView(ui.icon("tool", ui.colors.muted, 15), LinearLayout.LayoutParams(ui.dp(15), ui.dp(15)).apply { marginEnd = ui.dp(8) })
        addView(ui.text(name, 13f).apply { layoutParams = wrap() })
        addView(ui.note(tool.text("detail")).apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.MIDDLE }, grow(ui.dp(8)))
        addView(ui.text(state.label, 12f, if (state.tone == "danger") ui.colors.danger else ui.colors.secondary), wrap(ui.dp(8)))
        contentDescription = listOf(name, tool.text("detail"), state.label).filter { it.isNotEmpty() }.joinToString("，")
        if (talk.claude) { isFocusable = true; setOnClickListener { openTool(tool, talk) } }
        else if (tool.text("detail").isNotEmpty()) setOnClickListener { ui.sheet(name, ui.code(tool.text("detail"))) }
    }

    private fun openTool(tool: JSONObject, talk: SessionTalk) {
        val body = ui.column().apply { addView(ui.note("正在读取…")) }
        val dialog = ui.sheet(agentToolName(tool.text("name")), body)
        call("agent.claude.tool", talk.device.args("id" to talk.project, "session" to talk.id, "tool" to tool.text("id"))) { reply ->
            if (!dialog.isShowing) return@call
            body.removeAllViews()
            if (!reply.ok) { body.addView(ui.note(reply.message, "warning")); return@call }
            val data = reply.result
            if (data.text("path").isNotEmpty()) body.addView(ui.note(data.text("path")))
            if (data.text("command").isNotEmpty()) body.addView(ui.code(data.text("command")), fill(ui.dp(8)))
            if (data.text("before").isNotEmpty() || data.text("after").isNotEmpty()) body.addView(ui.diff(compare(data.text("before"), data.text("after"))), fill(ui.dp(8)))
            if (data.text("output").isNotEmpty()) body.addView(ui.code(data.text("output")), fill(ui.dp(8)))
            if (data.optBoolean("truncated")) body.addView(ui.note("内容较长，只显示了前面一部分。"), fill(ui.dp(8)))
        }
    }

    private fun compare(before: String, after: String): String =
        ((if (before.isEmpty()) emptyList() else before.removeSuffix("\n").split('\n').map { "-$it" }) +
            (if (after.isEmpty()) emptyList() else after.removeSuffix("\n").split('\n').map { "+$it" })).joinToString("\n")

    /* ---- 等你确认 ---- */

    private fun drawAsks(talk: SessionTalk?) {
        val rows = talk?.pending.orEmpty().associateBy { it.toString() }
        val more = talk?.pendingMore ?: 0
        val extra = "more/$more"
        for (key in askViews.keys.toList()) if (key !in rows && (key != extra || more == 0)) {
            askViews.remove(key)?.let { guideButtons.remove(it); askBox.removeView(it) }
        }
        if (talk == null) return
        // Do not detach unchanged forms, including the focused editor and its selection.
        for ((key, request) in rows) {
            val card = askViews.getOrPut(key) {
                val view = if (talk.claude) claudeAsk(talk, request) else codexAsk(talk, request)
                askBox.addView(view, if (extra in askViews) askBox.childCount - 1 else -1, fill(ui.dp(14)))
                view
            }
            guideButtons[card]?.let { button ->
                button.isEnabled = button.tag != true && !talk.waitingForAnswer && talk.canAct && talk.syncError.isEmpty()
                button.text = if (talk.waitingForAnswer) "请先处理需要确认的请求" else "回答并引导"
            }
        }
        if (more > 0) askViews.getOrPut(extra) {
            ui.note("还有 $more 项，处理后会继续显示。").also { askBox.addView(it, fill(ui.dp(8))) }
        }
    }

    private fun askCard(title: String, optional: Boolean = false, build: LinearLayout.() -> Unit): LinearLayout = ui.card(14, ui.colors.warningSoft).apply {
        if (optional) {
            val header = ui.row()
            val body = ui.column()
            val hint = ui.text("可选回答，任务仍在继续", 14f, ui.colors.secondary)
            header.addView(hint, grow())
            val toggle = ui.button("收起") {}
            toggle.setOnClickListener {
                val show = body.visibility != View.VISIBLE
                body.visibility = if (show) View.VISIBLE else View.GONE
                toggle.text = if (show) "收起" else "展开"
                hint.text = if (show) "可选回答，任务仍在继续" else "可选回答 · $title"
                hint.maxLines = 2
            }
            header.addView(toggle, wrap(ui.dp(8)))
            addView(header)
            body.build()
            guideButtons.remove(body)?.let { guideButtons[this] = it }
            addView(body)
        } else {
            addView(ui.badge("等你确认", "warning"))
            addView(ui.text(title, 16f, bold = true), fill(ui.dp(10)))
            build()
        }
    }

    private fun LinearLayout.answers(talk: SessionTalk, request: JSONObject, vararg choices: Triple<String, Boolean, () -> JSONObject?>) {
        val failure = ui.note("", "danger").apply { visibility = View.GONE }
        val buttons = mutableListOf<Button>()
        choices.forEachIndexed { index, (label, primary, answer) ->
            val button = ui.button(label, primary = primary) {
                val value = try { answer() } catch (missing: IllegalArgumentException) {
                    failure.text = missing.message; failure.visibility = View.VISIBLE
                    return@button
                }
                buttons.forEach { it.tag = true; it.isEnabled = false }
                failure.visibility = View.GONE
                talk.respond(request, value) { error ->
                    if (error == null) { ui.toast(if (request.optBoolean("async")) "回答已通过立即引导提交" else "已提交"); return@respond }
                    buttons.forEach { it.tag = null; it.isEnabled = true }
                    failure.text = error
                    failure.visibility = View.VISIBLE
                }
            }
            buttons += button
            if (request.optBoolean("async")) guideButtons[this] = button
            addView(button, fill(ui.dp(if (index == 0) 12 else 8)))
        }
        addView(failure, fill(ui.dp(8)))
    }

    private fun claudeAsk(talk: SessionTalk, request: JSONObject): View {
        val details = request.text("details")
        val name = request.text("name")
        val refuse = { why: String -> { jsonOf("behavior" to "deny", "message" to why) as JSONObject? } }
        if (request.optBoolean("truncated")) return askCard("内容太长，手机上看不全") {
            addView(ui.note("请在电脑的协作台核对完整内容后再允许。这里只能拒绝。"), fill(ui.dp(6)))
            addView(ui.code(details, 12), fill(ui.dp(8)))
            answers(talk, request, Triple("拒绝", false, refuse("用户拒绝本次操作")))
        }
        val input = runCatching { JSONObject(details) }.getOrDefault(JSONObject())
        val questions = input.rows("questions")
        if (name == "AskUserQuestion" && (questions.isEmpty() || questions.any { it.text("question").isBlank() }))
            return askCard("提问内容不完整，请在协作台核对") {
                answers(talk, request, Triple("不回答", false, refuse("用户没有回答")))
            }
        if (name == "AskUserQuestion") return askCard("Claude Code 有问题问你") {
            val replies = questionFields(questions, { it.text("question") }, true)
            answers(talk, request, Triple("回答", true) {
                val filled = replies()
                require(questions.all { filled.text(it.text("question")).isNotEmpty() }) { "还有问题没有回答。" }
                jsonOf("behavior" to "allow", "updatedInput" to JSONObject(details).put("answers", filled))
            }, Triple("不回答", false, refuse("用户没有回答")))
        }
        val subject = listOf("command", "file_path", "url", "path").map { input.text(it) }.firstOrNull { it.isNotEmpty() }.orEmpty()
        return askCard("Claude Code 想${agentToolName(name)}") {
            if (subject.isNotEmpty()) addView(ui.code(subject, wrap = true), fill(ui.dp(8)))
            val change = compare(input.text("old_string"), input.text("new_string").ifEmpty { input.text("content") })
            if (change.isNotEmpty()) addView(ui.diff(change), fill(ui.dp(8)))
            if (input.text("description").isNotEmpty()) addView(ui.note(input.text("description")), fill(ui.dp(8)))
            if (input.text("plan").isNotEmpty()) addView(ui.markdown(input.text("plan"), 14f), fill(ui.dp(8)))
            addView(ui.note("在 ${talk.device.name} 上执行，只允许这一次。"), fill(ui.dp(8)))
            addView(parameters(input, subject.isEmpty() && change.isEmpty() && input.text("plan").isEmpty()))
            answers(talk, request, Triple("允许本次", true) { jsonOf("behavior" to "allow", "updatedInput" to JSONObject(details)) },
                Triple("拒绝", false, refuse("用户拒绝本次操作")))
        }
    }

    private fun parameters(value: JSONObject, open: Boolean): View = ui.column().apply {
        val body = ui.code(value.toString(2).replace("\\/", "/")).apply { visibility = if (open) View.VISIBLE else View.GONE }
        addView(ui.note("完整参数").apply {
            minHeight = ui.dp(40)
            gravity = Gravity.CENTER_VERTICAL
            isFocusable = true
            setTextColor(ui.colors.accent)
            setOnClickListener { body.visibility = if (body.visibility == View.GONE) View.VISIBLE else View.GONE }
        })
        addView(body)
    }

    private fun codexAsk(talk: SessionTalk, request: JSONObject): View {
        val questions = request.rows("questions")
        val optional = !request.optBoolean("blocking", true)
        val title = if (optional) questions.firstOrNull()?.text("question").orEmpty() else "Codex 有问题问你"
        if (!request.optBoolean("approval")) return askCard(title, optional) {
            val replies = questionFields(questions, { it.text("id") }, false)
            val async = request.optBoolean("async")
            val submit = Triple(if (async) "回答并引导" else "回答", true) {
                val filled = replies()
                require(questions.isNotEmpty() && questions.all { filled.text(it.text("id")).isNotBlank() }) { "还有问题没有回答。" }
                filled
            }
            if (async) answers(talk, request, submit)
            else answers(talk, request, submit, Triple("跳过", false) { null })
        }
        val info = request.child("details")
        val item = info.child("item")
        fun words(value: Any?): String = if (value is JSONArray) (0 until value.length()).joinToString(" ") { value.optString(it) } else value?.toString().orEmpty()
        val command = words(info.opt("command").takeUnless { it == JSONObject.NULL }).ifEmpty { words(item.opt("command").takeUnless { it == JSONObject.NULL }) }
        val change = item.text("diff").ifEmpty { item.rows("changes").joinToString("\n") { it.text("path") + "\n" + it.text("diff") } }
        val labels = questions.firstOrNull().rows("options").map { it.text("label") }.ifEmpty { listOf("允许本次", "拒绝") }
        val key = questions.firstOrNull()?.text("id").orEmpty().ifEmpty { "decision" }
        return askCard(if (command.isNotEmpty()) "Codex 想运行命令" else if (change.isNotEmpty()) "Codex 想修改文件" else "Codex 需要你批准") {
            if (command.isNotEmpty()) addView(ui.code(command, wrap = true), fill(ui.dp(8)))
            if (change.isNotEmpty()) addView(ui.diff(change), fill(ui.dp(8)))
            if (info.text("reason").isNotEmpty()) addView(ui.note(info.text("reason")), fill(ui.dp(8)))
            if (info.text("cwd").isNotEmpty()) addView(ui.note("目录 ${info.text("cwd")}"), fill(ui.dp(4)))
            if (info.optBoolean("truncated")) addView(ui.note("内容太长，手机上看不全。请先在电脑上核对，再决定是否允许。", "warning"), fill(ui.dp(8)))
            addView(ui.note("在 ${talk.device.name} 上执行。"), fill(ui.dp(4)))
            addView(parameters(info, command.isEmpty() && change.isEmpty()))
            answers(talk, request, *labels.mapIndexed { index, label -> Triple(label, index == 0) { jsonOf(key to label) as JSONObject? } }.toTypedArray())
        }
    }

    /** Returns a reader for the current answers. Several answers are joined the way the CLIs expect. */
    private fun LinearLayout.questionFields(questions: List<JSONObject>, key: (JSONObject) -> String, free: Boolean): () -> JSONObject {
        val readers = questions.map { question ->
            val options = question.rows("options")
            val many = question.optBoolean("multiSelect")
            val chosen = LinkedHashSet<String>()
            var own = ""
            addView(ui.text(question.text("question"), 15f, bold = true), fill(ui.dp(12)))
            val secret = question.optBoolean("isSecret")
            val other = ui.field("写下你的想法", lines = 4, secret = secret) { own = if (secret) it else it.trim() }
            other.isSaveEnabled = false
            if (options.isEmpty()) chosen += OWN
            val list = ui.column()
            fun build() {
                list.removeAllViews()
                val rows = options.map { it.text("label") to it.text("description") } +
                    if (options.isNotEmpty() && allowCustomAnswer(free, options.isNotEmpty(), question.optBoolean("isOther"))) listOf(OWN to "") else emptyList()
                for ((label, detail) in rows) list.addView(ui.actionRow((if (label in chosen) "● " else "○ ") + if (label == OWN) "其他" else label,
                    detail.ifEmpty { null }).view.apply {
                    background = ui.rounded(if (label in chosen) ui.colors.soft else ui.colors.surface, 12, ui.colors.line)
                    isFocusable = true
                    isSelected = label in chosen
                    setOnClickListener {
                        if (many && label in chosen) chosen -= label else { if (!many) chosen.clear(); chosen += label }
                        build()
                    }
                }, fill(ui.dp(6)))
                other.visibility = if (OWN in chosen) View.VISIBLE else View.GONE
            }
            build()
            addView(list)
            addView(other, fill(ui.dp(6)))
            val read = { chosen.map { if (it == OWN) own else it }.filter { it.isNotEmpty() }.joinToString(", ") }
            key(question) to read
        }
        return { JSONObject().apply { readers.forEach { (name, read) -> put(name, read()) } } }
    }

    private fun drawNotes(talk: SessionTalk?) {
        noteBox.redraw(listOf(talk?.historyError, talk?.historyWarning, talk?.previewAt, talk?.syncError, talk?.error, talk?.unconfirmed, talk?.sending, talk?.running, talk?.active, talk?.outcome)) {
            if (talk == null) return@redraw
            if (talk.previewAt > 0) addView(ui.note("正在显示上次记录（" + consoleWhen(talk.previewAt, System.currentTimeMillis()) + "），联网后自动同步。"), fill(ui.dp(12)))
            if (talk.historyWarning.isNotEmpty()) addView(ui.note(talk.historyWarning, "warning"), fill(ui.dp(8)))
            if (talk.historyError.isNotEmpty()) {
                addView(ui.note(talk.historyError, "warning"), fill(ui.dp(12)))
                addView(ui.button("重新读取正文") { talk.restart() }, fill(ui.dp(6)))
            }
            if (talk.syncError.isNotEmpty()) addView(ui.note(talk.syncError, "warning"), fill(ui.dp(12)))
            if (talk.error.isNotEmpty()) addView(ui.note(talk.error, "danger"), fill(ui.dp(12)))
            if (talk.unconfirmed.isNotEmpty()) addView(ui.card(14, ui.colors.warningSoft).apply {
                addView(ui.text("上一条消息不确定有没有送到", 15f, bold = true))
                addView(ui.note(talk.unconfirmed.take(200)), fill(ui.dp(6)))
                addView(ui.note("请先看上面的会话内容。已经送到的话不用再发。"), fill(ui.dp(6)))
                addView(ui.button("我看过了") { talk.forgetUnconfirmed() }, fill(ui.dp(10)))
            }, fill(ui.dp(12)))
            if (talk.running && !talk.active) addView(ui.note("这个会话正在别处进行，可以先写草稿，结束后再发送。"), fill(ui.dp(12)))
        }
    }

    /* ---- 输入 ---- */

    private fun buildComposer() {
        composer = ui.card(12)
        options = ui.column()
        hint = ui.note("").apply { visibility = View.GONE }
        input = ui.field("描述要做的事", lines = 6) {
            if (!loadingDraft) {
                main.removeCallbacks(draftSaver)
                main.postDelayed(draftSaver, 600)
                drawActions(talk)
            }
        }
        actions = ui.row()
        newest = ui.button("有新消息，回到底部") {
            newest.visibility = View.GONE
            screen.scroll.scrollTo(0, screen.body.height)
        }.apply { visibility = View.GONE }
        screen.scroll.setOnScrollChangeListener { _, _, _, _, _ ->
            if (!screen.scroll.canScrollVertically(1)) newest.visibility = View.GONE
        }
        suggestedText = ui.text("", 15f, ui.colors.muted).apply {
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
        }
        suggestion = ui.row().apply {
            visibility = View.GONE
            gravity = Gravity.CENTER_VERTICAL
            minimumHeight = ui.dp(44)
            isFocusable = true
            addView(suggestedText, grow())
            addView(ui.text("填入", 14f, ui.colors.secondary), wrap(ui.dp(8)))
            setOnClickListener { useSuggestion() }
        }
        input.setOnKeyListener { _, key, event ->
            key == android.view.KeyEvent.KEYCODE_TAB && event.hasNoModifiers() &&
                event.action == android.view.KeyEvent.ACTION_DOWN && useSuggestion()
        }
        composer.addView(newest)
        composer.addView(options)
        composer.addView(hint, fill(ui.dp(8)))
        fileBox = ui.column()
        composer.addView(fileBox)
        composer.addView(suggestion)
        val line = ui.row().apply { gravity = Gravity.BOTTOM }
        line.addView(ui.iconButton("add", "添加图片或文件") { pickFiles() })
        line.addView(input, grow())
        line.addView(actions, wrap(ui.dp(8)))
        composer.addView(line, fill(ui.dp(8)))
        screen.root.addView(composer, fill(ui.dp(4)).apply { marginStart = ui.dp(12); marginEnd = ui.dp(12); bottomMargin = ui.dp(8) })
    }
    private val draftSaver = Runnable { saveDraft() }

    private fun drawComposer(talk: SessionTalk?) {
        composer.visibility = if (talk == null) View.GONE else View.VISIBLE
        if (talk == null) return
        if (!talk.sending) {
            // The conversation clears the stored draft once the message is accepted. Text typed since then stays,
            // and a new page continues under the key of the session it became.
            if (sentText.isNotEmpty() && store.draft(draftKey).isEmpty() && input.text.toString().trim() == sentText) {
                loadingDraft = true
                input.setText("")
                loadingDraft = false
            }
            sentText = ""
            draftKey = talk.draftKey
        }
        val permission = talk.permissionNow?.name ?: "默认权限"
        val model = talk.modelNow?.name ?: if (talk.loadingModels) "正在读取模型" else if (talk.fresh) "默认模型" else "沿用原来的模型"
        val effort = effortName(talk.effortNow)
        options.redraw(listOf(permission, model, effort, talk.fork, talk.live.child("context").toString(), talk.claude && !talk.enhanced)) {
            val context = talk.live.child("context")
            val used = if (context.optLong("maxTokens") > 0) (context.optLong("totalTokens") * 100 / context.optLong("maxTokens")).toInt() else -1
            val chips = mutableListOf<View>()
            if (!talk.claude || talk.enhanced) {
                chips += ui.chip(permission, icon = "shield") { choosePermission() }
                chips += ui.chip(listOf(model, effort).filter { it.isNotEmpty() }.joinToString(" · "), icon = "assistant") { chooseModel() }
            }
            if (talk.fork) chips += ui.chip("分出新会话 ×", true, "branch") { talk.fork = false; draw() }
            if (used >= 0) chips += ui.chip("上下文 $used%") { openUsage() }
            if (chips.isNotEmpty()) addView(ui.chips(*chips.toTypedArray()))
        }
        drawFiles()
        drawActions(talk)
    }

    private var sentText = ""
    private var readingFiles = false

    private fun drawFiles() {
        val files = SessionFiles.of(draftKey)
        val sending = talk?.sending == true
        fileBox.redraw(listOf(files, readingFiles, sending)) {
            if (readingFiles) addView(ui.note("正在准备附件…"), fill(ui.dp(8)))
            if (files.isNotEmpty()) addView(ui.chips(*files.map { file ->
                val label = "${file.name} · ${byteSize(file.data.size.toLong())}"
                ui.chip(if (sending) label else "$label ×", icon = if (file.type in agentPictures) "image" else "file") {
                    if (talk?.sending != true) { SessionFiles.set(draftKey, SessionFiles.of(draftKey) - file); draw() }
                }
            }.toTypedArray()), fill(ui.dp(8)))
        }
    }

    private fun addFiles(more: List<AgentFile>) {
        val talk = talk ?: return
        val files = SessionFiles.of(draftKey) + more
        val problem = agentFilesProblem(files.map { it.type to it.data.size }, talk.claude)
        if (problem.isEmpty()) SessionFiles.set(draftKey, files) else ui.tell("没有添加附件", problem)
        draw()
    }

    private fun pickFiles() {
        val talk = talk ?: return
        if (talk.sending || readingFiles) return ui.toast("请等上一步完成")
        try {
            startActivityForResult(Intent(Intent.ACTION_GET_CONTENT).setType(if (talk.claude) "*/*" else "image/*")
                .addCategory(Intent.CATEGORY_OPENABLE).putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true), PICK)
        } catch (_: android.content.ActivityNotFoundException) { ui.toast("手机上没有可以选择文件的应用") }
    }

    @Deprecated("The platform picker still answers here")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != PICK || resultCode != RESULT_OK || data == null) return
        val picked = data.clipData?.let { clip -> (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri } } ?: listOfNotNull(data.data)
        if (picked.isEmpty()) return
        val key = draftKey
        readingFiles = true
        draw()
        scope.launch {
            val result = withContext(Dispatchers.IO) { runCatching { picked.take(9).map { SessionFiles.read(applicationContext, it) } } }
            readingFiles = false
            // Another conversation can have been opened while a large photo was scaled.
            if (key == draftKey) result.onSuccess { addFiles(it) }.onFailure { ui.tell("没有添加附件", it.message ?: "读不到选择的文件。") }
            draw()
        }
    }

    private fun useSuggestion(): Boolean {
        val current = talk ?: return false
        val value = current.nextPrompt(input.text, SessionFiles.of(draftKey).isNotEmpty()) ?: return false
        if (suggestion.visibility != View.VISIBLE || suggestion.tag != value || readingFiles) return false
        current.dismissPrompt(value)
        input.setText(value.text)
        input.setSelection(input.length())
        input.requestFocus()
        saveDraft()
        getSystemService(android.view.inputmethod.InputMethodManager::class.java)
            .showSoftInput(input, android.view.inputmethod.InputMethodManager.SHOW_IMPLICIT)
        return true
    }

    private fun drawActions(talk: SessionTalk?) {
        if (talk == null) return
        val typed = input.text.toString().isNotBlank() || SessionFiles.of(draftKey).isNotEmpty()
        val can = canStartAgent(talk.device, talk.provider)
        val busy = talk.active && (talk.claude || talk.task.isNotEmpty())
        val waitTurn = !talk.claude && !talk.guides && (talk.active || talk.running || talk.provisional.isNotEmpty())
        val reason = when {
            !talk.device.online -> "${talk.device.name} 现在连不上，恢复后才能发送。"
            !can -> "${talk.device.name} 上的 ${agentName(talk.provider)} 只能查看历史。"
            talk.fresh && talk.dir.isEmpty() -> "先选择工作目录。"
            !ConsoleHub.ready -> "电脑恢复连接后才能发送。"
            !talk.canAct -> "正在核对会话状态，可以先写草稿。"
            waitTurn && typed -> "这一轮结束后再发送，草稿会保留。"
            talk.unconfirmed.isNotEmpty() && typed -> "请先核对上一条消息有没有送到。"
            else -> ""
        }
        val proposed = if (reason.isEmpty() && !readingFiles) talk.nextPrompt(input.text, SessionFiles.of(draftKey).isNotEmpty()) else null
        if (suggestion.tag != proposed) {
            suggestion.tag = proposed
            suggestedText.text = proposed?.text.orEmpty()
            suggestion.visibility = if (proposed == null) View.GONE else View.VISIBLE
        }
        if (hint.text.toString() != reason) hint.text = reason
        hint.visibility = if (reason.isEmpty()) View.GONE else View.VISIBLE
        val ready = reason.isEmpty() && typed && !talk.sending && (talk.fresh || talk.loaded || talk.task.isNotEmpty())
        val guide = busy && talk.guides && typed && !talk.waitingForAnswer
        input.hint = when {
            talk.fresh -> "描述要做的事"
            talk.fork -> "新会话会带上到这里为止的内容"
            busy && talk.waitingForAnswer -> "可以先排队，或回答上面的问题"
            busy && talk.guides -> "可以先排队，也可以立即引导"
            else -> "继续这个会话"
        }
        actions.redraw(listOf(busy, typed, guide, ready, talk.canAct, talk.sending, talk.cancelling)) {
            orientation = if (guide) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
            fun add(label: String, primary: Boolean, enabled: Boolean, run: () -> Unit) = addView(ui.button(label, primary = primary, action = run).apply {
                isEnabled = enabled
            }, wrap(0, if (childCount > 0) ui.dp(6) else 0))
            if (busy && !typed) add(if (talk.cancelling) "停止中" else "停止", false, talk.canAct && !talk.cancelling) { talk.stop() }
            else {
                add(if (talk.sending) "发送中" else if (busy) "排队" else "发送", true, ready) { submit(false) }
                if (guide) add("引导", false, ready) { submit(true) }
            }
        }
    }

    private fun submit(steer: Boolean, allowBare: Boolean = false) {
        val talk = talk ?: return
        if (steer && talk.waitingForAnswer) return
        val typed = input.text.toString().trim()
        val files = SessionFiles.of(draftKey)
        if (typed.isEmpty() && files.isEmpty() || talk.sending || readingFiles || !talk.canAct) return
        if (talk.bare && talk.fresh && !allowBare) return ui.confirm("在没有 Git 记录的目录里工作？",
            "${talk.dir} 没有 Git 记录，Codex 改动后无法用版本记录撤回。", "继续", true) { submit(steer, true) }
        main.removeCallbacks(draftSaver)
        store.saveDraft(draftKey, typed)
        sentText = typed
        toolsOpen = false
        talk.send(typed.ifEmpty { "请查看附件。" }, files, steer, allowBare)
        stick(true) {}
    }

    private fun choosePermission() {
        val talk = talk ?: return
        ui.choose("权限", agentPermissions(talk.provider).map { row ->
            UiChoice(row.name, row.hint, selected = row.key == talk.permissionNow?.key) { talk.permission = row.key; draw() }
        })
    }

    private fun chooseModel() {
        val talk = talk ?: return
        val body = ui.column()
        val dialog = ui.sheet("模型和思考强度", body)
        fun build() {
            body.removeAllViews()
            val now = talk.modelNow
            val levels = now?.levels.orEmpty()
            if (levels.isNotEmpty() || talk.effortNow.isNotEmpty()) {
                body.addView(ui.note("思考强度" + if (talk.effortFixed) "（由那台设备固定）" else ""), fill(ui.dp(4)))
                val shown = if (talk.effortFixed) listOf(talk.effortNow) else listOf("") + levels
                for (row in shown.chunked(4)) body.addView(ui.chips(*row.map { level ->
                    ui.chip(if (level.isEmpty()) "默认" else effortName(level), level == talk.effortNow) {
                        if (!talk.effortFixed) { talk.effort = level.ifEmpty { "default" }; draw(); build() }
                    }
                }.toTypedArray()), fill(ui.dp(8)))
            }
            body.addView(ui.sectionTitle("模型"))
            if (talk.models.isEmpty()) body.addView(ui.note(talk.modelNote.ifEmpty { "正在读取模型…" }))
            talk.models.forEachIndexed { index, row ->
                if (index > 0) body.addView(ui.divider())
                val current = row == now || now != null && row.matches(now.slug)
                body.addView(ui.actionRow(row.name, listOf(if (row.preset) "默认" else "", if (row.note.isEmpty()) "" else "对应 ${row.note}")
                    .filter { it.isNotEmpty() }.joinToString("，").ifEmpty { null }, null, if (current) "✓" else null) {
                    talk.model = if (row.matches(talk.currentModel)) "" else row.slug
                    if (talk.effort.isNotEmpty() && talk.effort != "default" && talk.effort !in row.levels) talk.effort = ""
                    draw()
                    build()
                }.view)
            }
            body.addView(ui.button("重新读取模型列表") { talk.loadModels(refresh = true); dialog.dismiss() }, fill(ui.dp(14)))
        }
        build()
    }

    /* ---- 更多 ---- */

    private fun menu() {
        val talk = talk ?: return ui.toast("先选择一个会话")
        val known = talk.id.isNotEmpty()
        ui.choose(talk.title.ifEmpty { "会话" }, listOfNotNull(
            UiChoice("查看改动", "与最近一次提交比较", "branch", enabled = talk.dir.isNotEmpty() && talk.panel) { openDiff() },
            UiChoice("用量和额度", icon = "activity") { openUsage() },
            UiChoice("会话信息", "目录、账户、连接的工具和诊断信息", "info") { openInfo() },
            if (!talk.fresh) UiChoice("在同一个目录新建会话", icon = "add") { begin(ConsolePlace(talk.device, talk.dir, talk.binding, talk.projectName), talk.provider) } else null,
            if (known) UiChoice("分出新会话", "带上到这里为止的内容，原会话不变", "branch",
                enabled = !talk.active && canStartAgent(talk.device, talk.provider)) { talk.fork = true; draw(); input.requestFocus() } else null,
            if (known && talk.claude) UiChoice("重命名", icon = "edit") { rename() } else null,
            if (known && talk.claude && talk.managed) UiChoice("结束进程", "会话记录保留，之后还可以继续", "power", danger = true) {
                ui.confirm("结束这个会话的 Claude Code 进程？", "正在做的事会中断，会话记录保留，之后还可以继续。", "结束进程", true) {
                    talk.act("agent.claude.stop", talk.device.args("id" to talk.project, "session" to talk.id)) { if (it == null) ui.toast("已结束进程") else ui.tell("没有结束进程", it) }
                }
            } else null,
        ))
    }

    private fun rename() {
        val talk = talk ?: return
        ui.ask("重命名会话", "名称", talk.title, "重命名") { name ->
            talk.act("agent.claude.rename", talk.device.args("id" to talk.project, "session" to talk.id, "title" to name)) { failure ->
                if (failure == null) { talk.title = name; SessionFeed.stale(talk.device.id); draw() } else ui.tell("没有完成重命名", failure)
            }
        }
    }

    private fun openDiff() {
        val talk = talk ?: return
        val body = ui.column().apply { addView(ui.note("正在读取改动…")) }
        val dialog = ui.sheet("改动", body)
        scope.launch {
            val summary = consoleAsk("agent.workspace.view", talk.device.args("workspace" to talk.dir, "view" to "summary"))
            val diff = if (summary.ok && summary.result.optBoolean("git"))
                consoleAsk("agent.workspace.view", talk.device.args("workspace" to talk.dir, "view" to "diff")) else null
            if (!dialog.isShowing) return@launch
            body.removeAllViews()
            if (!summary.ok || diff?.ok == false) {
                body.addView(ui.note("没有读到改动。" + (if (summary.ok) diff!!.message else summary.message), "warning"))
                return@launch
            }
            if (diff == null) { body.addView(ui.note("这个目录没有 Git 记录，看不到改动。")); return@launch }
            val files = diffFiles(summary.result.strings("entries"), diff.result.text("diff"))
            body.addView(ui.text(summary.result.text("branch").ifEmpty { "没有在分支上" }, 15f, bold = true))
            body.addView(ui.note(if (files.isEmpty()) "没有改动。" else "${files.size} 个文件，+${files.sumOf { it.plus }} −${files.sumOf { it.minus }}"), fill(ui.dp(4)))
            for (file in files) {
                val detail = ui.column().apply { visibility = View.GONE }
                body.addView(ui.actionRow(file.name, if (file.fresh) "新文件" else "+${file.plus} −${file.minus}").view.apply {
                    isEnabled = file.text.isNotEmpty()
                    isFocusable = true
                    setOnClickListener {
                        if (detail.childCount == 0) detail.addView(ui.diff(file.text))
                        detail.visibility = if (detail.visibility == View.GONE) View.VISIBLE else View.GONE
                    }
                })
                body.addView(detail)
            }
            body.addView(ui.note("可能包含你自己的修改。" + if (diff.result.optBoolean("limited") || summary.result.optBoolean("limited")) "改动较大，只显示了一部分。" else ""), fill(ui.dp(12)))
        }
    }

    private fun openUsage() {
        val talk = talk ?: return
        val body = ui.column()
        val dialog = ui.sheet("用量和额度", body)
        val context = talk.live.child("context")
        val used = context.optLong("totalTokens")
        val limit = context.optLong("maxTokens")
        body.addView(ui.text("上下文", 15f, bold = true))
        if (used <= 0) body.addView(ui.note("这个会话还没有上报上下文用量。"), fill(ui.dp(6)))
        else {
            body.addView(ui.note("已用约 ${used / 1000}k" + if (limit > 0) "，共 ${limit / 1000}k" else ""), fill(ui.dp(6)))
            if (limit > 0) body.addView(ui.meter((used * 100 / limit).toInt(), "上下文已用"))
        }
        body.addView(ui.text("${agentName(talk.provider)} 的剩余额度", 15f, bold = true), fill(ui.dp(20)))
        val quota = ui.column().apply { addView(ui.note("正在读取额度…")) }
        body.addView(quota, fill(ui.dp(6)))
        if (!talk.claude && !talk.device.has("agent.codex.limits.v1")) {
            quota.removeAllViews()
            quota.addView(ui.note("更新这台设备的织域后可以看到额度。"))
            return
        }
        call(if (talk.claude) "agent.claude.limits" else "agent.codex.limits", talk.device.args()) { reply ->
            if (!dialog.isShowing) return@call
            quota.removeAllViews()
            val now = System.currentTimeMillis()
            val rows = if (!reply.ok) emptyList() else if (talk.claude) reply.result.child("usage").let { usage ->
                usage.keys().asSequence().filter { it != "extra_usage" }.mapNotNull { key ->
                    val row = usage.optJSONObject(key)?.takeIf { !it.isNull("utilization") } ?: return@mapNotNull null
                    Triple(mapOf("five_hour" to "5 小时", "seven_day" to "7 天")[key] ?: key.replace('_', ' '),
                        row.optDouble("utilization").toInt(), parseTime(row.text("resets_at")))
                }.toList()
            } else reply.result.rows("windows").map { row ->
                val minutes = row.optInt("minutes")
                Triple(if (minutes % 1440 == 0) "${minutes / 1440} 天" else if (minutes % 60 == 0) "${minutes / 60} 小时" else "$minutes 分钟",
                    row.optDouble("used_percent").toInt(), row.optLong("resets_at") * 1000)
            }
            for ((name, percent, reset) in rows) {
                quota.addView(ui.note("$name · 剩 ${100 - percent}%" + if (reset > 0) "，${consoleUntil(reset, now)}重置" else ""), fill(ui.dp(10)))
                quota.addView(ui.meter(percent, "$name 额度已用"))
            }
            if (rows.isEmpty()) quota.addView(ui.note(if (reply.ok) "这个账户没有提供额度信息。" else "没有读到额度。${reply.message}"))
            if (reply.ok && reply.result.has("allowed") && !reply.result.optBoolean("allowed")) quota.addView(ui.note("这个账户现在不能使用常规额度。", "warning"), fill(ui.dp(8)))
        }
    }

    private fun openInfo() {
        val talk = talk ?: return
        val body = ui.column()
        val dialog = ui.sheet("会话信息", body)
        body.addView(ui.deviceTag(talk.device, 15f))
        for ((name, value) in listOf("Agent" to agentName(talk.provider), "运行账户" to talk.account, "目录" to talk.dir, "项目" to talk.projectName)) {
            if (value.isEmpty()) continue
            body.addView(ui.note(name), fill(ui.dp(12)))
            body.addView(ui.text(value, 15f).apply { setTextIsSelectable(true) }, fill(ui.dp(3)))
        }
        if (talk.claude && talk.managed && talk.id.isNotEmpty()) {
            body.addView(ui.sectionTitle("连接的工具"))
            val tools = ui.column().apply { addView(ui.note("正在读取…")) }
            body.addView(tools)
            readTools(talk, tools, dialog)
        }
        body.addView(ui.spacer())
        body.addView(ui.diagnosis(listOf("设备" to talk.device.name, "设备 ID" to talk.device.id, "通过" to ConsoleHub.entryName, "会话 ID" to talk.id,
            "任务编号" to talk.task, "模型" to talk.currentModel, "权限" to talk.permissionNow?.native.orEmpty(),
            "启动方式" to if (!talk.claude || talk.id.isEmpty()) "" else if (talk.managed) "由织域启动" else "在别处启动")))
    }

    private fun readTools(talk: SessionTalk, box: LinearLayout, dialog: Dialog) {
        val args = arrayOf<Pair<String, Any?>>("id" to talk.project, "session" to talk.id)
        call("agent.claude.extensions", talk.device.args(*args)) { reply ->
            if (!dialog.isShowing) return@call
            box.removeAllViews()
            val rows = reply.result.rows("servers")
            if (rows.isEmpty()) box.addView(ui.note(if (reply.ok) "没有连接其他工具，或进程没有在运行。" else reply.message))
            for (row in rows) {
                val status = row.text("status")
                val label = mapOf("connected" to "已连接", "failed" to "连接失败", "needs-auth" to "需要登录", "pending" to "正在连接", "disabled" to "已停用")[status] ?: status
                box.addView(ui.actionRow(row.text("name"), label).view)
                if (status == "failed") box.addView(ui.button("重新连接") {
                    call("agent.claude.mcp_reconnect", talk.device.args(*args, "server" to row.text("name"))) { again ->
                        if (!again.ok) ui.tell("没有重新连接", again.message)
                        if (dialog.isShowing) readTools(talk, box, dialog)
                    }
                })
            }
        }
    }

    companion object {
        private const val OWN = "\u0000"
        private const val PICK = 41

        internal fun intent(activity: Activity, row: AgentSession): Intent =
            Intent(activity, SessionActivity::class.java).putExtras(bundle(row, null))

        internal fun intent(activity: Activity, place: ConsolePlace, provider: String): Intent =
            Intent(activity, SessionActivity::class.java).putExtras(bundle(AgentSession(place.device.id, provider,
                workspace = place.path, projectPath = place.path), null).apply {
                putString("binding", place.binding?.toString())
                putString("projectName", place.name)
            })

        private fun bundle(row: AgentSession, talk: SessionTalk?) = Bundle().apply {
            putString("device", row.device)
            val target = ConsoleHub.device(row.device)
            if (talk != null || target != null) {
                putString("viewer", talk?.viewer ?: ConsoleHub.sessionViewer)
                putString("owner", talk?.owner ?: target?.sessionOwner(row.provider))
            }
            putString("provider", row.provider)
            putString("id", row.id)
            putString("title", row.title)
            putString("dir", row.workspace)
            putString("project", row.project)
            putString("projectPath", row.projectPath)
            putBoolean("managed", row.managed)
            putString("task", row.task?.takeIf { row.id.isEmpty() || taskOpen(it.phase) }?.id)
            if (talk != null) {
                putString("binding", talk.binding?.toString())
                putString("projectName", talk.projectName)
                putString("model", talk.model)
                putString("effort", talk.effort)
                putString("permission", talk.permission)
            }
        }
    }
}
