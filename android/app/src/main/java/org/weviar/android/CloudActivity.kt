package org.weviar.android

import android.app.Activity
import android.app.Dialog
import android.content.Intent
import android.os.Bundle
import android.text.InputType
import android.text.TextUtils
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import org.json.JSONObject

/**
 * One cloud drive as the chosen computer lists it. The device that holds the Rclone account does
 * every read and copy, and counts the traffic. [record] is its own report and may arrive later.
 */
internal class CloudDrive(row: JSONObject, private val record: JSONObject?, entry: ConsoleDevice?) {
    val source = row.text("id")
    private val shared = source.startsWith("cloud/")
    private val remote = row.text("remote_name").ifEmpty { source.removePrefix("remote/") }
    val title: String = remote
    val device: ConsoleDevice? = if (shared) ConsoleHub.device(row.text("owner_device")) else entry
    val owner: String = device?.name ?: row.text("owner_name")
    private val connection = row.text("connection")
    val stale = row.text("status") == "offline"
    val known: Boolean get() = record != null
    val policy: JSONObject = record.child("policy")
    val usage: JSONObject = record.child("usage")
    val history: List<JSONObject> = record.rows("history")
    val legacy = (record?.optLong("legacy_unallocated") ?: 0) > 0

    /** Writes and capacity reads name the account's own device and the connection they were read through. */
    fun args(vararg extra: Pair<String, Any?>): JSONObject = jsonOf("device" to if (shared) device?.id else "local",
        "connection" to connection.takeIf { shared }, "remote" to if (shared) source else remote, *extra)
    fun location(path: String, entry: JSONObject? = null): JSONObject = jsonOf("source" to source, "path" to path,
        "connection" to connection.takeIf { shared }, "object_id" to entry?.text("object_id")?.ifEmpty { null })

    fun limit(key: String): Long? = if (policy.isNull(key)) null else policy.optLong(key)
    fun used(direction: String, day: Boolean): Long = usage.child(direction).optLong(if (day) "today" else "bytes")
    fun remaining(direction: String, day: Boolean): Long? =
        usage.child(direction).let { if (day) it.number("day_remaining") else it.number("remaining") }
    val near: Boolean get() = listOf("upload", "download").any { direction ->
        quotaNear(used(direction, true), limit("${direction}_day_limit")) || quotaNear(used(direction, false), limit("${direction}_limit"))
    }
    val running: Boolean get() = listOf("upload", "download").any { usage.child(it).optBoolean("running") }

    fun space(value: JSONObject): String {
        val quota = value.child("quota")
        return cloudSpace(quota.number("free"), quota.optBoolean("free_estimated"), quota.number("total"), quota.number("used"))
    }
}

internal fun JSONObject.number(key: String): Long? = if (isNull(key)) null else optLong(key, -1).takeIf { it >= 0 }

/** Cloud drives of the whole mesh: capacity, traffic limits, files and copies between a drive and a device. */
class CloudActivity : ConsoleActivity() {
    private lateinit var screen: UiScreen
    private lateinit var entryBox: LinearLayout
    private lateinit var listBox: LinearLayout
    private lateinit var factBox: LinearLayout
    private lateinit var fileBox: LinearLayout
    private var sources: List<JSONObject>? = null
    private var drives: List<CloudDrive>? = null
    /** Each device's own report by device ID, with the traffic, limits and last capacity of its drives. */
    private val reports = HashMap<String, JSONObject>()
    private val samples = HashMap<String, JSONObject>()
    private var error = ""
    private var warning = ""
    private var reading = false
    private var at = 0L
    private var entry = ""

