package org.weviar.android

import android.app.Activity
import android.app.Dialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.res.ColorStateList
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.text.TextUtils
import android.text.format.Formatter
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** The browser keeps ObjectRefs intact; a copy still belongs to its actual executor. */
class StorageActivity : Activity() {
    private data class Place(val target: JSONObject?, val objectRef: JSONObject, val name: String, val directory: Boolean) {
        fun saved() = JSONObject().put("target", target ?: JSONObject.NULL).put("object", objectRef)
            .put("name", name).put("directory", directory)
    }
    private data class Parent(val reference: JSONObject?, val label: String, val capabilities: JSONObject?)

    private lateinit var ui: UiKit
    private lateinit var status: TextView
    private lateinit var browseBody: LinearLayout
    private lateinit var grantsBody: LinearLayout
    private lateinit var browser: LinearLayout
    private lateinit var roots: LinearLayout
    private lateinit var devicePicker: LinearLayout
    private lateinit var deviceName: TextView
    private lateinit var breadcrumb: TextView
    private lateinit var upButton: View
    private lateinit var currentDestination: Button
    private lateinit var entryCount: TextView
    private lateinit var loadMore: Button
    private lateinit var browseTab: Button
    private lateinit var grantsTab: Button
    private lateinit var transferSummary: TextView
    private lateinit var dock: LinearLayout
    private lateinit var sourceSummary: TextView
    private lateinit var destinationSummary: TextView
    private lateinit var copyButton: Button
    private lateinit var shareNotice: LinearLayout
    private var service: CoreService? = null
    private var bound = false
    private var visible = false
    private var busy = false
    private var selectedTab = "browse"
    private var localEndpoint = ""
    private var localName = "本机"
    private var memberOptions = emptyList<JSONObject>()
    private var currentTarget: JSONObject? = null
    private var requestedEndpoint: String? = null
    private var unavailableEndpoint: String? = null
    private var currentReference: JSONObject? = null
    private var currentLabel = ""
    private var currentCapabilities: JSONObject? = null
    private val parents = mutableListOf<Parent>()
    private var selectedSource: Place? = null
    private var selectedDestination: Place? = null
    private var browseGeneration = 0
    private var displayedLocation = ""
    private var nextPage: String? = null
    private var shownEntries = 0
    private var refreshPending = false
    private var rootSignature = ""
    private var lastRoots = JSONArray()
    private var pendingShare: Intent? = null
    private var pendingGrant: JSONObject? = null
    private var shareImported = false
    private var shareId = newId()
    private var pendingCopyId: String? = null
    private var backCallback: OnBackInvokedCallback? = null
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            if (!busy) refresh()
            drainPendingInputs()
        }
        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            status.text = "节点服务已停止，当前选择仍保留。"
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(savedInstanceState)
        ui = UiKit(this)
        restore(savedInstanceState)
        if (!shareImported && intent.action in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) pendingShare = intent
        if (savedInstanceState == null) applyNavigationIntent(intent)
        val screen = ui.screen("存储", "设备文件与开放目录", onRefresh = { refresh() })
        val body = screen.body
        val transfers = ui.actionRow("传输记录", "查看文件复制与进度", "clock", action = { openTransfers() })
        transferSummary = transfers.subtitle
        body.addView(ui.card(0).apply { addView(transfers.view) })
        body.addView(ui.row().apply {
            setPadding(0, ui.dp(16), 0, ui.dp(12))
            browseTab = ui.button("浏览与复制") { selectTab("browse") }
            grantsTab = ui.button("开放目录") { selectTab("grants") }
            addView(browseTab, weighted().apply { marginEnd = ui.dp(8) })
            addView(grantsTab, weighted())
        })
        status = ui.text("正在连接本机节点…", 13f, ui.colors.secondary).apply {
            setPadding(0, 0, 0, ui.dp(12))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        body.addView(status)
        shareNotice = ui.card().apply {
            visibility = if (shareImported) View.VISIBLE else View.GONE
            addView(ui.text("分享内容已保存", 16f, bold = true))
            addView(ui.text("到任务页选择接收设备。", 13f, ui.colors.secondary))
            addView(ui.button("打开任务页") { startActivity(Intent(this@StorageActivity, TasksActivity::class.java)) })
        }
        body.addView(shareNotice)
        browseBody = ui.column()
        grantsBody = ui.column()
        body.addView(browseBody)
        body.addView(grantsBody)
        buildBrowser()
        buildGrants()
        buildDock()
        if (resources.configuration.screenHeightDp < 500 || resources.configuration.fontScale >= 1.6f) {
            // In short windows or with very large text the selection must scroll, rather than cover the browser.
            screen.body.addView(dock, LinearLayout.LayoutParams(-1, -2))
        } else screen.root.addView(dock, LinearLayout.LayoutParams(-1, -2))
        AndroidNavigation.setContent(this, "storage", screen.root)
        selectTab(selectedTab)
        showSelection()
        updateLocation()
        if (Build.VERSION.SDK_INT >= 33) {
            backCallback = OnBackInvokedCallback { navigateBack() }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, backCallback!!)
        }
    }

    private fun buildBrowser() {
        val pickerRow = ui.actionRow("本机", "浏览设备", "device", action = { chooseDevice() })
        deviceName = pickerRow.title
        devicePicker = pickerRow.view
        browseBody.addView(ui.card(0).apply { addView(devicePicker) })
        browseBody.addView(ui.row().apply {
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, ui.dp(8), 0, ui.dp(4))
            upButton = ui.iconButton("back", "返回上一级目录") { navigateUp() }
            addView(upButton)
            breadcrumb = ui.text("可访问目录", 14f, ui.colors.secondary).apply {
                maxLines = 2
                ellipsize = TextUtils.TruncateAt.START
                setPadding(ui.dp(4), ui.dp(8), 0, ui.dp(8))
            }
            addView(breadcrumb, weighted())
        })
        currentDestination = ui.button("选当前目录为复制目标") {
            if (!ready()) return@button
            val reference = currentReference ?: return@button
            if (!canDestination(currentCapabilities)) return@button
            selectedDestination = Place(copy(currentTarget), copy(reference)!!, currentLabel, true)
            showSelection()
            status.text = "已选择目标目录。"
        }
        browseBody.addView(currentDestination)
        browseBody.addView(ui.row().apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(ui.sectionTitle("文件与目录"), weighted())
            entryCount = ui.text("", 13f, ui.colors.muted)
            addView(entryCount, LinearLayout.LayoutParams(-2, -2))
        })
        browser = ui.card(0)
        browseBody.addView(browser)
        loadMore = ui.button("加载更多") { nextPage?.let { refresh(it) } }.apply { visibility = View.GONE }
        browseBody.addView(loadMore)
        browseBody.addView(ui.text("点按文件夹进入，通过右侧菜单选择复制源或目标。", 13f, ui.colors.muted).apply {
            setPadding(0, ui.dp(12), 0, ui.dp(8))
        })
    }

    private fun buildGrants() {
        grantsBody.addView(ui.button("添加系统目录", primary = true) {
            if (!ready()) return@button
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION), 300)
        })
        grantsBody.addView(ui.sectionTitle("本机授权目录"))
        roots = ui.card(0)
        grantsBody.addView(roots)
        grantsBody.addView(ui.text("系统授权与织域开放分别管理。暂停开放会保留系统授权，旧引用和在途传输会失效。", 13f, ui.colors.secondary).apply {
            setPadding(0, ui.dp(12), 0, ui.dp(8))
        })
    }

    private fun buildDock() {
        dock = ui.column().apply { setPadding(ui.dp(20), ui.dp(10), ui.dp(20), ui.dp(12)); setBackgroundColor(ui.colors.surface) }
        fun selectionRow(label: String, onClear: () -> Unit): TextView {
            val row = ui.row().apply { gravity = Gravity.CENTER_VERTICAL }
            val value = ui.text("", 13f, ui.colors.secondary).apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.MIDDLE }
            row.addView(ui.text(label, 13f, ui.colors.muted), LinearLayout.LayoutParams(ui.dp(42), -2))
            row.addView(value, weighted())
            row.addView(ui.iconButton("close", "清除$label", onClear))
            dock.addView(row)
            return value
        }
        sourceSummary = selectionRow("来源") { selectedSource = null; showSelection() }
        destinationSummary = selectionRow("目标") { selectedDestination = null; showSelection() }
        copyButton = ui.button("确认复制", primary = true) { reviewCopy() }
        dock.addView(copyButton, LinearLayout.LayoutParams(-1, -2))
    }

    private fun selectTab(tab: String) {
        selectedTab = if (tab == "grants") "grants" else "browse"
        browseBody.visibility = if (selectedTab == "browse") View.VISIBLE else View.GONE
        grantsBody.visibility = if (selectedTab == "grants") View.VISIBLE else View.GONE
        for ((button, value) in listOf(browseTab to "browse", grantsTab to "grants")) {
            val selected = value == selectedTab
            button.isSelected = selected
            button.backgroundTintList = ColorStateList.valueOf(if (selected) ui.colors.accent else ui.colors.soft)
            button.setTextColor(if (selected) ui.colors.onAccent else ui.colors.secondary)
        }
        showSelection()
    }

    private fun render(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        val profile = state.optJSONObject("profile")
        localEndpoint = profile?.optString("endpoint").orEmpty()
        localName = profile?.optString("name")?.takeIf { it.isNotBlank() }?.let { "本机 · $it" } ?: "本机"
        val roster = state.optJSONArray("members") ?: JSONArray()
        memberOptions = (0 until roster.length()).mapNotNull { roster.optJSONObject(it) }
            .filter { it.optString("endpoint") != localEndpoint && !it.isNull("native_access") }
        val selected = currentTarget?.optJSONObject("member")
        if (selected != null && memberOptions.none { sameMember(it, selected) }) {
            // Never silently replace an ObjectRef's member incarnation with the new roster.
            currentTarget = null
            resetLocation()
            unavailableEndpoint = selected.optString("endpoint")
            showUnavailableDevice()
            refreshPending = false
        }
        requestedEndpoint?.let { endpoint ->
            val chosen = memberOptions.firstOrNull { it.optString("endpoint") == endpoint }
            if (endpoint == localEndpoint || chosen != null) {
                currentTarget = chosen?.let { target(it) }
                unavailableEndpoint = null
                resetLocation()
                selectedTab = "browse"
                selectTab(selectedTab)
                requestedEndpoint = null
                refreshPending = true
            } else if (profile != null && state.has("members")) {
                requestedEndpoint = null
                currentTarget = null
                resetLocation()
                unavailableEndpoint = endpoint
                showUnavailableDevice()
            }
        }
        updateLocation()
        val storage = state.optJSONObject("storage") ?: JSONObject()
        val grants = storage.optJSONArray("roots") ?: JSONArray()
        if (grants.toString() != rootSignature) {
            rootSignature = grants.toString()
            lastRoots = JSONArray(rootSignature)
            renderRoots()
        }
        val tasks = storage.optJSONArray("tasks") ?: JSONArray()
        val followUp = (0 until tasks.length()).mapNotNull { tasks.optJSONObject(it) }
            .count { transferPhase(it) !in setOf("complete", "cancelled") }
        transferSummary.text = when {
            followUp > 0 -> "$followUp 项待跟进 · ${tasks.length()} 项记录"
            tasks.length() > 0 -> "${tasks.length()} 项记录 · 查看执行结果"
            else -> "查看文件复制与进度"
        }
        val submitted = pendingCopyId
        if (submitted != null && (0 until tasks.length()).any { tasks.optJSONObject(it)?.optString("request_id") == submitted }) {
            selectedSource = null
            selectedDestination = null
            pendingCopyId = null
            showSelection()
        }
        if (refreshPending && !busy) { refreshPending = false; refresh() }
    }

    private fun renderRoots() {
        roots.removeAllViews()
        if (lastRoots.length() == 0) { empty(roots, "还没有可用目录", "添加系统目录后，可在这里管理开放范围。"); return }
        for (index in 0 until lastRoots.length()) {
            val root = lastRoots.optJSONObject(index) ?: continue
            if (root.optJSONObject("object") == null) continue
            if (roots.childCount > 0) addDivider(roots)
            val granted = root.optBoolean("granted")
            val enabled = root.optBoolean("enabled")
            val system = root.optBoolean("system_directory")
            val value = if (!granted) "已撤回" else if (enabled) "开放中" else "已暂停"
            roots.addView(ui.actionRow(root.optString("name", "未命名目录"),
                if (system) if (granted) "系统授权已保留" else "请重新授权系统目录" else "织域管理的本机目录",
                "folder", value, action = { rootActions(root) }).view)
        }
    }

    private fun rootActions(root: JSONObject) {
        if (!ready()) return
        val reference = root.optJSONObject("object") ?: return
        val granted = root.optBoolean("granted")
        val enabled = root.optBoolean("enabled")
        val system = root.optBoolean("system_directory")
        val body = ui.column()
        body.addView(ui.text(if (!granted) "系统授权已撤回，请重新添加该目录。" else if (enabled) "该目录正在向织域开放。" else "系统授权仍保留，织域访问已暂停。", 14f, ui.colors.secondary))
        lateinit var dialog: Dialog
        if (granted) body.addView(ui.button(if (enabled) "暂停开放" else "恢复开放", danger = enabled) {
            dialog.dismiss()
            val change = {
                submit(JSONObject().put("op", "storage_enabled").put("root", reference.getString("root")).put("enabled", !enabled)) {
                    invalidateSelection(reference.getString("root"))
                    status.text = "目录开放设置已更新。"
                    refresh()
                }
            }
            if (enabled) ui.confirm("暂停开放此目录？", "系统授权会保留，旧引用和在途传输会失效。", "暂停开放", danger = true, onConfirm = change)
            else change()
        })
        if (system && granted) body.addView(ui.button("移除系统目录授权", danger = true) {
            dialog.dismiss()
            ui.confirm("移除系统目录授权？", "如需再次使用此目录，需要重新通过系统选择器授权。", "移除授权", danger = true) {
                submit(JSONObject().put("op", "storage_revoke").put("root", reference.getString("root"))) {
                    invalidateSelection(reference.getString("root"))
                    status.text = "系统目录授权已移除。"
                    refresh()
                }
            }
        })
        dialog = ui.sheet(root.optString("name", "目录开放"), body)
    }

    private fun invalidateSelection(rootId: String) {
        fun affected(place: Place?) = place?.target == null && place?.objectRef?.optString("root") == rootId
        if (affected(selectedSource)) selectedSource = null
        if (affected(selectedDestination)) selectedDestination = null
        if (currentTarget == null && currentReference?.optString("root") == rootId) resetLocation()
        showSelection()
    }

    private fun chooseDevice() {
        if (!ready()) return
        val body = ui.column()
        lateinit var dialog: Dialog
        fun option(name: String, subtitle: String, profile: JSONObject?) {
            val chosen = profile?.let { target(it) }
            val selected = chosen?.toString() == currentTarget?.toString()
            body.addView(ui.actionRow(name, subtitle, if (profile == null) "phone" else "device",
                if (selected) "当前" else null, action = {
                    dialog.dismiss()
                    currentTarget = chosen
                    unavailableEndpoint = null
                    resetLocation()
                    refresh()
                }).view)
        }
        option(localName, "本机开放的目录", null)
        for (member in memberOptions) option(member.optString("name", "未命名设备"), "已登记 · 支持原生访问", member)
        if (memberOptions.isEmpty()) body.addView(ui.text("加入织域后，这里会显示支持原生存储访问的成员。", 13f, ui.colors.muted))
        dialog = ui.sheet("选择浏览设备", body)
    }

    private fun resetLocation() {
        currentReference = null
        currentLabel = ""
        currentCapabilities = null
        parents.clear()
        browseGeneration++
        nextPage = null
        if (::breadcrumb.isInitialized) updateLocation()
    }

    private fun updateLocation() {
        deviceName.text = if (unavailableEndpoint != null) "所选设备暂不可访问" else deviceLabel(currentTarget)
        breadcrumb.text = if (unavailableEndpoint != null) "请选择浏览设备" else (parents.map { it.label } + currentLabel)
            .filter { it.isNotEmpty() }.joinToString("  ›  ").ifBlank { "可访问目录" }
        breadcrumb.contentDescription = "当前目录：${breadcrumb.text}"
        upButton.visibility = if (currentReference == null || unavailableEndpoint != null) View.GONE else View.VISIBLE
        currentDestination.visibility = if (currentReference == null || unavailableEndpoint != null) View.GONE else View.VISIBLE
        currentDestination.isEnabled = !busy && canDestination(currentCapabilities)
        currentDestination.text = if (canDestination(currentCapabilities)) "选当前目录为复制目标" else "当前目录不支持复制写入"
    }

    private fun refresh(after: String? = null) {
        if (service == null) return
        if (unavailableEndpoint != null) { showUnavailableDevice(); return }
        if (busy) { if (after == null) refreshPending = true; return }
        refreshPending = false
        val generation = browseGeneration
        val location = currentTarget.toString() + "|" + currentReference.toString()
        if (displayedLocation != location) {
            browser.removeAllViews()
            empty(browser, "正在读取目录…", "")
            shownEntries = 0
            entryCount.text = ""
            loadMore.visibility = View.GONE
        }
        val operation = if (currentReference == null) JSONObject().put("method", "storage.roots")
            else JSONObject().put("method", "storage.list").put("reference", currentReference).put("limit", 100)
                .also { if (after != null) it.put("after", after) }
        query(operation, onFailure = {
            if (generation == browseGeneration && displayedLocation != location) {
                browser.removeAllViews()
                empty(browser, "暂时无法读取目录", "当前选择已保留，可以通过右上角刷新重试。")
            }
        }) { result ->
            if (generation != browseGeneration) return@query
            if (after == null || displayedLocation != location) { browser.removeAllViews(); shownEntries = 0 }
            displayedLocation = location
            val entries = result.optJSONArray("entries") ?: result.optJSONArray("roots") ?: JSONArray()
            for (index in 0 until entries.length()) {
                val entry = entries.optJSONObject(index) ?: continue
                if (entry.optJSONObject("object") == null) continue
                if (currentReference == null && (entry.has("granted") && !entry.optBoolean("granted") || entry.has("enabled") && !entry.optBoolean("enabled"))) continue
                if (shownEntries > 0) addDivider(browser) else browser.removeAllViews()
                addEntry(entry)
                shownEntries++
            }
            if (shownEntries == 0) empty(browser, if (currentReference == null) "还没有可访问目录" else "这个目录是空的",
                if (currentReference == null && currentTarget == null) "到「开放目录」添加或恢复一个目录。" else "")
            nextPage = result.optString("next").takeIf { !result.isNull("next") && it.isNotBlank() }
            loadMore.visibility = if (nextPage == null) View.GONE else View.VISIBLE
            entryCount.text = "$shownEntries 项${if (nextPage != null) " · 还有更多" else ""}"
            status.text = "已读取${deviceLabel(currentTarget)}的目录。"
            updateLocation()
        }
    }

    private fun addEntry(entry: JSONObject) {
        val name = entry.optString("name", "未命名")
        val directory = entry.optBoolean("directory")
        val details = if (directory) "文件夹" else if (!entry.isNull("size")) Formatter.formatFileSize(this, entry.optLong("size")) else "文件 · 大小未知"
        val line = ui.row().apply { gravity = Gravity.CENTER_VERTICAL; minimumHeight = ui.dp(72) }
        val main = ui.actionRow(name, details, if (directory) "folder" else fileIcon(entry), action = {
            if (!ready()) return@actionRow
            if (directory) enterDirectory(entry) else entryActions(entry)
        }).view
        line.addView(main, weighted())
        line.addView(ui.iconButton("more", "$name 的操作") { entryActions(entry) })
        browser.addView(line)
    }

    private fun enterDirectory(entry: JSONObject) {
        if (!ready()) return
        val capabilities = entry.optJSONObject("capabilities")
        if (capabilities?.has("list") == true && !capabilities.optBoolean("list")) {
            status.text = "此目录当前不允许浏览。"
            return
        }
        parents.add(Parent(copy(currentReference), currentLabel, copy(currentCapabilities)))
        currentReference = copy(entry.getJSONObject("object"))
        currentLabel = entry.optString("name", "未命名目录")
        currentCapabilities = copy(capabilities)
        browseGeneration++
        updateLocation()
        refresh()
    }

    private fun entryActions(entry: JSONObject) {
        if (!ready()) return
        val reference = entry.optJSONObject("object") ?: return
        val name = entry.optString("name", "未命名")
        val directory = entry.optBoolean("directory")
        val capabilities = entry.optJSONObject("capabilities")
        val body = ui.column()
        body.addView(ui.text("${deviceLabel(currentTarget)} · ${if (directory) "文件夹" else "文件"}", 14f, ui.colors.secondary))
        if (!entry.isNull("size")) body.addView(ui.text(Formatter.formatFileSize(this, entry.optLong("size")), 14f, ui.colors.secondary))
        lateinit var dialog: Dialog
        if (directory) body.addView(ui.button("打开文件夹") { dialog.dismiss(); enterDirectory(entry) })
        body.addView(ui.button("选为复制源", primary = true) {
            selectedSource = Place(copy(currentTarget), copy(reference)!!, name, directory)
            dialog.dismiss()
            showSelection()
            status.text = "已选择来源，切换设备或目录后选择复制目标。"
        }.apply { isEnabled = capabilities?.let { !it.has("copy_source") || it.optBoolean("copy_source") } ?: true })
        if (directory) body.addView(ui.button("选为复制目标") {
            selectedDestination = Place(copy(currentTarget), copy(reference)!!, name, true)
            dialog.dismiss()
            showSelection()
            status.text = "已选择目标目录。"
        }.apply { isEnabled = canDestination(capabilities) })
        if (directory && !canDestination(capabilities)) body.addView(ui.text("此目录没有复制写入能力。", 13f, ui.colors.muted))
        dialog = ui.sheet(name, body)
    }

    private fun navigateUp() {
        val previous = if (parents.isNotEmpty()) parents.removeAt(parents.lastIndex) else Parent(null, "", null)
        currentReference = previous.reference
        currentLabel = previous.label
        currentCapabilities = previous.capabilities
        browseGeneration++
        updateLocation()
        refresh()
    }

    private fun navigateBack() {
        if (selectedTab == "browse" && currentReference != null) navigateUp() else finish()
    }

    @Deprecated("Compatibility with Android 12 and earlier")
    override fun onBackPressed() { navigateBack() }

    private fun query(operation: JSONObject, onFailure: () -> Unit = {}, done: (JSONObject) -> Unit) {
        val remote = copy(currentTarget)
        val request = JSONObject().put("op", "storage_query").put("operation", operation)
        if (remote != null) request.put("target", remote)
        submit(request, onFailure = { onFailure() }) { result ->
            if (refreshPending) return@submit
            if (remote == null) done(result) else {
                val response = result.optJSONObject("response")
                val payload = response?.optJSONObject("result")
                if (response?.optString("status") == "ok" && payload != null) done(payload)
                else {
                    status.text = response?.optJSONObject("error")?.optString("message", "远端操作失败。") ?: "远端响应不完整。"
                    onFailure()
                }
            }
        }
    }

    private fun reviewCopy() {
        if (!ready()) return
        val source = selectedSource ?: return
        val destination = selectedDestination ?: return
        if (source.target == null && destination.target == null) {
            status.text = "请选择一个具有复制能力的桌面成员作为来源或目标。"
            return
        }
        val body = ui.column()
        body.addView(ui.text("复制源", 13f, ui.colors.muted))
        body.addView(ui.text(describe(source), 16f, bold = true))
        body.addView(ui.sectionTitle("目标目录"))
        body.addView(ui.text(describe(destination), 16f, bold = true))
        body.addView(ui.text("由支持复制能力的所选设备执行，现有文件会受到保护。提交后可在传输记录查看实际结果。", 14f, ui.colors.secondary).apply {
            setPadding(0, ui.dp(16), 0, ui.dp(12))
        })
        lateinit var dialog: Dialog
        body.addView(ui.button("开始复制", primary = true) { dialog.dismiss(); submitCopy(source, destination) })
        dialog = ui.sheet("确认复制", body)
    }

    private fun submitCopy(source: Place, destination: Place) {
        if (!ready()) return
        val executor = source.target ?: destination.target ?: return
        val endpoint = executor.getJSONObject("member").getString("endpoint")
        fun location(place: Place): JSONObject {
            val owner = place.objectRef.getJSONObject("owner").getString("endpoint")
            return JSONObject().put("source", if (owner == endpoint) "local" else "peer/$owner").put("object", place.objectRef)
        }
        val id = newId()
        val request = JSONObject().put("request_id", id).put("source", location(source))
            .put("destination", location(destination)).put("directory", source.directory)
        val candidates = listOfNotNull(source.target, destination.target).distinctBy { it.getJSONObject("member").toString() }
        pendingCopyId = id
        submit(JSONObject().put("op", "copy_submit").put("target", executor).put("request", request)
            .put("execution_candidates", JSONArray(candidates)), onFailure = {
                // A lost reply may already have a persistent request. Never offer a new automatic submission.
                val tasks = service?.snapshot()?.optJSONObject("storage")?.optJSONArray("tasks") ?: JSONArray()
                if ((0 until tasks.length()).any { tasks.optJSONObject(it)?.optString("request_id") == id }) {
                    selectedSource = null; selectedDestination = null; showSelection()
                    status.text = "复制结果尚未确认，请到传输记录查询原执行端。"
                    openTransfers()
                } else pendingCopyId = null
            }) {
            selectedSource = null; selectedDestination = null; showSelection()
            status.text = if (it.optString("state") == "accepted") "复制已受理，可在传输记录查看。"
                else "复制结果尚未确认，请查询原执行端。"
            openTransfers()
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

    /** Keep the existing external-share import and Tasks flow until the exchange design is settled. */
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
            if (shareId == importingId) {
                shareImported = true
                shareNotice.visibility = View.VISIBLE
                status.text = "分享内容已保存，请在任务页选择接收设备。"
            }
        }
    }

    private fun showSelection() {
        if (!::dock.isInitialized) return
        dock.visibility = if (selectedTab == "browse" && (selectedSource != null || selectedDestination != null)) View.VISIBLE else View.GONE
        sourceSummary.text = selectedSource?.let { describe(it) } ?: "尚未选择来源"
        destinationSummary.text = selectedDestination?.let { describe(it) } ?: "切换设备后选择目标目录"
        copyButton.isEnabled = !busy && selectedSource != null && selectedDestination != null
    }

    private fun submit(request: JSONObject, onFailure: () -> Unit = {}, done: (JSONObject) -> Unit) {
        val owner = service ?: run { status.text = "节点服务尚未连接。"; return }
        if (busy) { status.text = "正在处理上一项操作，请稍候。"; return }
        busy = true
        devicePicker.isEnabled = false
        loadMore.isEnabled = false
        showSelection()
        updateLocation()
        status.text = "正在处理…"
        owner.submit(request) { response -> runOnUiThread {
            busy = false
            if (isFinishing || isDestroyed) return@runOnUiThread
            devicePicker.isEnabled = true
            loadMore.isEnabled = true
            showSelection()
            updateLocation()
            if (response.optBoolean("ok")) done(response.optJSONObject("result") ?: JSONObject())
            else { status.text = response.optString("message", "操作失败。"); onFailure() }
            if (refreshPending) { refreshPending = false; refresh() }
            drainPendingInputs()
        } }
    }

    private fun ready(): Boolean {
        if (service == null) { status.text = "节点服务尚未连接。"; return false }
        if (busy) { status.text = "正在处理上一项操作，请稍候。"; return false }
        return true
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
        super.onNewIntent(intent)
        setIntent(intent)
        applyNavigationIntent(intent)
        selectTab(selectedTab)
        service?.snapshot()?.let { render(it) }
        if (intent.action in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) {
            pendingShare = intent; shareImported = false; shareId = newId()
            shareNotice.visibility = View.GONE
            drainPendingInputs()
        }
    }

    private fun applyNavigationIntent(intent: Intent) {
        if (intent.hasExtra("storage_tab")) selectedTab = if (intent.getStringExtra("storage_tab") == "grants") "grants" else "browse"
        requestedEndpoint = intent.getStringExtra("member_endpoint")?.takeIf { it.isNotBlank() }
        if (requestedEndpoint != null) unavailableEndpoint = null
    }

    private fun restore(state: Bundle?) {
        if (state == null) return
        fun json(key: String) = state.getString(key)?.let { runCatching { JSONObject(it) }.getOrNull() }
        pendingGrant = json("pending_grant")
        shareImported = state.getBoolean("share_imported")
        shareId = state.getString("share_id") ?: shareId
        pendingCopyId = state.getString("pending_copy_id")
        selectedTab = state.getString("storage_tab", "browse")
        currentTarget = json("target")
        requestedEndpoint = state.getString("requested_endpoint")
        unavailableEndpoint = state.getString("unavailable_endpoint")
        currentReference = json("reference")
        currentLabel = state.getString("label", "")
        currentCapabilities = json("capabilities")
        selectedSource = json("source")?.let { savedPlace(it) }
        selectedDestination = json("destination")?.let { savedPlace(it) }
        val savedParents = state.getString("parents")?.let { runCatching { JSONArray(it) }.getOrNull() } ?: JSONArray()
        for (index in 0 until savedParents.length()) {
            val value = savedParents.optJSONObject(index) ?: continue
            parents.add(Parent(value.optJSONObject("reference"), value.optString("label"), value.optJSONObject("capabilities")))
        }
    }

    override fun onSaveInstanceState(state: Bundle) {
        state.putString("pending_grant", pendingGrant?.toString())
        state.putBoolean("share_imported", shareImported)
        state.putString("share_id", shareId)
        state.putString("pending_copy_id", pendingCopyId)
        state.putString("storage_tab", selectedTab)
        state.putString("target", currentTarget?.toString())
        state.putString("requested_endpoint", requestedEndpoint)
        state.putString("unavailable_endpoint", unavailableEndpoint)
        state.putString("reference", currentReference?.toString())
        state.putString("label", currentLabel)
        state.putString("capabilities", currentCapabilities?.toString())
        state.putString("source", selectedSource?.saved()?.toString())
        state.putString("destination", selectedDestination?.saved()?.toString())
        state.putString("parents", JSONArray(parents.map { JSONObject().put("reference", it.reference ?: JSONObject.NULL)
            .put("label", it.label).put("capabilities", it.capabilities ?: JSONObject.NULL) }).toString())
        super.onSaveInstanceState(state)
    }

    override fun onStart() {
        super.onStart()
        visible = true
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }
    override fun onStop() {
        visible = false
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false; service = null
        super.onStop()
    }
    override fun onDestroy() {
        if (Build.VERSION.SDK_INT >= 33) backCallback?.let { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(it) }
        super.onDestroy()
    }

    private fun openTransfers() { if (visible) startActivity(Intent(this, TransfersActivity::class.java)) }
    private fun showUnavailableDevice() {
        status.text = "所选设备暂不支持原生存储访问，或已离开织域。请重新选择浏览设备。"
        browser.removeAllViews()
        empty(browser, "无法访问所选设备", "点击上方设备入口重新选择，当前复制选择仍保留。")
        entryCount.text = ""
        loadMore.visibility = View.GONE
        currentDestination.visibility = View.GONE
    }
    private fun deviceLabel(target: JSONObject?): String {
        if (target == null) return localName
        val ref = target.optJSONObject("member") ?: return "所选设备"
        return memberOptions.firstOrNull { sameMember(it, ref) }?.optString("name")?.takeIf { it.isNotBlank() }
            ?: "设备 ${ref.optString("endpoint").take(8)}"
    }
    private fun describe(place: Place) = "${deviceLabel(place.target)} · ${place.name}"
    private fun canDestination(capabilities: JSONObject?) = capabilities?.let { !it.has("copy_destination") || it.optBoolean("copy_destination") } ?: true
    private fun fileIcon(entry: JSONObject) = when {
        entry.optString("mime_type").startsWith("image/") -> "image"
        entry.optString("mime_type").startsWith("video/") -> "video"
        entry.optString("mime_type").startsWith("audio/") -> "music"
        else -> "file"
    }
    private fun savedPlace(value: JSONObject) = value.optJSONObject("object")?.let {
        Place(value.optJSONObject("target"), it, value.optString("name", "所选项目"), value.optBoolean("directory"))
    }
    private fun target(profile: JSONObject) = JSONObject().put("member", JSONObject().put("endpoint", profile.getString("endpoint"))
        .put("member", profile.getString("member")).put("incarnation", profile.getString("incarnation")))
    private fun sameMember(profile: JSONObject, reference: JSONObject) = listOf("endpoint", "member", "incarnation")
        .all { profile.optString(it).isNotEmpty() && profile.optString(it) == reference.optString(it) }
    private fun copy(value: JSONObject?) = value?.let { JSONObject(it.toString()) }
    private fun newId() = UUID.randomUUID().toString().replace("-", "")
    private fun weighted() = LinearLayout.LayoutParams(0, -2, 1f)
    private fun addDivider(parent: LinearLayout) { parent.addView(View(this).apply { setBackgroundColor(ui.colors.line) }, LinearLayout.LayoutParams(-1, ui.dp(1))) }
    private fun empty(parent: LinearLayout, title: String, detail: String) {
        parent.addView(ui.column(20).apply {
            addView(ui.text(title, 16f, ui.colors.secondary, bold = true))
            if (detail.isNotBlank()) addView(ui.text(detail, 13f, ui.colors.muted).apply { setPadding(0, ui.dp(6), 0, 0) })
        })
    }
}
