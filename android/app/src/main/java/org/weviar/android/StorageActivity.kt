package org.weviar.android

import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Bundle
import android.os.IBinder
import android.provider.DocumentsContract
import android.view.View
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** Storage and SAF browsing page. Task history and content queues live on TasksActivity. */
class StorageActivity : Activity() {
    private data class Place(val target: JSONObject?, val objectRef: JSONObject, val name: String, val directory: Boolean)
    private var service: CoreService? = null
    private var bound = false
    private lateinit var status: TextView
    private lateinit var browser: LinearLayout
    private lateinit var roots: LinearLayout
    private lateinit var selector: Spinner
    private lateinit var selection: TextView
    private var memberOptions = emptyList<JSONObject>()
    private var memberSignature = ""
    private var currentTarget: JSONObject? = null
    private var currentReference: JSONObject? = null
    private var currentLabel = ""
    private val parents = mutableListOf<Pair<JSONObject?, String>>()
    private var selectedSource: Place? = null
    private var selectedDestination: Place? = null
    private var refreshPending = false
    private var pendingShare: Intent? = null
    private var pendingGrant: JSONObject? = null
    private var shareImported = false
    private var shareId = UUID.randomUUID().toString().replace("-", "")
    private var busy = false
    private val observer: (JSONObject) -> Unit = { state -> render(state) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            refresh()
            drainPendingInputs()
        }
        override fun onServiceDisconnected(name: ComponentName) { service = null; status.text = "节点服务已停止。" }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        pendingGrant = savedInstanceState?.getString("pending_grant")?.let { JSONObject(it) }
        shareImported = savedInstanceState?.getBoolean("share_imported") ?: false
        shareId = savedInstanceState?.getString("share_id") ?: shareId
        if (!shareImported && intent.action in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) pendingShare = intent
        val content = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(20), dp(20), dp(28)) }
        text(content, "存储与复制", 24f)
        status = text(content, "正在连接本机节点…")
        text(content, "开放目录", 20f)
        text(content, "选择系统授权目录后，可以单独暂停其织域访问。停止开放会使旧引用和在途传输失效。", 14f)
        button(content, "添加系统目录") {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION), 300)
        }
        roots = section(content)
        text(content, "浏览与复制", 20f)
        selector = Spinner(this)
        content.addView(selector)
        selector.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onNothingSelected(parent: AdapterView<*>?) {}
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, position: Int, id: Long) {
                val chosen = if (position == 0) null else target(memberOptions.getOrNull(position - 1) ?: return)
                if (chosen?.toString() == currentTarget?.toString()) return
                currentTarget = chosen
                currentReference = null; currentLabel = ""; parents.clear()
                refresh()
            }
        }
        button(content, "刷新当前目录") { refresh() }
        button(content, "上一级") {
            if (busy) return@button
            if (parents.isNotEmpty()) {
                val (reference, label) = parents.removeAt(parents.lastIndex)
                currentReference = reference; currentLabel = label; refresh()
            } else { currentReference = null; currentLabel = ""; refresh() }
        }
        browser = section(content)
        selection = text(content)
        button(content, "开始复制") { submitCopy() }
        AndroidNavigation.setContent(this, "storage", ScrollView(this).apply {
            isFillViewport = true; addView(content)
        })
        showSelection()
    }

    private fun render(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        val localEndpoint = state.optJSONObject("profile")?.optString("endpoint")
        val members = state.optJSONArray("members") ?: JSONArray()
        val candidates = (0 until members.length()).map { members.getJSONObject(it) }
            .filter { it.optString("endpoint") != localEndpoint && !it.isNull("native_access") }
        val signature = candidates.joinToString("|") { it.optString("endpoint") + ":" + it.optString("incarnation") }
        if (signature != memberSignature || selector.adapter == null) {
            memberSignature = signature
            val selected = currentTarget?.optJSONObject("member")?.optString("endpoint")
            memberOptions = candidates
            selector.adapter = ArrayAdapter(this, android.R.layout.simple_spinner_dropdown_item,
                listOf("本机") + candidates.map { it.optString("name", "未命名设备") })
            selector.setSelection(if (selected == null) 0 else candidates.indexOfFirst { it.optString("endpoint") == selected }.let { if (it < 0) 0 else it + 1 })
        }
        val storage = state.optJSONObject("storage") ?: JSONObject()
        roots.removeAllViews()
        val grants = storage.optJSONArray("roots") ?: JSONArray()
        for (index in 0 until grants.length()) {
            val root = grants.getJSONObject(index)
            val reference = root.optJSONObject("object") ?: continue
            val enabled = root.optBoolean("enabled")
            text(roots, root.optString("name") + " · " + if (!root.optBoolean("granted")) "系统授权已撤回" else if (enabled) "正在开放" else "已暂停")
            button(roots, if (enabled) "暂停开放" else "恢复开放") {
                submit(JSONObject().put("op", "storage_enabled").put("root", reference.getString("root")).put("enabled", !enabled)) {
                    status.text = "目录开放设置已更新。"; refresh()
                }
            }
            if (root.optBoolean("system_directory") && root.optBoolean("granted")) button(roots, "移除系统目录授权") {
                submit(JSONObject().put("op", "storage_revoke").put("root", reference.getString("root"))) {
                    status.text = "系统目录授权已移除。"; refresh()
                }
            }
        }
    }

    private fun refresh(after: String? = null) {
        if (service == null) return
        browser.removeAllViews()
        if (busy) { refreshPending = true; return }
        val operation = if (currentReference == null) JSONObject().put("method", "storage.roots")
            else JSONObject().put("method", "storage.list").put("reference", currentReference).put("limit", 100)
                .also { if (after != null) it.put("after", after) }
        query(operation) { result ->
            text(browser, if (currentLabel.isEmpty()) "可访问目录" else currentLabel)
            val here = currentReference
            if (here != null) button(browser, "选当前目录为复制目标") {
                selectedDestination = Place(currentTarget?.let { JSONObject(it.toString()) }, JSONObject(here.toString()), currentLabel, true)
                showSelection()
            }
            val entries = result.optJSONArray("entries") ?: result.optJSONArray("roots") ?: JSONArray()
            for (index in 0 until entries.length()) {
                val entry = entries.getJSONObject(index)
                val obj = entry.optJSONObject("object") ?: continue
                val name = entry.optString("name", "未命名")
                val directory = entry.optBoolean("directory")
                text(browser, (if (directory) "目录 · " else "文件 · ") + name + if (!directory && !entry.isNull("size")) "  " + android.text.format.Formatter.formatFileSize(this, entry.optLong("size")) else "")
                if (directory) button(browser, "打开 $name") {
                    parents.add(currentReference to currentLabel)
                    currentReference = obj; currentLabel = name; refresh()
                }
                button(browser, "选为复制源") {
                    selectedSource = Place(currentTarget?.let { JSONObject(it.toString()) }, JSONObject(obj.toString()), name, directory)
                    showSelection()
                }
                if (directory) button(browser, "选为复制目标") {
                    selectedDestination = Place(currentTarget?.let { JSONObject(it.toString()) }, JSONObject(obj.toString()), name, true)
                    showSelection()
                }
            }
            if (!result.isNull("next") && result.optString("next").isNotEmpty()) button(browser, "下一页") { refresh(result.getString("next")) }
            status.text = "已读取目录。"
        }
    }

    private fun query(operation: JSONObject, done: (JSONObject) -> Unit) {
        val remote = currentTarget?.let { JSONObject(it.toString()) }
        val request = JSONObject().put("op", "storage_query").put("operation", operation)
        if (remote != null) request.put("target", remote)
        submit(request) { result ->
            if (refreshPending) return@submit
            if (remote == null) done(result) else {
                val response = result.optJSONObject("response")
                if (response?.optString("status") == "ok") done(response.getJSONObject("result"))
                else status.text = response?.optJSONObject("error")?.optString("message", "远端操作失败。") ?: "远端响应不完整。"
            }
        }
    }

    private fun submitCopy() {
        val source = selectedSource ?: run { status.text = "请先选择复制源。"; return }
        val destination = selectedDestination ?: run { status.text = "请先选择目标目录。"; return }
        val executor = source.target ?: destination.target ?: run { status.text = "此阶段请选择一个桌面成员作为来源或目标。"; return }
        val endpoint = executor.getJSONObject("member").getString("endpoint")
        fun location(place: Place): JSONObject {
            val owner = place.objectRef.getJSONObject("owner").getString("endpoint")
            return JSONObject().put("source", if (owner == endpoint) "local" else "peer/$owner").put("object", place.objectRef)
        }
        val request = JSONObject().put("request_id", newId()).put("source", location(source))
            .put("destination", location(destination)).put("directory", source.directory)
        val candidates = listOfNotNull(source.target, destination.target)
            .distinctBy { it.getJSONObject("member").toString() }
        submit(JSONObject().put("op", "copy_submit").put("target", executor).put("request", request)
            .put("execution_candidates", JSONArray(candidates))) {
            status.text = if (it.optString("state") == "accepted") "复制已交给所选桌面执行，可在任务中查看和取消。"
                else "复制提交状态：" + it.optString("state") + "。请查询原执行端。"
        }
    }

    private fun drainPendingInputs() {
        if (service == null || busy) return
        val grant = pendingGrant
        if (grant != null) {
            pendingGrant = null
            submit(grant) { status.text = "目录授权已保存。"; refresh() }
        } else importPendingShare()
    }

    private fun importPendingShare() {
        val share = pendingShare ?: return
        if (service == null || shareImported || busy) return
        pendingShare = null
        val uris = linkedSetOf<String>()
        if (share.action == Intent.ACTION_SEND_MULTIPLE) {
            @Suppress("DEPRECATION") val values = share.getParcelableArrayListExtra<android.net.Uri>(Intent.EXTRA_STREAM)
            values?.forEach { uris.add(it.toString()) }
        } else {
            @Suppress("DEPRECATION") val value = share.getParcelableExtra<android.net.Uri>(Intent.EXTRA_STREAM)
            value?.let { uris.add(it.toString()) }
        }
        share.clipData?.let { clip -> for (index in 0 until clip.itemCount) clip.getItemAt(index).uri?.let { uris.add(it.toString()) } }
        if (uris.size > 32) { status.text = "一次最多分享 32 个文件。"; return }
        val importingId = shareId
        submit(JSONObject().put("op", "content_import").put("request_id", importingId)
            .put("text", share.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString() ?: "")
            .put("mime_type", share.type ?: "").put("uris", JSONArray(uris.toList()))) {
            // A second SEND intent can arrive while the first import is running.
            // Its pending input must not be marked as already imported by this reply.
            if (shareId == importingId) {
                shareImported = true
                status.text = "分享内容已保存，请在任务页选择接收设备。"
            }
        }
    }

    private fun showSelection() {
        selection.text = "复制源：" + (selectedSource?.name ?: "未选择") + "\n目标目录：" + (selectedDestination?.name ?: "未选择")
    }
    private fun submit(request: JSONObject, done: (JSONObject) -> Unit) {
        val owner = service ?: return
        if (busy) { status.text = "上一项操作正在进行。"; return }
        busy = true
        selector.isEnabled = false
        status.text = "正在处理…"
        owner.submit(request) { response -> runOnUiThread {
            busy = false
            selector.isEnabled = true
            if (isFinishing || isDestroyed) return@runOnUiThread
            if (response.optBoolean("ok")) done(response.optJSONObject("result") ?: JSONObject())
            else status.text = response.optString("message", "操作失败。")
            if (refreshPending) { refreshPending = false; refresh() }
            drainPendingInputs()
        } }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == 300 && resultCode == RESULT_OK && data?.data != null) {
            try {
                val flags = data.flags and (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
                contentResolver.takePersistableUriPermission(data.data!!, flags)
                pendingGrant = JSONObject().put("op", "storage_grant").put("uri", data.data.toString()).put("flags", flags)
                drainPendingInputs()
            } catch (_: SecurityException) { status.text = "系统目录授权未能保留，请重新选择。" }
        }
    }
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent); setIntent(intent)
        if (intent.action in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) {
            pendingShare = intent; shareImported = false; shareId = newId(); drainPendingInputs()
        }
    }
    override fun onSaveInstanceState(state: Bundle) {
        state.putString("pending_grant", pendingGrant?.toString())
        state.putBoolean("share_imported", shareImported); state.putString("share_id", shareId)
        super.onSaveInstanceState(state)
    }
    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }
    override fun onStop() {
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false; service = null
        super.onStop()
    }
    private fun target(profile: JSONObject) = JSONObject().put("member", JSONObject().put("endpoint", profile.getString("endpoint"))
        .put("member", profile.getString("member")).put("incarnation", profile.getString("incarnation")))
    private fun newId() = UUID.randomUUID().toString().replace("-", "")
    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
    private fun section(parent: LinearLayout) = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; parent.addView(this) }
    private fun text(parent: LinearLayout, value: String = "", size: Float = 16f) = TextView(this).apply {
        text = value; textSize = size; setPadding(0, dp(6), 0, dp(6)); parent.addView(this)
    }
    private fun button(parent: LinearLayout, value: String, action: () -> Unit) = Button(this).apply {
        text = value; minHeight = dp(44); setOnClickListener { action() }
        parent.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
    }
}
