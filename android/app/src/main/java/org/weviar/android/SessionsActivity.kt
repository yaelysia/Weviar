package org.weviar.android

import android.os.Bundle
import android.widget.LinearLayout
import java.util.Calendar

/** Every Codex and Claude Code session the chosen computer can reach, whichever device it runs on. */
class SessionsActivity : ConsoleActivity() {
    private lateinit var entryBox: LinearLayout
    private lateinit var filters: LinearLayout
    private lateinit var notice: LinearLayout
    private lateinit var list: LinearLayout
    private lateinit var screen: UiScreen
    private var state = ""
    private var by = "time"
    private var devices = emptySet<String>()
    private var agents = emptySet<String>()
    private var shown = LIMIT
    private val feed: () -> Unit = { if (!isDestroyed) draw() }
    private val search = Runnable { SessionFeed.search(searchText) }
    private var searchText = ""

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        screen = ui.screen("会话", "Codex 和 Claude Code", onRefresh = {
            ConsoleHub.refresh(force = true)
            SessionFeed.refresh(force = true, priority = devices)
        })
        by = store.json("sessions").text("by").ifEmpty { "time" }
        this.state = state?.getString("state").orEmpty()
        devices = (state?.getStringArray("devices")?.toSet() ?: setOfNotNull(intent.getStringExtra(DEVICE)))
        agents = state?.getStringArray("agents")?.toSet().orEmpty()
        entryBox = ui.column()
        filters = ui.column()
        notice = ui.column()
        list = ui.column()
        screen.body.addView(entryBox)
        val head = ui.row()
        searchText = SessionFeed.query
        head.addView(ui.field("搜索标题、目录或设备", searchText) { text ->
            searchText = text
            main.removeCallbacks(search)
            main.postDelayed(search, 350)
        }, grow())
        head.addView(ui.button("新建", primary = true) {
            // Looking at one device's sessions also says where the next one belongs.
            openPage(SessionActivity::class.java, *listOfNotNull(devices.singleOrNull()?.let { "device" to it }).toTypedArray())
        }, wrap(ui.dp(8)))
        screen.body.addView(head, fill(ui.dp(4)))
        screen.body.addView(filters, fill(ui.dp(10)))
        screen.body.addView(notice)
        screen.body.addView(list)
        AndroidNavigation.setContent(this, "sessions", screen.root)
        draw()
    }

    override fun onSaveInstanceState(state: Bundle) {
        state.putString("state", this.state)
        state.putStringArray("devices", devices.toTypedArray())
        state.putStringArray("agents", agents.toTypedArray())
        super.onSaveInstanceState(state)
    }

    override fun onStart() { super.onStart(); SessionFeed.observe(feed); SessionFeed.search(searchText) }
    override fun onStop() { main.removeCallbacks(search); SessionFeed.removeObserver(feed); super.onStop() }

    private var active = 0
    override fun tick() {
        SessionFeed.refresh(priority = devices)
        if (++active % 4 == 0) SessionFeed.refreshActive()
    }

    override fun consoleChanged() {
        if (!::list.isInitialized) return
        if (visible) SessionFeed.refresh(priority = devices)
        draw()
    }

    private fun draw() {
        val now = System.currentTimeMillis()
        screen.subtitle?.text = entryLine()
        drawEntry(entryBox)
        val names = ConsoleHub.devices.associateBy { it.id }
        val pool = SessionFeed.rows().filter {
            (devices.isEmpty() || it.device in devices) && (agents.isEmpty() || it.provider in agents)
        }
        val states = pool.associate { it.key to sessionState(it) }
        val waiting = states.values.count { it?.waiting == true }
        val busy = states.values.count { it?.busy == true }
        drawFilters(waiting, busy)
        val rows = pool.filter { row ->
            when (state) { "wait" -> states[row.key]?.waiting == true; "busy" -> states[row.key]?.busy == true; else -> true }
        }
        drawNotice(rows.isEmpty())
        val start = Calendar.getInstance().apply {
            set(Calendar.HOUR_OF_DAY, 0); set(Calendar.MINUTE, 0); set(Calendar.SECOND, 0); set(Calendar.MILLISECOND, 0)
        }.timeInMillis
        val visibleRows = rows.take(shown)
        val stamp = listOf(by, names.keys, visibleRows.map { listOf(it.key, it.title, it.workspace, states[it.key],
            consoleWhen(it.time, now), it.offline) }, rows.size, SessionFeed.hasMore, SessionFeed.loading.isEmpty())
        list.redraw(stamp) {
            val groups = visibleRows.groupBy { row ->
                when (by) {
                    "device" -> names[row.device]?.name ?: "其他设备"
                    "folder" -> folderName(row.workspace).ifEmpty { "没有目录" }
                    else -> dayGroup(row.time, start)
                }
            }
            for ((name, items) in groups) {
                addView(ui.sectionTitle(name))
                addView(ui.card(4).apply {
                    items.forEachIndexed { index, row ->
                        if (index > 0) addView(ui.divider())
                        addView(sessionLine(row, states[row.key], now))
                    }
                })
            }
            if (rows.size > shown) addView(ui.button("显示更多") { shown += LIMIT; draw() }, fill(ui.dp(12)))
            else if (SessionFeed.hasMore && state.isEmpty()) addView(ui.button("加载更早的会话") {
                shown += LIMIT
                SessionFeed.more()
            }.apply { isEnabled = SessionFeed.loading.isEmpty() }, fill(ui.dp(12)))
        }
    }

    private fun drawFilters(waiting: Int, busy: Int) {
        val picked = devices.size + agents.size + (if (SessionFeed.archived) 1 else 0)
        filters.redraw(listOf(state, waiting, busy, by, picked, SessionFeed.archived)) {
            fun tab(id: String, label: String, count: Int) = ui.chip(label + if (count > 0) " $count" else "", state == id) {
                state = id; shown = LIMIT; draw()
            }
            addView(ui.chips(tab("", "全部", 0), tab("wait", "等你确认", waiting), tab("busy", "处理中", busy),
                ui.chip(if (picked > 0) "筛选 $picked" else "筛选", picked > 0, "filter") { openFilters() }))
        }
    }

    private fun drawNotice(empty: Boolean) {
        val loading = SessionFeed.loading
        val failed = SessionFeed.failed
        val stamp = listOf(empty, loading, failed, SessionFeed.previewAt, ConsoleHub.ready, SessionFeed.query, state, devices, agents, SessionFeed.any)
        notice.redraw(stamp) {
            if (SessionFeed.previewAt > 0) addView(ui.note("已显示上次记录（" +
                consoleWhen(SessionFeed.previewAt, System.currentTimeMillis()) + "）。"), fill(ui.dp(10)))
            if (loading.isNotEmpty()) addView(ui.note("正在读取 ${loading.joinToString("、")}…"), fill(ui.dp(14)))
            if (failed.isNotEmpty()) {
                for ((name, reason) in failed) addView(ui.note("$name 同步失败。$reason", "warning"), fill(ui.dp(10)))
                addView(ui.button("重试失败的设备") { SessionFeed.retry() }, fill(ui.dp(6)))
            }
            if (empty && loading.isEmpty() && failed.isEmpty() && ConsoleHub.ready) addView(ui.note(when {
                SessionFeed.query.isNotEmpty() || state.isNotEmpty() || devices.isNotEmpty() || agents.isNotEmpty() -> "没有符合条件的会话。"
                !SessionFeed.any -> "还没有可用的 Codex 或 Claude Code。先在电脑上安装，再回来查看。"
                else -> "还没有会话。点「新建」开始一个。"
            }), fill(ui.dp(14)))
        }
    }

    private fun openFilters() {
        val body = ui.column()
        ui.sheet("筛选和分组", body)
        fun build() {
            body.removeAllViews()
            fun change(action: () -> Unit) { action(); shown = LIMIT; draw(); build() }
            body.addView(ui.sectionTitle("分组方式"))
            body.addView(ui.chips(*listOf("time" to "时间", "device" to "设备", "folder" to "目录").map { (id, label) ->
                ui.chip(label, by == id) { change { by = id; store.save("sessions", jsonOf("by" to id)) } }
            }.toTypedArray()))
            val hosts = ConsoleHub.devices.filter { agentSources(it, previews = true).isNotEmpty() || it.id in devices }
            if (hosts.isNotEmpty()) body.addView(ui.sectionTitle("设备"))
            for (row in hosts.chunked(2)) body.addView(ui.chips(*row.map { device ->
                ui.chip(device.name, device.id in devices) {
                    change { devices = if (device.id in devices) devices - device.id else devices + device.id }
                }
            }.toTypedArray()), fill(ui.dp(6)))
            body.addView(ui.sectionTitle("Agent"))
            body.addView(ui.chips(*listOf("codex", "claude").map { id ->
                ui.chip(agentName(id), id in agents) { change { agents = if (id in agents) agents - id else agents + id } }
            }.toTypedArray()))
            body.addView(ui.sectionTitle("范围"))
            body.addView(ui.chips(ui.chip("在本机保存近期会话快照", SessionSnapshots.enabled) {
                change { SessionSnapshots.clear(!SessionSnapshots.enabled) }
            }), fill(ui.dp(12)))
            body.addView(ui.note("加密保存最近一天的列表和正文。关闭后清除已保存的快照。"), fill(ui.dp(6)))
            body.addView(ui.chips(ui.chip("包括 Codex 已归档的会话", SessionFeed.archived) {
                change { SessionFeed.includeArchived(!SessionFeed.archived) }
            }))
        }
        build()
    }

    companion object {
        const val DEVICE = "device"
        private const val LIMIT = 60
    }
}
