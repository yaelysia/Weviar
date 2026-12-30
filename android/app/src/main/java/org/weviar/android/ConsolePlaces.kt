package org.weviar.android

import android.app.Dialog
import android.widget.LinearLayout
import org.json.JSONObject

internal data class ProjectDirectory(
    val id: String, val device: String, val deviceName: String, val member: String, val incarnation: String,
    val path: String, val problem: String,
) {
    val available: Boolean get() = problem.isEmpty()
}
internal data class ConsoleProject(val id: String, val name: String, val directories: List<ProjectDirectory>)

/** Registered projects as the chosen computer knows them. */
internal object ProjectCatalog {
    var projects: List<ConsoleProject> = emptyList(); private set
    var error = ""; private set
    var at = 0L; private set
    private var owner = ""
    private var ticket = 0

    fun read(force: Boolean = false, done: () -> Unit) {
        val entry = ConsoleHub.entry?.key ?: return done()
        if (entry != owner) { projects = emptyList(); error = ""; at = 0; owner = entry }
        if (!force && System.currentTimeMillis() - at < 30_000) return done()
        val mine = ++ticket
        ConsoleHub.call("project.workspace.list", JSONObject()) { reply ->
            // A slow answer from before a change must not replace the newer list.
            if (entry != ConsoleHub.entry?.key || mine != ticket) return@call done()
            at = System.currentTimeMillis()
            error = if (reply.ok) "" else reply.message
            if (reply.ok) projects = reply.result.rows("projects").map { row ->
                ConsoleProject(row.text("id"), row.text("name"), row.rows("directories").map { dir ->
                    ProjectDirectory(dir.text("id"), dir.text("device_id"), dir.text("device_name"), dir.text("member"),
                        dir.text("incarnation"), dir.text("path"), directoryProblem(dir.optBoolean("available"),
                            dir.optBoolean("active", true), dir.optBoolean("device_online", true),
                            if (dir.isNull("path_available")) null else dir.optBoolean("path_available")))
                })
            }
            done()
        }
    }

    fun find(id: String): ConsoleProject? = projects.find { it.id == id }

    /** A remembered directory as it is registered now, or null once that registration is gone. */
    fun current(saved: JSONObject): JSONObject? {
        if (at == 0L || error.isNotEmpty() || owner != ConsoleHub.entry?.key) return saved
        val project = find(saved.text("project_id")) ?: return null
        return project.directories.find { it.id == saved.text("directory_id") }?.let { binding(project, it) }
    }

    /** The exact directory a project session runs in. Codex and Claude Code check it before starting. */
    fun binding(project: ConsoleProject, directory: ProjectDirectory): JSONObject = jsonOf("project_id" to project.id,
        "directory_id" to directory.id, "working_directory" to directory.path, "member" to directory.member,
        "incarnation" to directory.incarnation)
}

/**
 * Registrations are kept by the chosen computer and shared from there. The same request id never
 * registers twice, so an unanswered new entry can be sent again unchanged.
 */
internal fun ConsoleActivity.changeProject(label: String, id: String, arguments: JSONObject, done: (Boolean) -> Unit) {
    val own = ConsoleHub.devices.find { it.local }?.incarnation.orEmpty()
    if (!ConsoleHub.ready) return ui.toast("电脑恢复连接后再试")
    if (own.isEmpty()) return ui.toast("${ConsoleHub.entryName} 还没有加入织域，不能登记项目")
    ui.toast("正在$label…")
    call(id, arguments.put("local_incarnation", own)) { reply ->
        if (reply.ok) ui.toast("已$label")
        else if (reply.unknown && arguments.has("request_id")) ui.confirm("没有收到结果", "可以再试一次，不会重复登记。", "再试一次") {
            changeProject(label, id, arguments, done)
        } else ui.tell(if (reply.unknown) "没有收到结果" else "没有完成$label",
            if (reply.unknown) "登记已经重新读取，请核对现在的内容。" else reply.message)
        ProjectCatalog.read(force = true) { if (!isDestroyed) done(reply.ok) }
    }
}

/** Pick a folder on a device for a registration. Offline devices take a typed path. */
internal fun ConsoleActivity.pickDirectory(device: ConsoleDevice, start: String = "", done: (String) -> Unit) {
    val windows = device.platform == "windows"
    fun typed() = ui.ask("${device.name} 上的完整路径", if (windows) "例如 C:\\code\\demo" else "例如 /home/me/demo", start) { path ->
        if (absolutePath(path, windows)) done(path) else ui.toast("请填写完整路径")
    }
    if (!device.online) return typed()
    ui.choose(device.name, listOf(
        UiChoice("浏览文件夹", icon = "folder") { FolderPicker(this, device, done = done).open() },
        UiChoice("输入完整路径", icon = "edit") { typed() },
    ))
}

