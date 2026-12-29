package org.weviar.android

import android.os.Bundle
import android.text.TextUtils
import android.view.View
import android.widget.LinearLayout
import org.json.JSONObject

/** Copies, installs and background commands in one place, wherever they run. */
class ActivitiesActivity : ConsoleActivity() {
    private lateinit var entryBox: LinearLayout
    private lateinit var filters: LinearLayout
    private lateinit var phone: LinearLayout
    private lateinit var list: LinearLayout
    private lateinit var screen: UiScreen
    private var filter = ""
    private var shown = LIMIT
    private var own: List<JSONObject> = emptyList()
    private val feed: () -> Unit = { if (!isDestroyed) draw() }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        TaskFeed.open(store)
        filter = state?.getString("filter").orEmpty()
        screen = ui.screen("后台活动", "复制、更新和后台命令", onRefresh = { ConsoleHub.refresh(force = true); TaskFeed.refresh(force = true) }, onBack = { goBack() })
        entryBox = ui.column()
        filters = ui.column()
        phone = ui.column()
        list = ui.column()
        listOf(filters, phone, entryBox, list).forEach { screen.body.addView(it) }
        AndroidNavigation.setDetailContent(this, screen.root)
        draw()
    }

    override fun onSaveInstanceState(state: Bundle) { state.putString("filter", filter); super.onSaveInstanceState(state) }
    override fun onStart() { super.onStart(); TaskFeed.observe(feed) }
    override fun onStop() { TaskFeed.removeObserver(feed); super.onStop() }
    override fun tick() = TaskFeed.refresh()
    override fun consoleChanged() {
        if (!::list.isInitialized) return
        if (visible) TaskFeed.refresh()
        draw()
    }

    override fun phoneChanged(snapshot: JSONObject) {
        own = snapshot.child("storage").rows("tasks")
        if (::list.isInitialized) draw()
    }

    private fun draw() {
        val now = System.currentTimeMillis()
        val busyOnly = filter == "busy"
        val rows = TaskFeed.rows().filter { !busyOnly || it.busy || it.phase == "unknown" }
        val moving = own.count { transferPhase(it) in setOf("running", "accepted", "cancelling") }
        val busy = TaskFeed.rows().count { it.busy } + TaskFeed.updates.size + moving
        filters.redraw(listOf(filter, busy)) {
            addView(ui.chips(ui.chip("全部", filter.isEmpty()) { filter = ""; shown = LIMIT; draw() },
                ui.chip("进行中" + if (busy > 0) " $busy" else "", busyOnly) { filter = "busy"; shown = LIMIT; draw() }), fill(ui.dp(4)))
        }
        phone.redraw(listOf(own.size, moving, busyOnly)) {
            if (own.isEmpty() || (busyOnly && moving == 0)) return@redraw
            addView(ui.card(4).apply {
                addView(ui.actionRow("手机发起的复制", if (moving > 0) "$moving 项正在进行" else "${own.size} 条记录", "phone") {
                    openPage(TransfersActivity::class.java)
                }.view)
            }, fill(ui.dp(12)))
        }
        drawEntry(entryBox)
        val updates = TaskFeed.updates
        val visibleRows = rows.take(shown)
        list.redraw(listOf(visibleRows.map { listOf(it.key, it.phase, it.title, it.message, it.record.optLong("bytes"), consoleWhen(it.time, now), it.device.online) },
            rows.size, updates, TaskFeed.failed, TaskFeed.loading && rows.isEmpty(), TaskFeed.hasMore, ConsoleHub.ready)) {
            for ((id, state) in updates) {
                val device = ConsoleHub.device(id) ?: continue
                addView(ui.card(4).apply {
                    val row = ui.actionRow("更新织域", listOf(jobName(state.first), state.second).filter { it.isNotEmpty() }.joinToString("。"), "download") {
                        startActivity(DeviceActivity.intent(this@ActivitiesActivity, device.id, device.name, DeviceTab.Care))
                    }
                    (row.title.parent as LinearLayout).addView(ui.deviceTag(device), wrap(top = ui.dp(6)))
                    addView(row.view)
                }, fill(ui.dp(12)))
            }
            if (TaskFeed.failed.isNotEmpty()) addView(ui.note("没有读到 ${TaskFeed.failed.joinToString("、") { it.first }}" +
                if (rows.isEmpty()) "。" else "，下面是上次的结果。", "warning").apply {
                setOnClickListener { ui.choose("读取失败", TaskFeed.failed.map { (name, error) -> UiChoice(name, error) {} }) }
            }, fill(ui.dp(12)))
            if (visibleRows.isNotEmpty()) addView(ui.card(4).apply {
                visibleRows.forEachIndexed { index, item -> if (index > 0) addView(ui.divider()); addView(taskLine(item, now, true)) }
            }, fill(ui.dp(12)))
            else if (ConsoleHub.ready && updates.isEmpty()) addView(ui.note(when {
                TaskFeed.loading -> "正在读取…"
                busyOnly -> "现在没有正在进行的后台任务。"
                else -> "还没有后台任务。Codex 和 Claude Code 的任务在「会话」里。"
            }), fill(ui.dp(14)))
            if (rows.size > shown) addView(ui.button("显示更多") { shown += LIMIT; draw() }, fill(ui.dp(12)))
            else if (TaskFeed.hasMore && !busyOnly) addView(ui.button("加载更早的记录") { shown += LIMIT; TaskFeed.more() }, fill(ui.dp(12)))
        }
    }

    private companion object { const val LIMIT = 40 }
}

/** One background task. Copies show how far they are. */
internal fun ConsoleActivity.taskLine(item: TaskItem, now: Long, tagged: Boolean): View {
    val record = item.record
    val total = record.optLong("total")
    val bytes = record.optLong("bytes")
    val detail = when {
        item.kind == "transfer" && item.phase == "running" && total > 0 -> "${byteSize(bytes)}，共 ${byteSize(total)}" +
            (record.optDouble("speed", 0.0).takeIf { it.isFinite() && it > 0 }?.let { " · ${byteSize(it.toLong())}/s" } ?: "")
        item.message.isNotEmpty() -> item.message
        item.kind == "transfer" -> listOf(record.child("source").text("name"), record.child("destination").text("name")).filter { it.isNotEmpty() }.joinToString(" → ")
        else -> taskKind(item.kind)
    }
    val row = ui.actionRow(item.title, null, when (item.kind) { "transfer" -> "exchange"; "management" -> "download"; else -> "terminal" }) {
        TaskSheet(this, ConsoleHub.device(item.device.id) ?: item.device, item.reference, item.title).open()
    }
    row.title.apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.MIDDLE }
    (row.title.parent as LinearLayout).apply {
        if (tagged) addView(ui.deviceTag(item.device), wrap(top = ui.dp(6)))
        addView(ui.note(detail).apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.END }, fill(ui.dp(5)))
        if (item.kind == "transfer" && item.phase == "running" && total > 0) addView(ui.meter(percent(bytes, total), item.title))
    }
    val badge = if (item.phase == "complete" || item.phase == "cancelled") ui.note(consoleWhen(item.time, now)) else ui.badge(jobName(item.phase), jobTone(item.phase))
    row.view.addView(badge, row.view.childCount - 1, wrap(ui.dp(8)))
    return row.view
}
