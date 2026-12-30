package org.weviar.android

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.view.View
import android.widget.LinearLayout
import org.json.JSONObject

/** Everything about one device. Each tab reads only while it is shown and keeps what it already has. */
class DeviceActivity : ConsoleActivity() {
    private lateinit var screen: UiScreen
    private lateinit var entryBox: LinearLayout
    private lateinit var tabs: LinearLayout
    private lateinit var content: LinearLayout
    private lateinit var id: String
    private var name = ""
    private var tab = DeviceTab.Overview
    private val panels = HashMap<DeviceTab, DevicePanel>()
    /** The last known entry. A dropped connection must not empty an open page. */
    internal var device: ConsoleDevice? = null
        private set
    internal val deviceId: String get() = id
    internal val deviceName: String get() = device?.name ?: name
    internal val usable: Boolean get() = ConsoleHub.ready && device?.online == true &&
        device?.sameOwner(ConsoleHub.device(id)) == true

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        id = intent.getStringExtra(ID).orEmpty()
        name = intent.getStringExtra(NAME).orEmpty().ifEmpty { "设备" }
        tab = (state?.getString("tab") ?: intent.getStringExtra(TAB))?.let { wanted -> DeviceTab.entries.find { it.id == wanted } } ?: tab
        device = ConsoleHub.device(id)
        screen = ui.screen(deviceName, " ", onRefresh = { ConsoleHub.refresh(force = true); panels[tab]?.reload() }, onBack = { goBack() })
        entryBox = ui.column()
        tabs = ui.column()
        content = ui.column()
        // The tabs stay in reach while a long page scrolls.
        screen.root.addView(tabs.apply { setPadding(ui.dp(20), 0, ui.dp(20), ui.dp(8)) }, 1)
        screen.body.addView(entryBox, fill(ui.dp(8)))
        screen.body.addView(content, fill(ui.dp(4)))
        AndroidNavigation.setDetailContent(this, screen.root)
        draw()
    }

    override fun onSaveInstanceState(state: Bundle) { state.putString("tab", tab.id); super.onSaveInstanceState(state) }

    override fun tick() { panels[tab]?.tick() }
    override fun consoleChanged() { if (::content.isInitialized) draw() }
    override fun onDestroy() { panels.values.forEach { it.close() }; super.onDestroy() }

    private fun draw() {
        val current = ConsoleHub.device(id)
        if (device != null && ConsoleHub.ready && device?.sameOwner(current) != true) {
            ui.toast("设备身份已变化，请重新打开设备")
            finish()
            return
        }
        if (device == null || device?.sameOwner(current) == true) device = current
        val known = device
        screen.title.text = deviceName
        screen.subtitle?.text = when {
            !ConsoleHub.ready -> entryLine()
            known == null -> "${ConsoleHub.entryName} 看不到这台设备"
            known.local -> listOf(systemName(known.platform), "手机通过它操作其他设备").filter { it.isNotEmpty() }.joinToString(" · ")
            else -> listOf(systemName(known.platform), deviceState(known, reachable(known.id)).label, "通过 ${ConsoleHub.entryName}")
                .filter { it.isNotEmpty() }.joinToString(" · ")
        }
        drawEntry(entryBox)
        val offered = deviceTabs(known)
        if (tab !in offered && known != null) tab = DeviceTab.Overview
        tabs.redraw(offered to tab) {
            if (offered.size > 1) addView(ui.chips(*offered.map { item -> ui.chip(item.label, item == tab) { open(item) } }.toTypedArray()))
        }
        show()
    }

    internal fun open(next: DeviceTab) {
        if (next == tab) return
        tab = next
        screen.scroll.scrollTo(0, 0)
        draw()
    }

    private fun show() {
        val panel = panels.getOrPut(tab) {
            when (tab) {
                DeviceTab.Overview -> OverviewPanel(this)
                DeviceTab.Projects -> ProjectsPanel(this)
                DeviceTab.Terminal -> TerminalPanel(this)
                DeviceTab.Care -> CarePanel(this)
                DeviceTab.Logs -> LogsPanel(this)
            }
        }
        if (panel.view.parent == null) {
            content.removeAllViews()
            content.addView(panel.view)
        }
        panel.show()
    }

    internal fun reachable(id: String): Boolean? = ConsoleHub.detail(id).let { if (it.isNull("reachable")) null else it.optBoolean("reachable") }

    companion object {
        private const val ID = "device"
        private const val NAME = "name"
        private const val TAB = "tab"
        internal fun intent(activity: Activity, id: String, name: String, tab: DeviceTab? = null): Intent =
            Intent(activity, DeviceActivity::class.java).putExtra(ID, id).putExtra(NAME, name).putExtra(TAB, tab?.id)
    }
}

