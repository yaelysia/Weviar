package org.weviar.android

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import org.json.JSONArray
import org.json.JSONObject

/** The only exchange screen dependency on the service and wire format. */
internal class ExchangeRepository(private val app: Context, private val show: (Mailbox) -> Unit,
    private val feedback: (String) -> Unit) : ServiceConnection {
    companion object {
        fun unread(state: JSONObject) = state.optJSONObject("storage")?.optInt("unread") ?: 0
    }

    // While a confirmed import/send is running, retain only the application binding.
    // Screen observers and receipt timers still stop immediately on leaving the page.
    private var submitted = 0
    private var registered = false
    private var service: CoreService? = null
    private var bound = false
    private var last: Mailbox? = null
    private var previous: JSONObject? = null
    private var lastRoster = ""
    private val listener: (JSONObject) -> Unit = { update(it) }

    private val main = android.os.Handler(android.os.Looper.getMainLooper())
    private val checks = ReceiptSchedule()
    private var checking = false
    private val checkReceipt = Runnable { refreshNext() }

    private fun schedule() {
        main.removeCallbacks(checkReceipt)
        val model = last ?: return
        if (checking || !bound || !model.active || service == null) return
        val next = checks.next(model.messages, android.os.SystemClock.uptimeMillis()) ?: return
        main.postAtTime(checkReceipt, next.second)
    }

    private fun refreshNext() {
        val owner = service ?: return
        val model = last ?: return
        if (!bound || checking || !model.active) return
        val now = android.os.SystemClock.uptimeMillis()
        val next = checks.next(model.messages, now) ?: return
        if (next.second > now) return schedule()
        checking = true
        checks.attempted(next.first, now)
        owner.refreshMessageReceipt(next.first) {
            checking = false
            if (bound) schedule()
        }
    }

    fun connect() {
        if (!registered) registered = app.bindService(Intent(app, CoreService::class.java), this, Context.BIND_AUTO_CREATE)
        bound = registered
        if (!bound) feedback("暂时无法连接本机服务") else service?.observe(listener)
    }
    fun disconnect() {
        main.removeCallbacks(checkReceipt)
        checks.clear()
        service?.removeObserver(listener)
        bound = false
        previous = null
        releaseIfIdle()
    }
    private fun releaseIfIdle() {
        if (bound || submitted != 0 || !registered) return
        app.unbindService(this)
        registered = false
        service = null
    }
    override fun onServiceConnected(name: ComponentName, binder: IBinder) {
        service = (binder as CoreService.LocalBinder).service
        if (bound) service?.observe(listener)
    }
    override fun onServiceDisconnected(name: ComponentName) {
        service = null
        if (bound) feedback("本机服务已断开")
    }

    private fun JSONObject.rows(key: String): List<JSONObject> {
        val values = optJSONArray(key) ?: return emptyList()
        return (0 until values.length()).mapNotNull { values.optJSONObject(it) }
    }
    private fun JSONObject.recipient() = Recipient(optString("endpoint"), optString("member"),
        optString("incarnation"), optString("name").ifBlank { optString("endpoint").take(10) })
    private fun JSONObject.value(key: String) = if (isNull(key)) "" else optString(key)

    private fun update(state: JSONObject) {
        val storage = state.optJSONObject("storage") ?: return
        val local = state.optJSONObject("profile")?.optString("endpoint")
        val active = state.optString("membership") == "active" && state.optBoolean("running")
        val roster = state.optJSONArray("members")?.toString().orEmpty()
        if (storage === previous && lastRoster == roster && last?.active == active) return
        previous = storage
        lastRoster = roster
        val peers = state.rows("members").filter { it.optString("endpoint") != local && !it.isNull("native_access") }
            .map { it.recipient() }.sortedBy { it.label }
        fun message(row: JSONObject, incoming: Boolean): Message {
            val item = row.getJSONObject("content")
            val count = item.optJSONArray("files")?.length() ?: 0
            val ref = (if (incoming) row.optJSONObject("sender") else row.optJSONObject("executor")?.optJSONObject("member"))?.recipient()
            val peer = ref?.let { id -> peers.find { it.copy(label = id.label) == id } ?: id }
            val receipt = row.optJSONObject("receipt")?.optJSONObject("result")
            val attachments = row.rows("attachments").map {
                Attachment(it.getString("token"), it.getString("name"), it.optString("mime"), it.optLong("size", -1))
            }
            val status = ExchangePolicy.delivery(row.optString("state"),
                (if (incoming) row else receipt)?.optString("attachment_state"), count, if (incoming) attachments.size else null)
            val link = item.optString("kind") == "link"
            return Message(row.getString(if (incoming) "item_id" else "request_id"), incoming, peer,
                if (incoming) row.optLong("received_at_ms") else row.optLong("sent_at_ms", row.optLong("created_at_ms")),
                incoming && row.isNull("read_at_ms"),
                link, item.value(if (link) "url" else "text"), count, attachments, status,
                receipt != null && (!receipt.isNull("read_at_ms") || receipt.optBoolean("read")))
        }
        val messages = storage.rows("inbox").map { message(it, true) } + storage.rows("outbox").map { message(it, false) }
        val model = Mailbox(peers, messages.sortedByDescending { it.time }, unread(state), active,
            storage.optBoolean("more_inbox") || storage.optBoolean("more_outbox"),
            storage.optBoolean("historical_inbox") || storage.optBoolean("historical_outbox"))
        last = model
        show(model)
        schedule()
    }

    private fun submit(request: JSONObject, done: (JSONObject) -> Unit = {}) {
        val owner = service ?: return feedback("服务尚未连接")
        val retain = request.optString("op") in setOf("content_import", "content_send")
        if (retain) submitted++
        owner.submit(request) { response ->
            main.post {
                if (retain) submitted--
                releaseIfIdle()
                if (!bound || service !== owner) return@post
                if (!response.optBoolean("ok")) feedback(response.optString("message", "操作失败"))
                else done(response.optJSONObject("result") ?: JSONObject())
            }
        }
    }

    fun older(latest: Boolean = false) = submit(JSONObject().put("op", "history_older")
        .put("messages", true).put("latest", latest))

    fun refresh() {
        checks.clear()
        schedule()
        submit(JSONObject().put("op", "status"))
    }
    private fun target(recipient: Recipient) = JSONObject().put("member", JSONObject()
        .put("endpoint", recipient.endpoint).put("member", recipient.member).put("incarnation", recipient.incarnation))

    fun prepare(input: ExchangeInput, id: String, recipient: Recipient? = null, done: (String) -> Unit) {
        val request = JSONObject().put("op", "content_import").put("request_id", id).put("plain_text", input.plain)
            .put("text", input.text).put("uris", JSONArray(input.uris)).put("mime_type", input.mime)
        if (recipient != null) request.put("target", target(recipient))
        submit(request) {
            if (recipient != null) sent(it) else done(it.getString("request_id"))
        }
    }

    private fun sent(result: JSONObject) = feedback(when (result.optString("state")) {
        "pending" -> "未发送，已保留在待发送中"
        "received" -> "消息已送达"
        else -> "结果未知，请查询原回执"
    })

    fun send(id: String, recipient: Recipient) =
        submit(JSONObject().put("op", "content_send").put("request_id", id)
            .put("target", target(recipient)), ::sent)

    fun receipt(id: String) = submit(JSONObject().put("op", "content_receipt").put("request_id", id)) {
        feedback("已更新原回执")
    }
    fun read(id: String) = submit(JSONObject().put("op", "storage_query").put("operation",
        JSONObject().put("method", "content.mark_read").put("item_id", id)))
    fun fetch(id: String) = submit(JSONObject().put("op", "content_fetch").put("item_id", id))
}
