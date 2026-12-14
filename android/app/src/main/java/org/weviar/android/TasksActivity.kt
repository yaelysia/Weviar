package org.weviar.android

import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Bundle
import android.os.IBinder
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** Task and content state is read from the phone's persistent local records and real executors. */
class TasksActivity : Activity() {
    private var service: CoreService? = null
    private var bound = false
    private lateinit var status: TextView
    private lateinit var copies: LinearLayout
    private lateinit var inbox: LinearLayout
    private lateinit var outbox: LinearLayout
    private lateinit var composer: EditText
    private lateinit var summary: TextView
    private var lastRecords = ""
    private var members = emptyList<JSONObject>()
    private var busy = false
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            refresh()
        }
        override fun onServiceDisconnected(name: ComponentName) { service = null; status.text = "节点服务已停止。" }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(savedInstanceState)
        val body = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(18), dp(20), dp(24)) }
        text(body, "任务与内容", 24f)
        summary = text(body, "", 14f)
        status = text(body, "读取本机任务记录…", 14f)
        button(body, "刷新状态") { refresh() }
        text(body, "文件任务", 20f); copies = section(body)
        text(body, "收到的内容", 20f); inbox = section(body)
        text(body, "待发送与发送记录", 20f)
        composer = EditText(this).apply { hint = "文本或链接"; minLines = 2; maxLines = 4 }
        body.addView(composer)
        button(body, "保存到待发送") {
            val value = composer.text.toString()
            if (value.isNotBlank()) submit(JSONObject().put("op", "content_import").put("text", value).put("request_id", newId())) {
                if (composer.text.toString() == value) composer.setText("")
                status.text = "内容已保存到本机待发送。"
            }
        }
        outbox = section(body)
        AndroidNavigation.setContent(this, "tasks", ScrollView(this).apply { isFillViewport = true; addView(body) })
    }

    private fun render(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        val storage = state.optJSONObject("storage") ?: JSONObject()
        val localEndpoint = state.optJSONObject("profile")?.optString("endpoint")
        val roster = state.optJSONArray("members") ?: JSONArray()
        members = (0 until roster.length()).map { roster.getJSONObject(it) }
            .filter { it.optString("endpoint") != localEndpoint && !it.isNull("native_access") }
        val runtime = state.optJSONObject("android_runtime") ?: JSONObject()
        summary.text = if (runtime.optString("phase") == "stopping") "节点正在停止，本机记录仍保留。"
            else "本机记录 · ${members.size} 个原生成员"
        val tasks = storage.optJSONArray("tasks") ?: JSONArray()
        val received = storage.optJSONArray("inbox") ?: JSONArray()
        val sent = storage.optJSONArray("outbox") ?: JSONArray()
        val records = JSONArray().put(tasks).put(received).put(sent).put(roster).toString()
        if (records == lastRecords) return
        lastRecords = records
        renderCopies(tasks)
        renderInbox(received)
        renderOutbox(sent)
    }

    private fun matches(profile: JSONObject, ref: JSONObject) =
        listOf("endpoint", "member", "incarnation").all { profile.getString(it) == ref.getString(it) }

    private fun taskAction(op: String, id: String, message: String) {
        submit(JSONObject().put("op", op).put("request_id", id)) { record ->
            val latest = record.optJSONObject("latest")
            status.text = when {
                !record.isNull("query_error") -> record.optJSONObject("query_error")?.optString("message")
                    ?.takeIf { it.isNotBlank() } ?: "请求未确认，请查询原执行端。"
                latest?.optBoolean("found", true) == false -> "执行端未找到原任务，未重新提交。"
                else -> message
            }
        }
    }

    private fun renderCopies(records: JSONArray) {
        copies.removeAllViews()
        if (records.length() == 0) { text(copies, "暂无文件任务。", 14f); return }
        for (i in maxOf(0, records.length() - 50) until records.length()) {
            val record = records.optJSONObject(i) ?: continue
            val id = record.optString("request_id")
            val latest = record.optJSONObject("latest")
            val phase = when {
                latest?.optBoolean("found", true) == false -> "missing"
                latest?.optBoolean("accepted") == true -> "cancelling"
                else -> (latest?.optJSONObject("job") ?: latest)?.optString("phase")?.takeIf { it.isNotBlank() }
                    ?: record.optString("state", "unknown")
            }
            val ref = record.getJSONObject("executor").getJSONObject("member")
            val owner = members.firstOrNull { matches(it, ref) }?.optString("name")?.takeIf { it.isNotBlank() }
                ?: ref.getString("endpoint").take(12)
            val label = when (phase) {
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
            text(copies, "复制 · $label · $owner\n${id.take(12)}")
            button(copies, "查询原执行端") { taskAction("copy_query", id, "已查询原执行端。") }
            if (phase == "running" || phase == "accepted") {
                button(copies, "请求取消") { taskAction("copy_cancel", id, "取消请求已受理，请查询最终状态。") }
            } else if (phase in setOf("cancelled", "error", "interrupted", "failed")) {
                button(copies, "恢复未完成文件") { taskAction("copy_resume", id, "已请求原任务恢复，请查询进度。") }
            }
        }
    }

    private fun renderInbox(records: JSONArray) {
        inbox.removeAllViews()
        if (records.length() == 0) { text(inbox, "暂无收件。", 14f); return }
        for (i in maxOf(0, records.length() - 50) until records.length()) {
            val item = records.optJSONObject(i) ?: continue
            text(inbox, (if (item.isNull("read_at_ms")) "未读 · " else "已读 · ") + describe(item.optJSONObject("content")))
            if (item.isNull("read_at_ms")) button(inbox, "标为已读") {
                submit(JSONObject().put("op", "storage_query").put("operation", JSONObject()
                    .put("method", "content.mark_read").put("item_id", item.getString("item_id")))) { status.text = "已标记为已读。" }
            }
        }
    }

    private fun renderOutbox(records: JSONArray) {
        outbox.removeAllViews()
        if (records.length() == 0) { text(outbox, "没有待发送内容。系统分享菜单也可以选择织域。", 14f); return }
        for (i in maxOf(0, records.length() - 50) until records.length()) {
            val item = records.optJSONObject(i) ?: continue
            val id = item.optString("request_id")
            val phase = item.optString("state", "unknown")
            text(outbox, describe(item.optJSONObject("content")) + " · " + when (phase) {
                "received" -> "对端已持久保存"
                "pending" -> "待发送"
                "sending" -> "正在发送"
                else -> "结果未知，请查询原接收端"
            })
            val original = item.optJSONObject("executor")?.optJSONObject("member")
            val recipients = members.filter { original == null || matches(it, original) }
            if (phase == "pending" && recipients.isNotEmpty()) button(outbox, "选择接收设备") {
                AlertDialog.Builder(this).setTitle("发送到").setItems(recipients.map { it.optString("name", "未命名设备") }.toTypedArray()) { _, which ->
                    submit(JSONObject().put("op", "content_send").put("request_id", id).put("target", target(recipients[which]))) {
                        status.text = if (it.optString("state") == "received") "接收设备已保存内容。" else "接收结果尚未确认，请查询原回执。"
                    }
                }.show()
            }
            if (!item.isNull("executor") && phase != "received") button(outbox, "查询原接收回执") {
                submit(JSONObject().put("op", "content_receipt").put("request_id", id)) {
                    status.text = if (it.optString("state") == "received") "接收设备已保存内容。" else "尚未确认持久接收，未重新发送。"
                }
            }
        }
    }

    private fun refresh() { submit(JSONObject().put("op", "status")) { status.text = "状态已刷新。" } }
    private fun submit(request: JSONObject, done: (JSONObject) -> Unit = {}) {
        val owner = service ?: run { status.text = "节点服务尚未连接。"; return }
        if (busy) { status.text = "正在处理上一项请求。"; return }
        busy = true
        owner.submit(request) { result -> runOnUiThread {
            busy = false
            if (!isFinishing && !isDestroyed) {
                if (!result.optBoolean("ok")) status.text = result.optString("message", "操作失败。")
                else done(result.optJSONObject("result") ?: JSONObject())
            }
        } }
    }
    private fun target(profile: JSONObject) = JSONObject().put("member", JSONObject()
        .put("endpoint", profile.getString("endpoint")).put("member", profile.getString("member")).put("incarnation", profile.getString("incarnation")))
    private fun describe(item: JSONObject?): String = when (item?.optString("kind")) {
        "link" -> item.optString("url")
        "files" -> "文件引用 × ${item.optJSONArray("files")?.length() ?: 0}" + item.optString("text").takeIf { it.isNotBlank() }?.let { " · $it" }.orEmpty()
        "text" -> item.optString("text")
        else -> item?.optString("text")?.ifBlank { "织域内容" } ?: "织域内容"
    }
    private fun newId() = UUID.randomUUID().toString().replace("-", "")
    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
    private fun section(parent: LinearLayout) = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; parent.addView(this) }
    private fun text(parent: LinearLayout, value: String, size: Float = 16f) = TextView(this).apply {
        text = value; textSize = size; setPadding(0, dp(6), 0, dp(6)); parent.addView(this)
    }
    private fun button(parent: LinearLayout, value: String, action: () -> Unit) = android.widget.Button(this).apply {
        text = value; isAllCaps = false; minHeight = dp(44); setOnClickListener { action() }
        parent.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
    }
    override fun onStart() { super.onStart(); bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE) }
    override fun onStop() { service?.removeObserver(observer); if (bound) unbindService(connection); bound = false; service = null; super.onStop() }
}
