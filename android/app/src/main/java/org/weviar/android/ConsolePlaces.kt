package org.weviar.android

import android.app.Dialog
import android.widget.LinearLayout
import org.json.JSONObject

internal data class ProjectDirectory(
    val id: String, val device: String, val deviceName: String, val member: String, val incarnation: String,
    val path: String, val available: Boolean,
)
internal data class ConsoleProject(val id: String, val name: String, val directories: List<ProjectDirectory>)

/** Registered projects as the chosen computer knows them. */
internal object ProjectCatalog {
    var projects: List<ConsoleProject> = emptyList(); private set
    var error = ""; private set
    var at = 0L; private set
    private var owner = ""

    fun read(force: Boolean = false, done: () -> Unit) {
        val entry = ConsoleHub.entry?.key ?: return done()
        if (entry != owner) { projects = emptyList(); error = ""; at = 0; owner = entry }
        if (!force && System.currentTimeMillis() - at < 30_000) return done()
        ConsoleHub.call("project.workspace.list", JSONObject()) { reply ->
            if (entry != ConsoleHub.entry?.key) return@call
            at = System.currentTimeMillis()
            error = if (reply.ok) "" else reply.message
            if (reply.ok) projects = reply.result.rows("projects").map { row ->
                ConsoleProject(row.text("id"), row.text("name"), row.rows("directories").map { dir ->
                    ProjectDirectory(dir.text("id"), dir.text("device_id"), dir.text("device_name"), dir.text("member"),
                        dir.text("incarnation"), dir.text("path"), dir.optBoolean("available") && dir.optBoolean("active", true))
                })
            }
            done()
        }
    }

    /** The exact directory a project session runs in. Codex and Claude Code check it before starting. */
    fun binding(project: ConsoleProject, directory: ProjectDirectory): JSONObject = jsonOf("project_id" to project.id,
        "directory_id" to directory.id, "working_directory" to directory.path, "member" to directory.member,
        "incarnation" to directory.incarnation)
}

internal data class ConsolePlace(val device: ConsoleDevice, val path: String, val binding: JSONObject? = null, val name: String = "")

internal val ConsoleDevice.storageSource: String get() = if (local) "local" else "peer/$id"

/** Walk the folders of one device and return the path that device itself uses. */
internal class FolderPicker(private val page: ConsoleActivity, private val device: ConsoleDevice, private val done: (String) -> Unit) {
    private val ui = page.ui
    private val body = ui.column()
    private var dialog: Dialog? = null
    private var ticket = 0

    fun open(start: String = "") {
        dialog = ui.sheet("${device.name} 的文件夹", body)
        load(start.ifEmpty { "/" }, null, emptyList())
    }

    private fun load(path: String, after: Any?, before: List<JSONObject>) {
        val mine = ++ticket
        if (after == null) { body.removeAllViews(); body.addView(ui.note("正在读取…")) }
        page.call("storage.directory.browse", jsonOf("project_directory" to true, "after" to after,
            "location" to jsonOf("source" to device.storageSource, "path" to path,
                "connection" to device.connection.takeIf { !device.local }))) { reply ->
            if (mine != ticket || dialog?.isShowing != true) return@call
            if (reply.ok) draw(reply.result, before + reply.result.rows("entries")) else {
                body.removeAllViews()
                body.addView(ui.note("没有读到这个文件夹。${reply.message}", "warning"))
                body.addView(ui.button("重试") { load(path, after, before) }, fill(ui.dp(12)))
                if (path != "/") body.addView(ui.button("回到最上层") { load("/", null, emptyList()) }, fill(ui.dp(8)))
            }
        }
    }

