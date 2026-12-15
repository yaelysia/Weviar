package org.weviar.android

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import org.json.JSONArray
import org.json.JSONObject

internal data class ExchangeInput(val text: String = "", val uris: List<String> = emptyList(),
    val mime: String = "", val plain: Boolean = false)
internal data class Recipient(val endpoint: String, val member: String, val incarnation: String, val label: String)
internal data class Attachment(val token: String, val name: String, val type: String, val bytes: Long)
internal data class Message(val id: String, val incoming: Boolean, val peer: Recipient?, val time: Long,
    val unread: Boolean, val link: Boolean, val text: String, val count: Int,
    val files: List<Attachment>, val status: Delivery)
internal data class Mailbox(val peers: List<Recipient>, val messages: List<Message>, val unread: Int, val active: Boolean)

/** The only exchange screen dependency on the service and wire format. */
internal class ExchangeRepository(private val context: Context, private val show: (Mailbox) -> Unit,
    private val feedback: (String) -> Unit) : ServiceConnection {
    companion object {
        fun unread(state: JSONObject) = state.optJSONObject("storage")?.optInt("unread") ?: 0
    }

    private var service: CoreService? = null
    private var bound = false
    private var last: Mailbox? = null
    private var previous: JSONObject? = null
    private var lastRoster = ""
    private val listener: (JSONObject) -> Unit = { update(it) }

    fun connect() {
        bound = context.bindService(Intent(context, CoreService::class.java), this, Context.BIND_AUTO_CREATE)
        if (!bound) feedback("暂时无法连接本机服务")
    }
    fun disconnect() {
        service?.removeObserver(listener)
        if (bound) context.unbindService(this)
        service = null
        bound = false
        previous = null
    }
    override fun onServiceConnected(name: ComponentName, binder: IBinder) {
        service = (binder as CoreService.LocalBinder).service
        service?.observe(listener)
    }
    override fun onServiceDisconnected(name: ComponentName) {
        service = null
        feedback("本机服务已断开")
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
                row.optLong(if (incoming) "received_at_ms" else "created_at_ms"), incoming && row.isNull("read_at_ms"),
                link, item.value(if (link) "url" else "text"), count, attachments, status)
        }
        val messages = storage.rows("inbox").map { message(it, true) } + storage.rows("outbox").map { message(it, false) }
        val model = Mailbox(peers, messages.sortedByDescending { it.time }, unread(state), active)
        last = model
        show(model)
    }

    private fun submit(request: JSONObject, done: (JSONObject) -> Unit = {}) {
        val owner = service ?: return feedback("服务尚未连接")
        owner.submit(request) reply@{ response ->
            if (!bound) return@reply
            if (!response.optBoolean("ok")) feedback(response.optString("message", "操作失败"))
            else done(response.optJSONObject("result") ?: JSONObject())
        }
    }

    fun refresh() = submit(JSONObject().put("op", "status"))
    fun prepare(input: ExchangeInput, id: String, done: (String) -> Unit) {
        submit(JSONObject().put("op", "content_import").put("request_id", id).put("plain_text", input.plain)
            .put("text", input.text).put("uris", JSONArray(input.uris)).put("mime_type", input.mime)) {
            done(it.getString("request_id"))
        }
    }
    fun send(id: String, recipient: Recipient) {
        val member = JSONObject().put("endpoint", recipient.endpoint).put("member", recipient.member)
            .put("incarnation", recipient.incarnation)
        submit(JSONObject().put("op", "content_send").put("request_id", id)
            .put("target", JSONObject().put("member", member))) {
            feedback(when (it.optString("state")) {
                "pending" -> "对端尚未受理，已保留待发送内容"
                "received" -> "消息已送达"
                else -> "结果未知，请查询原回执"
            })
        }
    }
    fun receipt(id: String) = submit(JSONObject().put("op", "content_receipt").put("request_id", id)) {
        feedback("已更新原回执")
    }
    fun read(id: String) = submit(JSONObject().put("op", "storage_query").put("operation",
        JSONObject().put("method", "content.mark_read").put("item_id", id)))
    fun fetch(id: String) = submit(JSONObject().put("op", "content_fetch").put("item_id", id))
}
