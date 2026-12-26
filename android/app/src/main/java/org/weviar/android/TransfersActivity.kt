package org.weviar.android

import android.animation.ValueAnimator
import android.app.Activity
import android.app.Dialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.res.ColorStateList
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.text.format.Formatter
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

/** Storage's transfer history. Queries, cancellation and resume keep the original request owner. */
class TransfersActivity : Activity() {
    private data class TaskViews(
        val view: LinearLayout, val name: TextView, val route: TextView, val state: TextView,
        val progress: ProgressBar, val statistics: TextView, val note: TextView,
        val query: Button, val cancel: Button, val resume: Button,
    )
    private lateinit var ui: UiKit
    private lateinit var status: TextView
    private lateinit var summary: TextView
    private lateinit var count: TextView
    private lateinit var listing: LinearLayout
    private lateinit var loadEarlier: Button
    private lateinit var returnLatest: Button
    private val filterButtons = mutableMapOf<String, Button>()
    private val rows = linkedMapOf<String, TaskViews>()
    private val handler = Handler(Looper.getMainLooper())
    private var records = emptyList<JSONObject>()
    private var members = emptyList<JSONObject>()
    private var localEndpoint = ""
    private var service: CoreService? = null
    private var bound = false
    private var visible = false
    private var busy = false
    private var dialogOpen = false
    private var running = false
    private var selectedFilter = "all"
    private var moreTasks = false
    private var visibleLimit = 50
    private var lastPresentation = ""
    private var lastTasks: JSONArray? = null
    private var pollIndex = 0
    private val retries = TransferPollSchedule()
    private var networkRevision = -1L
    private val observer: (JSONObject) -> Unit = { render(it) }
    private var scheduled = Long.MAX_VALUE
    private val poll = Runnable { scheduled = Long.MAX_VALUE; queryNext() }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            refresh()
        }
        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            cancelPoll()
            status.text = "节点服务已停止，本机传输记录仍保留。"
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(savedInstanceState)
        ui = UiKit(this)
        selectedFilter = savedInstanceState?.getString("filter", "all") ?: "all"
        val screen = ui.screen("传输记录", "文件复制与进度", onRefresh = { refresh() }, onBack = { finish() })
        val body = screen.body
        val overview = ui.actionRow("读取传输记录…", "状态以原执行端为准", "clock")
        summary = overview.title
        body.addView(ui.card(0).apply { addView(overview.view) })
        body.addView(ui.row().apply {
            setPadding(0, ui.dp(16), 0, ui.dp(8))
            for ((key, label) in listOf("all" to "全部", "active" to "待跟进", "complete" to "已结束")) {
                val button = ui.button(label) { selectedFilter = key; visibleLimit = 50; updateFilters(); renderRecords() }
                filterButtons[key] = button
                addView(button, LinearLayout.LayoutParams(0, -2, 1f).apply { if (key != "complete") marginEnd = ui.dp(6) })
            }
        })
        status = ui.text("正在读取本机记录…", 13f, ui.colors.secondary).apply {
            setPadding(0, ui.dp(4), 0, ui.dp(8))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        body.addView(status)
        count = ui.text("", 13f, ui.colors.muted).apply { setPadding(0, ui.dp(8), 0, ui.dp(12)) }
        body.addView(count)
        returnLatest = ui.button("当前含一页历史记录 · 返回最新") {
            submit(JSONObject().put("op", "history_older").put("latest", true), manual = true) {
                visibleLimit = 50
                status.text = "已返回最新记录。"
            }
        }.apply { visibility = View.GONE }
        body.addView(returnLatest)
        listing = ui.column()
        body.addView(listing)
        loadEarlier = ui.button("加载更早记录") {
            if (rows.size < visibleLimit || loadEarlier.tag == true)
                submit(JSONObject().put("op", "history_older"), manual = true) { status.text = "已加载更早记录。" }
            visibleLimit += 50
            renderRecords()
        }.apply { visibility = View.GONE }
        body.addView(loadEarlier)
        body.addView(ui.text("进行中的任务会自动更新。结果未知时查询原任务，不重复提交。", 13f, ui.colors.muted).apply {
            setPadding(0, ui.dp(8), 0, ui.dp(12))
        })
        AndroidNavigation.setDetailContent(this, screen.root)
        updateFilters()
    }

    private fun render(snapshot: JSONObject) {
        if (!visible || isFinishing || isDestroyed) return
        running = snapshot.optBoolean("running") && snapshot.optJSONObject("android_runtime")?.optString("phase") != "stopping"
        localEndpoint = snapshot.optJSONObject("profile")?.optString("endpoint").orEmpty()
        val roster = snapshot.optJSONArray("members") ?: JSONArray()
        members = (0 until roster.length()).mapNotNull { roster.optJSONObject(it) }
        val tasks = snapshot.optJSONObject("storage")?.optJSONArray("tasks") ?: JSONArray()
        moreTasks = snapshot.optJSONObject("storage")?.optBoolean("more_tasks") == true
        val network = snapshot.optJSONObject("platform_status")?.optJSONObject("network")
        val revision = network?.optLong("revision", -1L) ?: -1L
        if (networkRevision != revision && network?.optBoolean("available") == true &&
            !network.optBoolean("blocked") && !network.optBoolean("suspended")) {
            retries.reconnected()
            schedulePoll()
        }
        networkRevision = revision
        returnLatest.visibility = if (snapshot.optJSONObject("storage")?.optBoolean("historical_tasks") == true)
            View.VISIBLE else View.GONE
        val signature = roster.toString() + localEndpoint + running + moreTasks
        if (tasks === lastTasks && signature == lastPresentation) return
        lastTasks = tasks
        lastPresentation = signature
        records = (tasks.length() - 1 downTo 0).mapNotNull { tasks.optJSONObject(it) }
        val active = records.count { transferPhase(it) in setOf("running", "accepted", "cancelling") }
        summary.text = if (active > 0) "$active 项正在处理" else "${records.size} 项传输记录"
        renderRecords()
        schedulePoll()
    }

    private fun updateFilters() {
        for ((key, button) in filterButtons) {
            val selected = key == selectedFilter
            button.isSelected = selected
            button.backgroundTintList = ColorStateList.valueOf(if (selected) ui.colors.accent else ui.colors.soft)
            button.setTextColor(if (selected) ui.colors.onAccent else ui.colors.secondary)
        }
    }

    private fun renderRecords() {
        val filtered = records.filter {
            when (selectedFilter) {
                "active" -> transferPhase(it) !in setOf("complete", "cancelled")
                "complete" -> transferPhase(it) in setOf("complete", "cancelled")
                else -> true
            }
        }
        val shown = filtered.take(visibleLimit)
        val ids = shown.map { it.optString("request_id") }
        if (ids != rows.keys.toList() || listing.childCount == 0 || shown.isEmpty()) {
            listing.removeAllViews()
            val previous = rows.toMap()
            rows.clear()
            for (id in ids) {
                val row = previous[id] ?: createRow(id)
                rows[id] = row
                listing.addView(row.view, LinearLayout.LayoutParams(-1, -2).apply { bottomMargin = ui.dp(12) })
            }
            if (shown.isEmpty()) listing.addView(ui.card(24).apply {
                addView(ui.text(if (records.isEmpty()) "还没有传输记录" else "没有这一类传输", 17f, bold = true))
                addView(ui.text(if (records.isEmpty()) "在存储页选择来源和目标目录后，复制任务会显示在这里。" else "切换筛选可以查看其他记录。", 14f, ui.colors.secondary).apply {
                    setPadding(0, ui.dp(8), 0, 0)
                })
            })
        }
        count.text = if (shown.size == filtered.size) "${shown.size} 项${if (selectedFilter == "all") "记录" else "筛选结果"}"
            else "已展示 ${shown.size} / ${filtered.size} 项"
        loadEarlier.tag = shown.size == filtered.size && moreTasks
        loadEarlier.isEnabled = !busy
        returnLatest.isEnabled = !busy
        loadEarlier.visibility = if (shown.size < filtered.size || moreTasks) View.VISIBLE else View.GONE
        for (record in shown) rows[record.optString("request_id")]?.let { updateRow(it, record) }
    }

    private fun createRow(id: String): TaskViews {
        val card = ui.card()
        val heading = ui.row().apply { gravity = Gravity.CENTER_VERTICAL }
        heading.addView(ui.icon("copy", ui.colors.accent, 24), LinearLayout.LayoutParams(ui.dp(32), ui.dp(32)))
        val words = ui.column().apply { setPadding(ui.dp(8), 0, 0, 0) }
        val name = ui.text("文件复制", 16f, bold = true)
        val route = ui.text("", 13f, ui.colors.secondary).apply { setPadding(0, ui.dp(4), 0, 0) }
        words.addView(name)
        words.addView(route)
        heading.addView(words, LinearLayout.LayoutParams(0, -2, 1f))
        heading.addView(ui.iconButton("more", "查看传输详情") { record(id)?.let { showDetails(it) } })
        card.addView(heading)
        val state = ui.text("", 14f, ui.colors.accent, bold = true).apply { setPadding(0, ui.dp(14), 0, ui.dp(8)) }
        card.addView(state)
        val progress = ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal).apply {
            max = 1000
            isIndeterminate = false
            progressTintList = ColorStateList.valueOf(ui.colors.accent)
            progressBackgroundTintList = ColorStateList.valueOf(ui.colors.soft)
        }
        card.addView(progress, LinearLayout.LayoutParams(-1, ui.dp(6)))
        val statistics = ui.text("", 13f, ui.colors.secondary).apply { setPadding(0, ui.dp(8), 0, 0) }
        val note = ui.text("", 13f, ui.colors.warning).apply { setPadding(0, ui.dp(8), 0, 0) }
        card.addView(statistics)
        card.addView(note)
        val actions = ui.row().apply { setPadding(0, ui.dp(10), 0, 0) }
        val query = ui.button("刷新状态") { taskAction("copy_query", id) }
        val cancel = ui.button("取消传输", danger = true) { confirmCancel(id) }
        val resume = ui.button("恢复传输") { taskAction("copy_resume", id) }
        actions.addView(query, LinearLayout.LayoutParams(0, -2, 1f))
        actions.addView(cancel, LinearLayout.LayoutParams(0, -2, 1f).apply { marginStart = ui.dp(8) })
        actions.addView(resume, LinearLayout.LayoutParams(0, -2, 1f).apply { marginStart = ui.dp(8) })
        card.addView(actions)
        return TaskViews(card, name, route, state, progress, statistics, note, query, cancel, resume)
    }

    private fun updateRow(row: TaskViews, record: JSONObject) {
        val phase = transferPhase(record)
        val latest = record.optJSONObject("latest")
        val job = latest?.optJSONObject("job") ?: record.optJSONObject("job")
        row.name.text = job?.optString("name")?.takeIf { it.isNotBlank() }
            ?: if (record.optJSONObject("request")?.optBoolean("directory") == true) "文件夹复制" else "文件复制"
        val request = record.optJSONObject("request")
        row.route.text = "${locationName(request?.optJSONObject("source"))}  →  ${locationName(request?.optJSONObject("destination"))}"
        row.state.text = phaseLabel(phase)
        row.state.setTextColor(when (phase) {
            "complete" -> ui.colors.good
            "error", "failed" -> ui.colors.danger
            "missing", "unknown", "interrupted", "cancelling" -> ui.colors.warning
            "cancelled" -> ui.colors.secondary
            else -> ui.colors.accent
        })
        val bytes = job?.nullableLong("bytes")
        val total = job?.nullableLong("total")
        val speed = job?.nullableLong("speed")
        val hasProgress = bytes != null && total != null && total > 0
        row.progress.visibility = if (hasProgress) View.VISIBLE else View.GONE
        if (hasProgress) row.progress.setProgress(((bytes!!.toDouble() / total!! * 1000).toInt()).coerceIn(0, 1000), ValueAnimator.areAnimatorsEnabled())
        row.statistics.text = buildList {
            if (bytes != null) add("已传 ${Formatter.formatFileSize(this@TransfersActivity, bytes)}" + if (total != null && total > 0) " / ${Formatter.formatFileSize(this@TransfersActivity, total)}" else "")
            if (speed != null && phase == "running") add("${Formatter.formatFileSize(this@TransfersActivity, speed)}/s")
            if (hasProgress) add("${((bytes!!.toDouble() / total!!) * 100).toInt().coerceIn(0, 100)}%")
        }.joinToString(" · ")
        row.statistics.visibility = if (row.statistics.text.isEmpty()) View.GONE else View.VISIBLE
        val queryError = record.optJSONObject("query_error")?.optString("message")?.takeIf { it.isNotBlank() }
        row.note.text = if (phase == "not_started") copyRejection(record) else queryError ?: when (phase) {
            "accepted" -> "已受理，尚未确认执行进度。"
            "cancelling" -> "取消已受理，等待执行端确认最终状态。"
            "missing" -> "原执行端未找到该任务，未重新提交。"
            "unknown", "submitting" -> "结果尚未确认，请查询原任务。"
            else -> job?.optJSONObject("failure")?.optString("message").orEmpty()
        }
        row.note.visibility = if (row.note.text.isEmpty()) View.GONE else View.VISIBLE
        row.cancel.visibility = if (phase in setOf("running", "accepted")) View.VISIBLE else View.GONE
        // The existing resume endpoint explicitly supports native jobs only.
        row.resume.visibility = if (phase in setOf("cancelled", "error", "failed", "interrupted") && job?.optString("mode") == "native") View.VISIBLE else View.GONE
        row.query.visibility = if (phase == "not_started") View.GONE else View.VISIBLE
        row.query.isEnabled = !busy
        row.cancel.isEnabled = !busy
        row.resume.isEnabled = !busy
    }

    private fun showDetails(record: JSONObject) {
        val body = ui.column()
        val executor = record.optJSONObject("executor")?.optJSONObject("member")
        fun detail(label: String, value: String) {
            body.addView(ui.text(label, 13f, ui.colors.muted).apply { setPadding(0, ui.dp(12), 0, ui.dp(4)) })
            body.addView(ui.text(value, 15f).apply { setTextIsSelectable(true) })
        }
        detail("状态", phaseLabel(transferPhase(record)))
        detail("执行设备", memberName(executor))
        record.optJSONObject("task")?.optString("owner_account")?.takeIf { it.isNotBlank() }?.let { detail("执行账户", it) }
        detail("原请求编号", record.optString("request_id"))
        record.nullableLong("created_at_ms")?.let { detail("创建时间", DateFormat.getDateTimeInstance(DateFormat.MEDIUM, DateFormat.SHORT).format(Date(it))) }
        val job = record.optJSONObject("latest")?.optJSONObject("job")
        job?.optString("name")?.takeIf { it.isNotBlank() }?.let { detail("文件或目录", it) }
        detail("来源", locationName(record.optJSONObject("request")?.optJSONObject("source")))
        detail("目标", locationName(record.optJSONObject("request")?.optJSONObject("destination")))
        body.addView(ui.text("查询、取消与恢复都交给这次复制的原执行端。", 13f, ui.colors.secondary).apply { setPadding(0, ui.dp(16), 0, 0) })
        pauseForDialog(ui.sheet("传输详情", body))
    }

    private fun confirmCancel(id: String) {
        if (busy) return
        dialogOpen = true
        cancelPoll()
        // The local dialog only confirms intent; the receipt remains cancelling until a later query.
        val dialog = android.app.AlertDialog.Builder(this)
            .setTitle("取消这次传输？")
            .setMessage("已完成的文件会保留，未完成部分以执行端的最终结果为准。")
            .setNegativeButton("继续传输", null)
            .setPositiveButton("取消传输") { _, _ -> taskAction("copy_cancel", id) }
            .create()
        pauseForDialog(dialog)
        dialog.show()
        dialog.getButton(android.app.AlertDialog.BUTTON_POSITIVE).setTextColor(ui.colors.danger)
    }

    private fun pauseForDialog(dialog: Dialog) {
        dialogOpen = true
        cancelPoll()
        dialog.setOnDismissListener { dialogOpen = false; schedulePoll() }
    }

    private fun refresh() {
        if (!visible || busy) return
        retries.reset()
        submit(JSONObject().put("op", "status"), manual = true) {
            status.text = "本机记录已刷新。"
            queryNext()
        }
    }

    private fun queryNext() {
        if (!visible || isFinishing || isDestroyed) return
        if (busy || dialogOpen || !running || service == null) { schedulePoll(); return }
        val now = android.os.SystemClock.elapsedRealtime()
        val active = pollableIds().filter { retries.due(it) <= now }
        if (active.isEmpty()) { schedulePoll(); return }
        val selected = active[pollIndex.mod(active.size)]
        pollIndex = (pollIndex + 1) % active.size
        taskAction("copy_query", selected, automatic = true)
    }

    private fun pollableIds() = records.filter { transferPhase(it) in setOf("running", "accepted", "cancelling") }
        .map { it.getString("request_id") }

    private fun cancelPoll() {
        scheduled = Long.MAX_VALUE
        handler.removeCallbacks(poll)
    }

    private fun schedulePoll() {
        if (!visible || !running || busy || dialogOpen || isFinishing || isDestroyed) return cancelPoll()
        val now = android.os.SystemClock.elapsedRealtime()
        val next = retries.nextDeadline(pollableIds(), now, scheduled)
        if (next == scheduled) return
        cancelPoll()
        if (next != Long.MAX_VALUE) {
            scheduled = next
            handler.postDelayed(poll, next - now)
        }
    }

    private fun taskAction(op: String, id: String, automatic: Boolean = false) {
        if (!automatic) retries.clear(id)
        fun failed(code: String) {
            if (op == "copy_query") retries.failed(id, code, android.os.SystemClock.elapsedRealtime())
        }
        submit(JSONObject().put("op", op).put("request_id", id), manual = !automatic, onFailure = { failed("connection_closed") }) { result ->
            val error = result.optJSONObject("query_error")
            val latest = result.optJSONObject("latest")
            if (error != null) {
                failed(error.optString("code"))
                status.text = error.optString("message", "请求尚未确认，请查询原执行端。")
            } else {
                retries.clear(id)
                if (!automatic) status.text = when {
                    latest?.optBoolean("found", true) == false -> "原执行端未找到任务，未重新提交。"
                    op == "copy_cancel" -> "取消请求已受理，等待执行端确认最终状态。"
                    op == "copy_resume" -> "已请求原任务恢复，将继续查询进度。"
                    else -> "已更新原执行端的任务状态。"
                }
            }
        }
    }

    private fun submit(request: JSONObject, manual: Boolean, onFailure: () -> Unit = {}, done: (JSONObject) -> Unit) {
        if (!visible) return
        val owner = service ?: run { if (manual) status.text = "节点服务尚未连接。"; return }
        if (busy) { if (manual) status.text = "正在查询上一项任务，请稍候。"; return }
        busy = true
        cancelPoll()
        if (manual) status.text = "正在查询原执行端…"
        renderRecords()
        owner.submit(request) { response -> runOnUiThread {
            busy = false
            if (!visible || isFinishing || isDestroyed) return@runOnUiThread
            if (response.optBoolean("ok")) done(response.optJSONObject("result") ?: JSONObject())
            else { onFailure(); status.text = response.optString("message", "查询未确认，请稍后手动刷新。"); }
            renderRecords()
            schedulePoll()
        } }
    }

    private fun locationName(location: JSONObject?): String {
        val owner = location?.optJSONObject("object")?.optJSONObject("owner")
        return owner?.let { memberName(it) } ?: "未记录设备"
    }
    private fun memberName(reference: JSONObject?): String {
        if (reference == null) return "未记录设备"
        if (reference.optString("endpoint") == localEndpoint) return "本机"
        return members.firstOrNull { profile -> listOf("endpoint", "member", "incarnation").all { profile.optString(it) == reference.optString(it) } }
            ?.optString("name")?.takeIf { it.isNotBlank() } ?: "设备 ${reference.optString("endpoint").take(8)}"
    }
    private fun record(id: String) = records.firstOrNull { it.optString("request_id") == id }
    private fun JSONObject.nullableLong(key: String): Long? = (opt(key) as? Number)?.toLong()?.takeIf { it >= 0 }
    private fun phaseLabel(phase: String) = when (phase) {
        "complete" -> "已完成"
        "running" -> "进行中"
        "accepted" -> "已受理，待查询"
        "cancelled" -> "已取消"
        "cancelling" -> "取消已受理，待查询"
        "error", "failed" -> "失败"
        "interrupted" -> "已中断"
        "not_started" -> "未执行"
        "missing" -> "执行端未找到"
        else -> "结果未知"
    }
    override fun onSaveInstanceState(state: Bundle) { state.putString("filter", selectedFilter); super.onSaveInstanceState(state) }
    override fun onStart() {
        super.onStart()
        visible = true
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
        schedulePoll()
    }
    override fun onStop() {
        visible = false
        cancelPoll()
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false; service = null
        super.onStop()
    }
}