    private fun draw(data: JSONObject, entries: List<JSONObject>) {
        body.removeAllViews()
        val native = data.text("native_path")
        val path = data.text("path")
        body.addView(ui.note(native.ifEmpty { "选择一个磁盘或文件夹" }))
        if (native.isNotEmpty()) body.addView(ui.button("使用这个文件夹", primary = true) { dialog?.dismiss(); done(native) }, fill(ui.dp(10)))
        val parent = data.text("parent")
        if (parent.isNotEmpty() && parent != path) body.addView(ui.actionRow("上一层", null, "back") { load(parent, null, emptyList()) }.view)
        val folders = entries.filter { it.optBoolean("directory") }
        for (row in folders) {
            body.addView(ui.divider())
            body.addView(ui.actionRow(row.text("name"), null, "folder") { load(row.text("path"), null, emptyList()) }.view)
        }
        val next = data.opt("next").takeUnless { it == null || it == JSONObject.NULL }
        if (folders.isEmpty()) body.addView(ui.note(if (next == null) "里面没有文件夹。" else "这一页没有文件夹。"), fill(ui.dp(10)))
        if (next != null) body.addView(ui.button("继续加载") { load(path, next, entries) }, fill(ui.dp(10)))
    }
}

/** Where a new session works: used before, registered in a project, or any folder of an online device. */
internal class PlacePicker(private val page: ConsoleActivity, private val done: (ConsolePlace) -> Unit) {
    private val ui = page.ui
    private val body = ui.column()
    private var dialog: Dialog? = null

    fun open() {
        dialog = ui.sheet("在哪里工作", body)
        draw()
        ProjectCatalog.read { if (dialog?.isShowing == true) draw() }
    }

    private fun pick(place: ConsolePlace) { dialog?.dismiss(); done(place) }

    private fun usable(id: String): ConsoleDevice? = ConsoleHub.device(id)?.takeIf { device ->
        canStartAgent(device, "claude") || canStartAgent(device, "codex")
    }

    private fun draw() {
        body.removeAllViews()
        val hosts = ConsoleHub.devices.filter { usable(it.id) != null }
        if (hosts.isEmpty()) {
            body.addView(ui.note("现在没有能运行 Codex 或 Claude Code 的在线设备。"))
            return
        }
        body.addView(ui.sectionTitle("选一台设备的文件夹"))
        for (row in hosts.chunked(2)) body.addView(ui.chips(*row.map { device -> ui.chip(device.name, icon = "folder") { choose(device) } }
            .toTypedArray()), fill(ui.dp(6)))
        val used = SessionFeed.directories().mapNotNull { row -> usable(row.device)?.let { ConsolePlace(it, row.workspace) } }.take(12)
        section("用过的目录", used.map { it to folderName(it.path) })
        for (project in ProjectCatalog.projects) section(project.name, project.directories.mapNotNull { directory ->
            val device = usable(directory.device)?.takeIf { directory.available } ?: return@mapNotNull null
            ConsolePlace(device, directory.path, ProjectCatalog.binding(project, directory), project.name) to device.name
        })
    }

    private fun section(title: String, rows: List<Pair<ConsolePlace, String>>) {
        if (rows.isEmpty()) return
        body.addView(ui.sectionTitle(title))
        rows.forEachIndexed { index, (place, label) ->
            if (index > 0) body.addView(ui.divider())
            val row = ui.actionRow(label, null, if (place.binding == null) "folder" else "project") { pick(place) }
            (row.title.parent as LinearLayout).apply {
                val line = ui.row()
                if (place.binding == null) line.addView(ui.deviceTag(place.device))
                line.addView(ui.note(place.path), grow(if (place.binding == null) ui.dp(8) else 0))
                addView(line, fill(ui.dp(5)))
            }
            body.addView(row.view)
        }
    }

    private fun choose(device: ConsoleDevice) {
        ui.choose(device.name, listOf(
            UiChoice("浏览文件夹", icon = "folder") { FolderPicker(page, device) { pick(ConsolePlace(device, it)) }.open() },
            UiChoice("输入完整路径", icon = "edit") {
                ui.ask("${device.name} 上的路径", if (device.platform == "windows") "例如 C:\\code\\demo" else "例如 /home/me/demo") {
                    pick(ConsolePlace(device, it))
                }
            },
        ))
    }
}