    private var opened = ""
    private var path = ""
    private var parents = ArrayList<String>()
    private var entries: List<JSONObject>? = null
    private var next: Any? = null
    private var fileError = ""
    private var browsing = false
    private var ticket = 0
    private val drive: CloudDrive? get() = drives?.find { it.source == opened }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        opened = state?.getString("cloud").orEmpty()
        path = state?.getString("path").orEmpty()
        parents = state?.getStringArrayList("parents") ?: ArrayList()
        screen = ui.screen("云盘", "", onRefresh = { ConsoleHub.refresh(force = true); read(true); if (opened.isNotEmpty()) browse(refresh = true) }, onBack = { goBack() })
        screen.title.apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.MIDDLE }
        entryBox = ui.column()
        listBox = ui.column()
        factBox = ui.column()
        fileBox = ui.column()
        listOf(entryBox, listBox, factBox, fileBox).forEach { screen.body.addView(it) }
        AndroidNavigation.setDetailContent(this, screen.root)
        draw()
    }

    override fun onSaveInstanceState(state: Bundle) {
        state.putString("cloud", opened)
        state.putString("path", path)
        state.putStringArrayList("parents", parents)
        super.onSaveInstanceState(state)
    }

    override fun consoleChanged() {
        if (!::fileBox.isInitialized) return
        val now = ConsoleHub.entry?.key.orEmpty()
        if (now != entry) {
            // Another computer sees other drives, or the same ones under other names.
            if (entry.isNotEmpty()) close()
            entry = now
            sources = null
            drives = null
            reports.clear()
            samples.clear()
            error = ""
            at = 0
        }
        if (visible && ConsoleHub.ready && drives == null) read()
        draw()
    }

    override fun tick() {
        if (drives == null) return
        if (System.currentTimeMillis() - at > if (drives.orEmpty().any { it.running }) 4_000 else 15_000) read()
    }

    override fun back(): Boolean {
        if (opened.isEmpty()) return false
        if (parents.isEmpty()) close() else { path = parents.removeAt(parents.size - 1); browse() }
        draw()
        return true
    }

    private fun close() {
        ticket++
        opened = ""
        path = ""
        parents.clear()
        entries = null
        fileError = ""
    }

    /* ---- 容量和流量 ---- */

    private fun read(refresh: Boolean = false) {
        if (reading || !ConsoleHub.ready) return
        reading = true
        val asked = entry
        call("storage.source.list", jsonOf("refresh" to refresh)) { reply ->
            reading = false
            at = System.currentTimeMillis()
            if (asked != entry) { read(); return@call }
            error = if (reply.ok) "" else reply.message
            if (reply.ok) {
                warning = reply.result.text("warning")
                sources = reply.result.rows("sources").filter { it.text("kind") == "remote" }
                build()
                for (owner in drives.orEmpty().filter { !it.stale }.mapNotNull { it.device }.distinctBy { it.id }) report(owner, refresh)
                if (opened.isNotEmpty() && entries == null && !browsing && fileError.isEmpty()) browse()
            }
            draw()
        }
    }

    private fun build() {
        val local = ConsoleHub.devices.find { it.local }
        drives = sources?.map { row ->
            val name = row.text("remote_name").ifEmpty { row.text("id").removePrefix("remote/") }
            val owner = row.text("owner_device").ifEmpty { local?.id.orEmpty() }
            CloudDrive(row, reports[owner].rows("remotes").find { it.text("name") == name }, local)
        }
    }

    private fun report(owner: ConsoleDevice, refresh: Boolean) {
        val asked = entry
        call("storage.cloud.summary", owner.args()) { reply ->
            if (asked != entry) return@call
            if (reply.ok) {
                reports[owner.id] = reply.result
                build()
                val capacities = reply.result.child("capacities")
                val own = drives.orEmpty().filter { it.device?.id == owner.id && !it.stale }
                for (one in own) capacities.optJSONObject(one.title)?.let { samples[one.source] = it }
                measure(own.filter { refresh || (samples[it.source]?.optLong("ttl_ms") ?: 0) <= 0 }.map { it.source }, refresh)
            }
            draw()
        }
    }

    /** One provider at a time. A slow one does not hold up the numbers that are already known. */
    private fun measure(names: List<String>, refresh: Boolean) {
        val one = drives?.find { it.source == names.firstOrNull() } ?: return
        val asked = entry
        call("storage.cloud.capacity", one.args("refresh" to refresh)) { reply ->
            if (asked != entry) return@call
            // A failure is shown for a while before it is tried again.
            val value = if (reply.ok) reply.result else (samples[one.source]?.child("value") ?: JSONObject()).put("warning", reply.message).put("stale", true)
            samples[one.source] = jsonOf("value" to value, "ttl_ms" to 60_000)
            draw()
            measure(names.drop(1), refresh)
        }
    }

    private fun spaceLine(drive: CloudDrive): String {
        val value = samples[drive.source]?.child("value") ?: return if (drive.stale) "设备离线" else "正在读取容量…"
        val seen = consoleWhen((value.optDouble("sampled_at", 0.0) * 1000).toLong(), System.currentTimeMillis())
        return drive.space(value) + if (value.optBoolean("stale") && seen.isNotEmpty()) "。$seen" else ""
    }

    private fun draw() {
        val drive = drive
        drawEntry(entryBox)
        screen.title.text = drive?.let { if (path.isEmpty()) it.title else folderName(path) } ?: "云盘"
        screen.subtitle?.text = when {
            drive != null -> listOf(drive.title.takeIf { path.isNotEmpty() }, drive.owner).filterNotNull().filter { it.isNotEmpty() }.joinToString(" · ")
            else -> "容量、限额和文件"
        }
        drawList()
        drawFacts(drive)
        drawFiles(drive)
    }

    private fun drawList() {
        val rows = drives
        listBox.redraw(listOf(opened, ConsoleHub.ready, error, warning, rows?.map { listOf(it.source, spaceLine(it), it.near, it.stale, it.device) })) {
            if (opened.isNotEmpty() && (drive != null || rows == null)) return@redraw
            if (error.isNotEmpty() && ConsoleHub.ready) addView(ui.note((if (rows == null) "没有读到云盘。" else "没有读到最新内容，下面是上次的结果。") + error, "warning"), fill(ui.dp(12)))
            if (warning.isNotEmpty()) addView(ui.note(warning, "warning"), fill(ui.dp(12)))
            when {
                rows == null -> if (error.isEmpty() && ConsoleHub.ready) addView(ui.note("正在读取…"), fill(ui.dp(12)))
                rows.isEmpty() -> addView(ui.note("还没有云盘。在一台电脑上用 Rclone 登录网盘后，会显示在这里。"), fill(ui.dp(12)))
                else -> addView(ui.card(4).apply {
                    rows.forEachIndexed { index, item ->
                        if (index > 0) addView(ui.divider())
                        val line = ui.actionRow(item.title, spaceLine(item), "cloud", if (item.stale) "离线" else null) { open(item) }
                        val labels = line.title.parent as LinearLayout
                        item.device?.let { labels.addView(ui.deviceTag(it), wrap(top = ui.dp(6))) }
                            ?: item.owner.takeIf { it.isNotEmpty() }?.let { labels.addView(ui.note(it), fill(ui.dp(6))) }
                        if (item.near) labels.addView(ui.badge("流量快到限额", "warning"), wrap(top = ui.dp(6)))
                        addView(line.view)
                    }
                }, fill(ui.dp(12)))
            }
        }
    }

    private fun open(item: CloudDrive) {
        close()
        opened = item.source
        screen.scroll.scrollTo(0, 0)
        browse()
        draw()
    }

    private fun drawFacts(drive: CloudDrive?) {
        factBox.redraw(if (drive == null || path.isNotEmpty()) "" else listOf(drive.source, spaceLine(drive), samples[drive.source]?.toString(), drive.usage.toString(), drive.policy.toString(), drive.stale, drive.known)) {
            if (drive == null || path.isNotEmpty()) return@redraw
            val value = samples[drive.source].child("value")
            val quota = value.child("quota")
            addView(ui.card(4).apply {
                addView(ui.column().apply {
                    setPadding(ui.dp(12), ui.dp(12), ui.dp(12), ui.dp(8))
                    addView(ui.text(spaceLine(drive), 14f))
                    val total = quota.number("total") ?: 0
                    val used = quota.number("used") ?: quota.number("free")?.let { (total - it).coerceAtLeast(0) }
                    if (total > 0 && used != null) addView(ui.meter(percent(used, total), "已用容量"))
                    value.text("warning").takeIf { it.isNotEmpty() }?.let { addView(ui.note(it, "warning"), fill(ui.dp(8))) }
                    if (drive.stale) addView(ui.note("这个云盘所在的设备现在连不上，下面是上次的结果。", "warning"), fill(ui.dp(8)))
                })
                addView(ui.divider())
                addView(ui.actionRow("流量和限额", if (drive.known) trafficLine(drive) else "正在读取…", "activity", null,
                    if (drive.known) ({ TrafficSheet(drive).open() }) else null).view)
            }, fill(ui.dp(12)))
        }
    }

    private fun trafficLine(drive: CloudDrive): String = if (drive.near) "今天或本月的流量快到限额" else
        "今天上传 ${byteSize(drive.used("upload", true))}，下载 ${byteSize(drive.used("download", true))}"

    /* ---- 文件 ---- */

    private fun browse(more: Boolean = false, refresh: Boolean = false) {
        val drive = drive ?: return
        val mine = ++ticket
        val where = path
        browsing = true
        fileError = ""
        if (!more && !refresh) entries = null
        call("storage.directory.browse", jsonOf("location" to drive.location(where), "after" to next.takeIf { more }, "refresh" to refresh)) { reply ->
            if (mine != ticket) return@call
            browsing = false
            if (reply.ok) {
                entries = (if (more) entries.orEmpty() else emptyList()) + reply.result.rows("entries")
                next = reply.result.opt("next").takeUnless { it == JSONObject.NULL }
            } else fileError = reply.message
            draw()
        }
        draw()
    }

    private fun enter(row: JSONObject) {
        parents.add(path)
        path = row.text("path")
        screen.scroll.scrollTo(0, 0)
        browse()
    }

    private fun drawFiles(drive: CloudDrive?) {
        val rows = entries
        fileBox.redraw(if (drive == null) "" else listOf(drive.source, path, rows?.map { it.toString() }, next?.toString(), fileError, browsing, drive.stale)) {
            if (drive == null) return@redraw
            addView(ui.sectionTitle(if (path.isEmpty()) "文件" else "内容"))
            addView(ui.button("复制文件到这里") { copyIn(drive) }.apply { isEnabled = !drive.stale })
            if (fileError.isNotEmpty()) {
                addView(ui.note("没有读到这个文件夹。$fileError", "warning"), fill(ui.dp(12)))
                addView(ui.button("重试") { browse() }, fill(ui.dp(10)))
            }
            if (rows == null) { if (fileError.isEmpty()) addView(ui.note("正在读取…"), fill(ui.dp(12))); return@redraw }
            if (rows.isEmpty() && next == null && fileError.isEmpty()) addView(ui.note("这个文件夹是空的。"), fill(ui.dp(12)))
            if (rows.isNotEmpty()) addView(ui.card(4).apply {
                rows.forEachIndexed { index, row -> if (index > 0) addView(ui.divider()); addView(fileLine(drive, row)) }
            }, fill(ui.dp(12)))
            if (next != null) addView(ui.button(if (browsing) "正在读取…" else "继续加载") { browse(more = true) }.apply { isEnabled = !browsing }, fill(ui.dp(12)))
        }
    }

    private fun fileLine(drive: CloudDrive, row: JSONObject): View {
        val folder = row.optBoolean("directory")
        val broken = row.text("path_error")
        val changed = consoleWhen(isoMillis(row.text("modified")), System.currentTimeMillis())
        val detail = broken.ifEmpty { listOf(if (folder) "" else byteSize(row.number("size") ?: -1), changed).filter { it.isNotEmpty() }.joinToString(" · ") }
        val line = ui.actionRow(row.text("name"), detail.ifEmpty { null }, if (folder) "folder" else "file", null, when {
            broken.isNotEmpty() -> null
            folder -> ({ enter(row) })
            else -> ({ fileMenu(drive, row) })
        })
        line.title.apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.MIDDLE }
        if (folder && broken.isEmpty()) (line.view as LinearLayout).addView(ui.iconButton("more", "${row.text("name")} 的操作") { fileMenu(drive, row) })
        return line.view
    }

    private fun fileMenu(drive: CloudDrive, row: JSONObject) {
        val name = row.text("name")
        val folder = row.optBoolean("directory")
        ui.choose(name, listOfNotNull(
            UiChoice("复制到一台设备", if (folder) "复制整个文件夹" else "", "download") { copyOut(drive, row) },
            UiChoice("查看文字内容", "最大 1 MB 的文本文件", "text") { FileSheet(drive, row).open() }.takeIf { !folder },
            UiChoice("复制名称", icon = "copy") { ui.copy("名称", name) },
        ))
    }

    /* ---- 复制 ---- */

    private fun chooseDevice(title: String, done: (ConsoleDevice) -> Unit) = ui.choose(title,
        ConsoleHub.devices.filter { it.online && !it.phone }.map { device -> UiChoice(device.name, systemName(device.platform), "computer") { done(device) } },
        "现在没有在线的电脑。")

    private fun copyOut(drive: CloudDrive, row: JSONObject) {
        chooseDevice("复制到哪台设备") { device ->
            FolderPicker(this, device) { target ->
                start(row.text("name"), row.optBoolean("directory"), "到 ${device.name} 的 $target",
                    drive.location(row.text("path"), row), device.location(target).put("native_path", true))
            }.open()
        }
    }

    private fun copyIn(drive: CloudDrive) {
        val here = path
        chooseDevice("从哪台设备复制") { device ->
            FolderPicker(this, device, entry = { picked ->
                start(picked.name, picked.directory, "到云盘 ${drive.title}" + if (here.isEmpty()) "" else " 的「$here」", picked.location, drive.location(here))
            }).open()
        }
    }

    private fun start(name: String, directory: Boolean, place: String, source: JSONObject, destination: JSONObject) =
        ui.confirm("复制「$name」？", "复制$place。" + (if (directory) "会复制整个文件夹。" else "") + "已有的文件受到保护，不会被覆盖。", "开始复制") {
            ui.toast("正在提交…")
            call("storage.transfer.start", jsonOf("source" to source, "destination" to destination, "directory" to directory), 28_000) { reply ->
                val phase = reply.result.text("dispatch_phase")
                when {
                    reply.ok && phase == "rejected" -> ui.tell("没有开始复制", reply.result.text("dispatch_error").ifEmpty { "执行设备没有接收这次复制。" })
                    // Never submitted again: the first request may already be running.
                    reply.unknown || phase == "unknown" || phase == "pending" -> ui.confirm("还不确定有没有开始", "请在后台活动里查看，确认没有这一项再重新复制。", "查看后台活动") { openPage(ActivitiesActivity::class.java) }
                    reply.ok -> ui.confirm("已开始复制", "进度在后台活动里。", "查看进度") { openPage(ActivitiesActivity::class.java) }
                    else -> ui.tell("没有开始复制", reply.message)
                }
            }
        }

    /** A bounded text snapshot, continued on the same revision so pages always belong together. */
    private inner class FileSheet(private val drive: CloudDrive, private val row: JSONObject) {
        private val body = ui.column()
        private lateinit var dialog: Dialog
        private val content = StringBuilder()
        private var revision = ""

        fun open() {
            dialog = ui.sheet(row.text("name"), body)
            load(0)
        }

        private fun load(offset: Int) {
            if (offset == 0) { body.removeAllViews(); body.addView(ui.note("正在读取…")) }
            call("storage.file.read", jsonOf("location" to drive.location(row.text("path"), row), "offset" to offset, "limit" to 12_000,
                "revision" to revision.ifEmpty { null }), 28_000) { reply ->
                if (!dialog.isShowing) return@call
                if (reply.ok) { revision = reply.result.text("revision"); content.append(reply.result.text("text")) }
                val more = if (reply.ok) reply.result.number("next_offset")?.toInt() else null
                body.removeAllViews()
                if (content.isNotEmpty()) body.addView(ui.code(content.toString()))
                else if (reply.ok) body.addView(ui.note("这个文件是空的。"))
                if (!reply.ok) {
                    body.addView(ui.note((if (content.isEmpty()) "没有读到内容。" else "没有读到后面的内容。") + reply.message, "warning"), fill(ui.dp(10)))
                    body.addView(ui.button("从头读取") { content.clear(); revision = ""; load(0) }, fill(ui.dp(10)))
                }
                if (more != null) body.addView(ui.button("继续加载") { load(more) }, fill(ui.dp(10)))
            }
        }
    }

    /* ---- 限额 ---- */

    private inner class TrafficSheet(private val drive: CloudDrive) {
        private val fields = LinkedHashMap<String, EditText>()
        private lateinit var dialog: Dialog

        fun open() {
            val body = ui.column()
            dialog = ui.sheet("${drive.title} 的流量和限额", body)
            for ((direction, label) in listOf("upload" to "上传", "download" to "下载")) {
                val now = drive.usage.child(direction)
                body.addView(ui.sectionTitle(label))
                for ((day, title) in listOf(true to "今天", false to "本月")) {
                    val limit = drive.limit(direction + if (day) "_day_limit" else "_limit")
                    val used = drive.used(direction, day)
                    body.addView(ui.row().apply {
                        addView(ui.text(title, 14f), grow())
                        addView(ui.text(quotaText(used, limit, drive.remaining(direction, day)), 14f,
                            if (quotaNear(used, limit)) ui.colors.warning else ui.colors.secondary), wrap(ui.dp(8)))
                    }, fill(ui.dp(6)))
                }
                if (now.optBoolean("running")) body.addView(ui.note("正在传输" + (now.number("speed")?.takeIf { it > 0 }?.let { "，${byteSize(it)}/s" } ?: "")), fill(ui.dp(6)))
            }
            if (listOf("upload", "download").any { drive.usage.child(it).optLong("uncertain") > 0 }) body.addView(ui.note("有传输没有完整记录，用量是估计值。"), fill(ui.dp(10)))
            if (drive.legacy) body.addView(ui.note("旧记录缺少日期，没有计入今天的用量。"), fill(ui.dp(10)))
            history(body)
            edit(body)
        }

        private fun history(body: LinearLayout) {
            val days = drive.history.takeLast(7).reversed()
            if (days.none { it.optLong("upload") > 0 || it.optLong("download") > 0 }) return
            body.addView(ui.sectionTitle("近 7 天"))
            for (day in days) body.addView(ui.row().apply {
                addView(ui.note(day.text("date")), grow())
                addView(ui.note("上传 ${byteSize(day.optLong("upload"))}，下载 ${byteSize(day.optLong("download"))}"), wrap(ui.dp(8)))
            }, fill(ui.dp(4)))
        }

        private fun edit(body: LinearLayout) {
            body.addView(ui.sectionTitle("限额"))
            if (drive.stale) { body.addView(ui.note("这个云盘所在的设备恢复连接后才能修改。")); return }
            body.addView(ui.note("留空表示不限。填 0 会禁止这个方向的新复制。"))
            for ((suffix, label, unit) in limits) body.addView(ui.row().apply {
                for ((index, direction) in listOf("upload" to "上传", "download" to "下载").withIndex()) addView(ui.column().apply {
                    val key = direction.first + suffix
                    addView(ui.note(direction.second + label))
                    addView(ui.field("不限", limitField(drive.limit(key), unit)).apply {
                        inputType = InputType.TYPE_CLASS_NUMBER or InputType.TYPE_NUMBER_FLAG_DECIMAL
                        contentDescription = direction.second + label
                        fields[key] = this
                    }, fill(ui.dp(4)))
                }, grow(if (index == 0) 0 else ui.dp(10)))
            }, fill(ui.dp(12)))
            body.addView(ui.row().apply {
                for ((index, item) in listOf(Triple("zone", "统计时区", "UTC+08:00"), Triple("reset", "每天重置时刻", "00:00")).withIndex()) addView(ui.column().apply {
                    addView(ui.note(item.second))
                    addView(ui.field(item.third, drive.policy.text(item.first)).apply { contentDescription = item.second; fields[item.first] = this }, fill(ui.dp(4)))
                }, grow(if (index == 0) 0 else ui.dp(10)))
            }, fill(ui.dp(12)))
            body.addView(ui.note("每月限额在 1 日同一时刻重置。保存后，新开始的复制按它执行。"), fill(ui.dp(10)))
            lateinit var button: View
            button = ui.button("保存限额", primary = true) { save(button) }
            body.addView(button, fill(ui.dp(14)))
        }

        private fun save(button: View) {
            val policy = JSONObject()
            for ((suffix, _, unit) in limits) for (direction in listOf("upload", "download")) {
                val field = fields.getValue(direction + suffix)
                val rate = suffix == "_rate"
                val value = limitInput(field.text.toString(), unit, if (rate) 1 else 0)
                if (!value.usable) return refuse(field, if (rate) "填大于 0 的数，或留空" else "填 0 或更大的数，或留空")
                policy.put(direction + suffix, value.bytes ?: JSONObject.NULL)
            }
            val zone = fields.getValue("zone")
            val reset = fields.getValue("reset")
            if (!cloudZoneUsable(zone.text.toString().trim())) return refuse(zone, "例如 UTC+08:00")
            if (!cloudTimeUsable(reset.text.toString().trim())) return refuse(reset, "例如 08:30")
            policy.put("zone", zone.text.toString().trim()).put("reset", reset.text.toString().trim())
            button.isEnabled = false
            call("storage.cloud.set_policy", drive.args("policy" to policy)) { reply ->
                button.isEnabled = true
                read()
                when {
                    reply.ok -> { if (dialog.isShowing) dialog.dismiss(); ui.toast("已保存限额") }
                    reply.unknown -> ui.tell("没有收到结果", "限额可能已经保存。请重新打开核对。")
                    else -> ui.tell("没有保存限额", reply.message)
                }
            }
        }

        private fun refuse(field: EditText, message: String) { field.error = message; field.requestFocus() }
    }

    internal companion object {
        private val limits = listOf(Triple("_day_limit", "每天最多 (GB)", GIB), Triple("_limit", "每月最多 (GB)", GIB), Triple("_rate", "最快速度 (MB/s)", MIB))
        fun intent(activity: Activity) = Intent(activity, CloudActivity::class.java)
    }
}
