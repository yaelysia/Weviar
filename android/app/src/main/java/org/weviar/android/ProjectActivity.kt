package org.weviar.android

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.text.TextUtils
import android.view.View
import android.widget.LinearLayout

/** One project: where its folders are and which sessions work in them. */
class ProjectActivity : ConsoleActivity() {
    private lateinit var screen: UiScreen
    private lateinit var entryBox: LinearLayout
    private lateinit var folders: LinearLayout
    private lateinit var sessions: LinearLayout
    private lateinit var id: String
    private var name = ""
    private var known: ConsoleProject? = null
    private var missing = false
    private val rows = LinkedHashMap<String, List<AgentSession>>()
    private val failed = LinkedHashMap<String, String>()
    private val reading = HashSet<String>()
    private var at = 0L
    private val feed = { if (::sessions.isInitialized) draw() }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        id = intent.getStringExtra(ID).orEmpty()
        name = intent.getStringExtra(NAME).orEmpty()
        known = ProjectCatalog.find(id)
        screen = ui.screen(name.ifEmpty { "项目" }, " ", onRefresh = { ConsoleHub.refresh(force = true); reload(true) }, onBack = { goBack() })
        (screen.root.getChildAt(0) as LinearLayout).addView(ui.iconButton("more", "更多操作") { menu() })
        entryBox = ui.column()
        folders = ui.column()
        sessions = ui.column()
        screen.body.addView(entryBox)
        screen.body.addView(folders)
        screen.body.addView(sessions)
        AndroidNavigation.setDetailContent(this, screen.root)
        draw()
    }

    override fun consoleChanged() {
        if (!::sessions.isInitialized) return
        if (visible) reload(false)
        draw()
    }

    override fun onStart() { super.onStart(); SessionFeed.observe(feed) }
    override fun onStop() { SessionFeed.removeObserver(feed); super.onStop() }

    override fun tick() {
        if (System.currentTimeMillis() - at > 30_000) reload(false)
        hosts().forEach { SessionFeed.refresh(device = it.id) }
    }

    private fun hosts() = known?.directories?.mapNotNull { ConsoleHub.device(it.device) }?.distinctBy { it.id }.orEmpty()

    private fun reload(force: Boolean) {
        if (!ConsoleHub.ready) return
        ProjectCatalog.read(force) {
            if (isDestroyed) return@read
            val next = ProjectCatalog.find(id)
            missing = next == null && ProjectCatalog.error.isEmpty() && ProjectCatalog.at > 0
            if (next != null) known = next
            if (force || System.currentTimeMillis() - at > 25_000) readSessions()
            draw()
        }
    }

    private fun readSessions() {
        at = System.currentTimeMillis()
        val project = known ?: return
        val hosts = hosts()
        rows.keys.retainAll(hosts.flatMap { listOf("${it.id}/codex", "${it.id}/claude") }.toSet())
        for (device in hosts) {
            if (!device.online || !device.has("project.agent.mcp.v1")) continue
            for (agent in agentSources(device).map { it.first }) {
                val key = "${device.id}/$agent"
                if (!reading.add(key)) continue
                call("project.agent.sessions", device.args("project_id" to project.id, "agent" to agent)) { reply ->
                    reading -= key
                    if (reply.ok) {
                        failed -= key
                        rows[key] = reply.result.rows("sessions").map { row ->
                            // A Codex row is a task; the session it ran in has its own id.
                            val session = row.text("native_session_id").ifEmpty { row.text("id") }
                            AgentSession(device.id, agent, session, row.text("label").takeIf { it != session }.orEmpty(),
                                row.text("path"), parseTime(row.text("updated_at").ifEmpty { row.text("created_at") }), row.text("phase"),
                                true, row.text("native_project_id"), row.text("path"))
                        }
                    } else failed[key] = "${device.name} 的 ${agentName(agent)}：${reply.message}"
                    draw()
                }
            }
        }
    }

    private fun draw() {
        val project = known
        screen.title.text = project?.name ?: name.ifEmpty { "项目" }
        screen.subtitle?.text = if (ConsoleHub.ready) "${project?.directories?.size ?: 0} 个目录" else entryLine()
        drawEntry(entryBox)
        folders.redraw(listOf(project, missing, ProjectCatalog.error, ConsoleHub.devices, ConsoleHub.ready)) {
            if (missing) addView(ui.note("这个项目的登记已经被移除，设备上的文件不受影响。", "warning"), fill(ui.dp(8)))
            if (ProjectCatalog.error.isNotEmpty()) addView(ui.note("没有读到最新登记。${ProjectCatalog.error}", "warning"), fill(ui.dp(8)))
            if (project == null) {
                if (!missing) addView(ui.note("正在读取…"), fill(ui.dp(8)))
                return@redraw
            }
            addView(ui.sectionTitle("目录"))
            addView(ui.card(4).apply {
                project.directories.forEachIndexed { index, directory ->
                    if (index > 0) addView(ui.divider())
                    addView(folder(project, directory))
                }
            })
            if (!missing) addView(ui.button("添加目录") { addDirectory(project) }.apply { isEnabled = ConsoleHub.ready }, fill(ui.dp(12)))
        }
        val shown = shown()
        val blocked = hosts().filter { it.online && agentSources(it).isNotEmpty() && !it.has("project.agent.mcp.v1") }
        val now = System.currentTimeMillis()
        sessions.redraw(listOf(shown, failed.values.toList(), reading.isEmpty(), blocked, consoleWhen(shown.firstOrNull()?.time ?: 0, now))) {
            if (project == null) return@redraw
            addView(ui.sectionTitle("会话"))
            if (shown.isNotEmpty()) addView(ui.card(4).apply {
                shown.forEachIndexed { index, row ->
                    if (index > 0) addView(ui.divider())
                    addView(sessionLine(row, sessionState(row), now))
                }
            }) else if (reading.isNotEmpty()) addView(ui.note("正在读取…"))
            else if (failed.isEmpty()) addView(ui.note("还没有会话。点一个目录可以在里面新建。"))
            if (failed.isNotEmpty()) addView(ui.note("没有读到下面这些会话，过一会儿会再读一次。\n${failed.values.joinToString("\n")}", "warning"), fill(ui.dp(10)))
            if (blocked.isNotEmpty()) addView(ui.note("${blocked.joinToString("、") { it.name }} 的织域版本较旧，不能按项目列出会话。可以在「会话」页按目录查看。"), fill(ui.dp(10)))
        }
    }

    /** The project lists its finished sessions. The session list knows titles, states and what is still running. */
    private fun shown(): List<AgentSession> {
        val listed = SessionFeed.rows()
        val byKey = listed.associateBy { it.key }
        val own = rows.values.flatten().map { row ->
            byKey[row.key]?.let { if (it.title.isEmpty()) it.copy(title = row.title) else it } ?: row
        }
        val places = known?.directories?.mapNotNull { dir -> ConsoleHub.device(dir.device)?.let { it.id to dir.path } }.orEmpty()
        val running = listed.filter { row -> (row.device to row.workspace) in places && sessionState(row)?.let { it.busy || it.waiting } == true }
        return (own + running).distinctBy { it.key }.sortedByDescending { it.time }
    }

    private fun folder(project: ConsoleProject, directory: ProjectDirectory): View {
        val device = ConsoleHub.device(directory.device)
        val row = ui.actionRow(folderName(directory.path), null, "folder") { folderMenu(project, directory) }
        (row.title.parent as LinearLayout).apply {
            addView(ui.row().apply {
                if (device != null) addView(ui.deviceTag(device)) else addView(ui.note(directory.deviceName), wrap())
                if (directory.problem.isNotEmpty()) addView(ui.badge(directory.problem, "warning"), wrap(ui.dp(8)))
            }, fill(ui.dp(5)))
            addView(ui.note(directory.path).apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.MIDDLE }, fill(ui.dp(4)))
        }
        return row.view
    }

    private fun folderMenu(project: ConsoleProject, directory: ProjectDirectory) {
        val device = ConsoleHub.device(directory.device)
        val usable = ConsoleHub.ready && device?.online == true && directory.available
        val reason = when { !ConsoleHub.ready -> "电脑连接已中断"; directory.problem.isNotEmpty() -> directory.problem; device?.online != true -> "设备离线"; else -> "" }
        val choices = ArrayList<UiChoice>()
        if (device != null) for (agent in listOf("claude", "codex")) {
            val able = canStartAgent(device, agent)
            if (!able && usable) continue
            choices += UiChoice("新建 ${agentName(agent)} 会话", reason, "add", enabled = usable && able) {
                startActivity(SessionActivity.intent(this, ConsolePlace(device, directory.path, ProjectCatalog.binding(project, directory), project.name), agent))
            }
        }
        if (device?.has("terminal.sessions") == true) choices += UiChoice("在这里打开终端", reason, "terminal", enabled = usable) {
            newTerminal(device, directory.path)
        }
        if (device != null && !device.phone) choices += UiChoice("更改目录", "改到这台设备的另一个文件夹，不移动文件", "edit", enabled = ConsoleHub.ready) {
            pickDirectory(device, directory.path) { path ->
                checkOverlap(device, path, directory.id) {
                    changeProject("更改目录", "project.directory.update", jsonOf("project_id" to project.id, "directory_id" to directory.id,
                        "device_id" to device.id, "member" to device.member, "incarnation" to device.incarnation, "path" to path)) { reload(true) }
                }
            }
        }
        if (directory.problem.startsWith("设备已重新加入") && device != null) choices += UiChoice("按现在的设备更新登记", "路径不变", "refresh", enabled = ConsoleHub.ready) {
            changeProject("更新登记", "project.directory.update", jsonOf("project_id" to project.id, "directory_id" to directory.id,
                "device_id" to device.id, "member" to device.member, "incarnation" to device.incarnation, "path" to directory.path)) { reload(true) }
        }
        val last = project.directories.size <= 1
        choices += UiChoice("移除登记", if (last) "最后一个目录不能单独移除，可以移除整个项目" else "保留设备上的文件", "trash",
            enabled = ConsoleHub.ready && !last, danger = !last) {
            ui.confirm("移除这个目录的登记？", "项目「${project.name}」不再包含 ${directory.path}。设备上的文件会保留。", "移除登记", true) {
                changeProject("移除登记", "project.directory.remove", jsonOf("project_id" to project.id, "directory_id" to directory.id)) { reload(true) }
            }
        }
        ui.choose(folderName(directory.path), choices)
    }

    private fun addDirectory(project: ConsoleProject) {
        val hosts = ConsoleHub.devices.filter { !it.phone && it.member.isNotEmpty() && it.incarnation.isNotEmpty() }
        ui.choose("在哪台设备上", hosts.map { device ->
            UiChoice(device.name, if (device.online) systemName(device.platform) else "离线，需要手动输入路径", "computer") {
                pickDirectory(device) { path ->
                    checkOverlap(device, path) {
                        changeProject("添加目录", "project.directory.add", jsonOf("project_id" to project.id, "path" to path, "device_id" to device.id,
                            "member" to device.member, "incarnation" to device.incarnation, "request_id" to hexId(32))) { reload(true) }
                    }
                }
            }
        }, "还没有可以登记目录的电脑。")
    }

    private fun menu() {
        val project = known ?: return
        val able = ConsoleHub.ready && !missing
        ui.choose(project.name, listOf(
            UiChoice("重命名", icon = "edit", enabled = able) {
                ui.ask("项目名称", "其他设备也会看到这个名称", project.name, "保存") { next ->
                    if (next != project.name) changeProject("重命名", "project.workspace.rename", jsonOf("project_id" to project.id, "name" to next)) { reload(true) }
                }
            },
            UiChoice("移除项目", "只移除登记，保留所有设备上的文件", "trash", enabled = able, danger = able) {
                ui.confirm("移除项目「${project.name}」？", "所有设备上都不再显示这个项目。文件和已有会话会保留。", "移除项目", true) {
                    changeProject("移除项目", "project.workspace.remove", jsonOf("project_id" to project.id)) { ok -> if (ok) finish() else reload(true) }
                }
            },
        ))
    }

    companion object {
        private const val ID = "project"
        private const val NAME = "name"
        internal fun intent(activity: Activity, project: ConsoleProject): Intent =
            Intent(activity, ProjectActivity::class.java).putExtra(ID, project.id).putExtra(NAME, project.name)
    }
}