/** One tab. `show` runs when it becomes visible and whenever the device list changes. */
internal abstract class DevicePanel(protected val page: DeviceActivity) {
    protected val ui = page.ui
    val view = ui.column()
    protected val device: ConsoleDevice? get() = page.device

    abstract fun show()
    open fun tick() {}
    open fun reload() {}
    open fun close() {}

    /** Read something of this device. Without a connection the old content stays on screen. */
    protected fun read(id: String, vararg arguments: Pair<String, Any?>, done: (ConsoleReply) -> Unit) {
        val target = device
        if (target == null || !page.usable) return done(ConsoleReply(JSONObject(), "connection_closed",
            if (ConsoleHub.ready) "设备现在不在线。" else "电脑连接已中断。", "not_started"))
        page.call(id, target.args(*arguments), done = done)
    }

    /** A change on this device. Without an answer the page looks at the current state instead of repeating it. */
    protected fun write(label: String, id: String, vararg arguments: Pair<String, Any?>, done: (ConsoleReply) -> Unit) {
        val target = device
        if (target == null || !page.usable) return ui.toast("设备恢复连接后再试")
        ui.toast("正在$label…")
        page.call(id, target.args(*arguments), 28_000) { reply ->
            when {
                reply.ok -> ui.toast(reply.result.text("message").ifEmpty { "已请求$label" })
                reply.unknown -> ui.tell("没有收到结果", "${label}可能已经执行。请先看现在的状态，再决定要不要重做。")
                else -> ui.tell("没有完成$label", reply.message)
            }
            done(reply)
        }
    }

    protected fun section(title: String, build: LinearLayout.() -> Unit): View = ui.column().apply {
        addView(ui.sectionTitle(title))
        addView(ui.card(4).apply(build))
    }
}

internal class OverviewPanel(page: DeviceActivity) : DevicePanel(page) {
    private val head = ui.column()
    private val links = ui.column()
    private val usage = ui.column()
    private val facts = ui.column()
    private var sample: JSONObject? = null
    private var at = 0L
    private var reading = false

    init { listOf(head, links, usage, facts).forEach { view.addView(it) } }

    override fun show() {
        val row = ConsoleHub.detail(page.deviceId)
        val next = row.optJSONObject("resources")
        if (next != null && next.optDouble("sampled_at", 0.0) >= (sample?.optDouble("sampled_at", 0.0) ?: 0.0)) sample = next
        draw(row)
        if (at == 0L) reload()
    }

    override fun tick() { if (System.currentTimeMillis() - at > 15_000) reload() }

    override fun reload() {
        val target = device ?: return
        if (reading || !page.usable || target.phone || !target.has("node.management.v1")) return
        reading = true
        read("system.resources.get") { reply ->
            reading = false
            at = System.currentTimeMillis()
            if (reply.ok) reply.result.optJSONObject("resources")?.let { sample = it }
            draw(ConsoleHub.detail(page.deviceId))
        }
    }