/** A folder that is already covered does not need another registration. */
internal fun ConsoleActivity.checkOverlap(device: ConsoleDevice, path: String, except: String = "", done: () -> Unit) {
    val hits = ProjectCatalog.projects.flatMap { project -> project.directories
        .filter { it.device == device.id && it.id != except }
        .map { Triple(project, it, pathRelation(path, it.path, device.platform == "windows")) } }
        .filter { it.third != PathRelation.None }
    val hit = hits.minByOrNull { it.third.ordinal } ?: return done()
    val (project, directory, relation) = hit
    when (relation) {
        PathRelation.Same -> ui.confirm("已经登记过", "项目「${project.name}」已经登记了 ${directory.path}。仍然再登记一次？", "仍然登记", onConfirm = done)
        PathRelation.Inside -> ui.confirm("上层目录已登记", "项目「${project.name}」登记的 ${directory.path} 已经包含这个文件夹，通常不用再登记。", "仍然登记", onConfirm = done)
        else -> ui.confirm("会包含已登记的目录", "这个文件夹里有项目「${project.name}」登记的 ${directory.path}。", "仍然登记", onConfirm = done)
    }
}

internal fun ConsoleActivity.createProject(device: ConsoleDevice, done: () -> Unit) = pickDirectory(device) { path ->
    checkOverlap(device, path) {
        ui.ask("项目名称", "其他设备也会看到这个名称", folderName(path), "新建") { name ->
            changeProject("新建项目", "project.workspace.create", jsonOf("name" to name, "path" to path, "device_id" to device.id,
                "member" to device.member, "incarnation" to device.incarnation, "request_id" to hexId(32))) { done() }
        }
    }
}

internal data class ConsolePlace(val device: ConsoleDevice, val path: String, val binding: JSONObject? = null, val name: String = "")

internal val ConsoleDevice.storageSource: String get() = if (local) "local" else "peer/$id"

/** Where a copy starts or ends on a device. A remote one is bound to the connection it was read through. */
internal fun ConsoleDevice.location(path: String): JSONObject = jsonOf("source" to storageSource, "path" to path,
    "connection" to connection.takeIf { !local })

/** A file or folder picked on a device, in the form a copy takes. */
internal class PickedEntry(val name: String, val directory: Boolean, val location: JSONObject)

/**
 * Walk the folders of one device and return the path that device itself uses.
 * With [entry] the files are listed too, and a file or a whole folder is returned instead.
 */
internal class FolderPicker(private val page: ConsoleActivity, private val device: ConsoleDevice,
    private val entry: ((PickedEntry) -> Unit)? = null, private val done: (String) -> Unit = {}) {
    private val ui = page.ui
    private val body = ui.column()
    private var dialog: Dialog? = null
    private var ticket = 0
    private var home = ""

    /** Start in the account's home folder. The top level is one step away when that is unknown. */
    fun open() {
        dialog = ui.sheet("${device.name} 的文件夹", body)
        body.addView(ui.note("正在读取…"))
        page.call("storage.source.list", JSONObject()) { reply ->
            if (dialog?.isShowing != true) return@call
            val source = reply.result.rows("sources").find { it.text("id") == device.storageSource }
            home = source.rows("shortcuts").find { it.text("id") == "home" }?.text("path").orEmpty()
            load(home.ifEmpty { "/" }, null, emptyList())
        }
    }

    private fun load(path: String, after: Any?, before: List<JSONObject>) {
        val mine = ++ticket
        if (after == null) { body.removeAllViews(); body.addView(ui.note("正在读取…")) }
        page.call("storage.directory.browse", jsonOf("project_directory" to true, "after" to after,
            "location" to device.location(path))) { reply ->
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
        if (native.isNotEmpty()) body.addView(ui.button(if (entry == null) "使用这个文件夹" else "复制整个文件夹", primary = entry == null) {
            dialog?.dismiss()
            entry?.invoke(PickedEntry(folderName(native), true, device.location(path))) ?: done(native)
        }, fill(ui.dp(10)))
        val parent = data.text("parent")
        if (parent.isNotEmpty() && parent != path) body.addView(ui.actionRow("上一层", null, "back") { load(parent, null, emptyList()) }.view)
        // Hidden folders come last: on a phone they would otherwise fill the first screen.
        val folders = entries.filter { it.optBoolean("directory") }.sortedBy { it.text("name").startsWith(".") }
        for (row in folders) {
            body.addView(ui.divider())
            body.addView(ui.actionRow(row.text("name"), null, "folder") { load(row.text("path"), null, emptyList()) }.view)
        }
        val files = if (entry == null) emptyList() else entries.filter { !it.optBoolean("directory") }
        for (row in files) {
            val broken = row.text("path_error")
            body.addView(ui.divider())
            body.addView(ui.actionRow(row.text("name"), broken.ifEmpty { byteSize(row.optLong("size", -1)) }, "file", null,
                if (broken.isNotEmpty()) null else ({ dialog?.dismiss(); entry?.invoke(PickedEntry(row.text("name"), false, device.location(row.text("path")))) })).view)
        }
        val next = data.opt("next").takeUnless { it == null || it == JSONObject.NULL }
        val kind = if (entry == null) "文件夹" else "内容"
        if (folders.isEmpty() && files.isEmpty()) body.addView(ui.note(if (next == null) "里面没有$kind。" else "这一页没有$kind。"), fill(ui.dp(10)))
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