/** Projects with a folder on this device. */
internal class ProjectsPanel(page: DeviceActivity) : DevicePanel(page) {
    private val body = ui.column()
    init { view.addView(body) }

    override fun show() { load(false); draw() }
    override fun tick() = load(false)
    override fun reload() = load(true)
    private fun load(force: Boolean) { if (ConsoleHub.ready) ProjectCatalog.read(force) { if (!page.isDestroyed) draw() } }

    private fun draw() {
        val target = device ?: return
        val rows = ProjectCatalog.projects.mapNotNull { project ->
            project.directories.filter { it.device == target.id }.takeIf { it.isNotEmpty() }?.let { project to it }
        }
        body.redraw(listOf(rows, ProjectCatalog.error, ProjectCatalog.at > 0, ConsoleHub.ready)) {
            if (ProjectCatalog.error.isNotEmpty()) addView(ui.note("没有读到最新登记。${ProjectCatalog.error}", "warning"), fill(ui.dp(10)))
            if (rows.isEmpty()) {
                addView(ui.note(if (ProjectCatalog.at == 0L && ConsoleHub.ready) "正在读取…"
                    else "这台设备上还没有登记项目。登记后，Codex、Claude Code 和其他设备都能认出这个目录。"), fill(ui.dp(12)))
            } else addView(ui.card(4).apply {
                rows.forEachIndexed { index, (project, directories) ->
                    if (index > 0) addView(ui.divider())
                    val problem = directories.firstOrNull { !it.available }?.problem.orEmpty()
                    val elsewhere = project.directories.size - directories.size
                    addView(ui.actionRow(project.name, directories.joinToString("\n") { it.path } +
                        (if (elsewhere > 0) "\n另有 $elsewhere 个目录在其他设备" else ""), "project", problem.ifEmpty { null }) {
                        page.startActivity(ProjectActivity.intent(page, project))
                    }.view)
                }
            }, fill(ui.dp(12)))
            addView(ui.button("新建项目") { page.device?.let { page.createProject(it) { draw() } } }.apply { isEnabled = ConsoleHub.ready }, fill(ui.dp(12)))
        }
    }
}