    private fun draw(row: JSONObject) {
        val target = device
        val native = ConsoleHub.members.find { it.endpoint == page.deviceId }?.native == true
        head.redraw(listOf(target, row.text("message"), row.text("error"), row.text("last_seen"), page.reachable(page.deviceId), ConsoleHub.ready)) {
            if (target == null) {
                if (ConsoleHub.ready) addView(ui.note("${ConsoleHub.entryName} 的设备列表里没有它，所以只能使用手机自己能做的操作。", "warning"), fill(ui.dp(8)))
                return@redraw
            }
            val state = if (ConsoleHub.ready) deviceState(target, page.reachable(target.id)) else DeviceState("未确认", "muted")
            addView(ui.card(16).apply {
                addView(ui.row().apply {
                    addView(ui.deviceTag(target, 15f), grow())
                    addView(ui.badge(state.label, state.tone))
                })
                val seen = parseTime(row.text("last_seen"))
                val lines = listOfNotNull(
                    listOf(target.account.takeIf { it.isNotEmpty() }?.let { "账户 $it" }, target.version.takeIf { it.isNotEmpty() }?.let { "织域 $it" })
                        .filterNotNull().joinToString(" · ").takeIf { it.isNotEmpty() },
                    if (target.local || state.label == "在线" || seen <= 0) null else "最后连通 ${consoleWhen(seen, System.currentTimeMillis())}",
                    row.text("error").ifEmpty { row.text("message") }.takeIf { it.isNotEmpty() && state.label != "在线" },
                    deviceLimits(target).takeIf { it.isNotEmpty() },
                )
                lines.forEach { addView(ui.note(it), fill(ui.dp(8))) }
            }, fill(ui.dp(8)))
        }
        links.redraw(listOf(target?.identity, target?.capabilities, native, page.usable)) {
            val rows = ArrayList<View>()
            if (native) rows += ui.actionRow("文件", "浏览和复制", "storage") {
                page.startActivity(Intent(page, StorageActivity::class.java).putExtra("member_endpoint", page.deviceId))
            }.view
            if (target != null && agentSources(target).isNotEmpty()) rows += ui.actionRow("会话", "这台设备上的 Codex 和 Claude Code", "sessions") {
                page.openPage(SessionsActivity::class.java, SessionsActivity.DEVICE to target.id)
            }.view
            if (native) rows += ui.actionRow("消息", "互传文字和文件", "exchange") { page.openPage(ExchangeActivity::class.java, ExchangeActivity.PEER to page.deviceId) }.view
            if (rows.isNotEmpty()) addView(ui.card(4).apply {
                rows.forEachIndexed { index, item -> if (index > 0) addView(ui.divider()); addView(item) }
            }, fill(ui.dp(12)))
            if (!native && target?.local == false && !target.phone)
                addView(ui.note("它还没有启用手机接入，手机不能直接读它的文件。在它的「设置 → 织域成员」中启用后可用。"), fill(ui.dp(10)))
        }
        drawUsage()
        facts.redraw(listOf(target, row.text("route"), row.text("checked_at"), row.optInt("elapsed_ms"))) {
            addView(ui.diagnosis(listOf("设备 ID" to page.deviceId, "成员" to target?.member.orEmpty(), "成员代次" to target?.incarnation.orEmpty(),
                "连接代次" to target?.connection.orEmpty(), "线路" to routeName(row.text("route")), "上次检查" to row.text("checked_at"),
                "检查耗时" to if (row.optInt("elapsed_ms") > 0) "${row.optInt("elapsed_ms")} ms" else "")), fill(ui.dp(12)))
        }
    }

    private fun drawUsage() {
        val data = sample
        usage.redraw(data?.toString()) {
            if (data == null) return@redraw
            addView(section("资源") {
                val time = (data.optDouble("sampled_at", 0.0) * 1000).toLong()
                val cpu = data.child("cpu")
                if (!cpu.isNull("percent")) line("CPU", "${cpu.optDouble("percent").toInt()}%", cpu.optDouble("percent").toInt(),
                    listOf(if (cpu.optInt("logical") > 0) "${cpu.optInt("logical")} 核" else "", cpu.text("model")).filter { it.isNotEmpty() }.joinToString("，"))
                val memory = data.child("memory")
                if (memory.optLong("total") > 0) space("内存", memory.optLong("available"), memory.optLong("total"), "")
                for (gpu in data.rows("gpus")) {
                    val own = gpu.child("memory")
                    space("显存", own.optLong("available"), own.optLong("total"), listOf(gpu.text("name"),
                        if (gpu.isNull("percent")) "" else "占用 ${gpu.optDouble("percent").toInt()}%").filter { it.isNotEmpty() }.joinToString("，"))
                }
                for (disk in data.rows("disks")) space(disk.text("path"), disk.optLong("available"), disk.optLong("total"), "", true)
                addView(ui.note(consoleWhen(time, System.currentTimeMillis()).ifEmpty { "时间未知" } + "采样"), fill(ui.dp(10)).apply {
                    marginStart = ui.dp(12); bottomMargin = ui.dp(10)
                })
            })
        }
    }

    private fun LinearLayout.line(title: String, value: String, used: Int, detail: String, warn: Boolean = false) {
        addView(ui.column().apply {
            setPadding(ui.dp(12), ui.dp(12), ui.dp(12), ui.dp(4))
            addView(ui.row().apply {
                addView(ui.text(title, 14f), grow())
                addView(ui.text(value, 14f, if (warn) ui.colors.warning else ui.colors.secondary), wrap(ui.dp(8)))
            })
            addView(ui.meter(used, title))
            if (detail.isNotEmpty()) addView(ui.note(detail), fill(ui.dp(6)))
        })
    }

    private fun LinearLayout.space(title: String, available: Long, total: Long, detail: String, disk: Boolean = false) = line(title,
        "剩 ${byteSize(available)}，共 ${byteSize(total)}", percent(total - available, total), detail, disk && nearlyFull(available, total))
}

internal class LogsPanel(page: DeviceActivity) : DevicePanel(page) {
    private val kinds = ui.column()
    private val body = ui.column()
    private var kind = logKinds.first().first
    private val texts = HashMap<String, Pair<String, Boolean>>()
    private var error = ""
    private var ticket = 0
    private var reading = false

    init { view.addView(kinds, fill(ui.dp(8))); view.addView(body, fill(ui.dp(12))) }

    override fun show() {
        draw()
        if (kind !in texts && !reading && error.isEmpty()) reload()
    }

    override fun reload() {
        val mine = ++ticket
        val wanted = kind
        reading = true
        error = ""
        draw()
        read("device.logs.read", "kind" to wanted) { reply ->
            if (mine != ticket) return@read
            reading = false
            error = if (reply.ok) "" else reply.message
            if (reply.ok) texts[wanted] = reply.result.text("text").trimEnd() to reply.result.optBoolean("truncated")
            draw()
        }
    }

    private fun draw() {
        kinds.redraw(kind) {
            addView(ui.chips(*logKinds.map { (id, label) ->
                ui.chip(label, id == kind) { if (id != kind) { kind = id; error = ""; if (id in texts) { ticket++; reading = false; draw() } else reload() } }
            }.toTypedArray()))
        }
        val shown = texts[kind]
        body.redraw(listOf(kind, shown, error, reading)) {
            if (reading) addView(ui.note("正在读取…"))
            if (error.isNotEmpty()) addView(ui.note("没有读到日志，${if (shown == null) "可以点右上角重试" else "下面是上次的内容"}。$error", "warning"))
            if (shown == null) return@redraw
            if (shown.first.isEmpty()) { if (!reading) addView(ui.note("还没有日志。")); return@redraw }
            if (shown.second) addView(ui.note("只显示最近的内容，最新的在最下面。"))
            addView(ui.code(shown.first), fill(ui.dp(8)))
            addView(ui.button("复制日志") { ui.copy("日志", shown.first) }, fill(ui.dp(10)))
        }
    }
}
