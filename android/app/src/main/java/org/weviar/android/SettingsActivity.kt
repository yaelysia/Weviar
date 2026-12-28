package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.net.Uri
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject

/** Local permissions and presentation preferences; the Service still owns the node. */
class SettingsActivity : Activity() {
    private var service: CoreService? = null
    private var bound = false
    private var latest = JSONObject()
    private lateinit var ui: UiKit
    private lateinit var summary: TextView
    private lateinit var error: TextView
    private lateinit var continuous: UiRow
    private lateinit var connectionAction: UiRow
    private lateinit var diagnostics: UiRow
    private var updateReport: ((ConnectionReport) -> Unit)? = null
    private lateinit var notifications: UiRow
    private lateinit var battery: UiRow
    private lateinit var accessibility: UiRow
    private lateinit var control: UiRow
    private lateinit var directories: UiRow
    private lateinit var updates: UpdatePanel
    private lateinit var appearance: UiRow
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            refresh()
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            render(JSONObject(latest.toString()).put("running", false)
                .put("android_runtime", JSONObject().put("phase", "stopped")))
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(savedInstanceState)
        ui = UiKit(this)
        val screen = ui.screen("设置", "本机与权限", onRefresh = { refresh() })
        val body = screen.body
        val context = ui.card()
        val identity = ui.row().apply { gravity = android.view.Gravity.CENTER_VERTICAL }
        identity.addView(ui.icon("phone", ui.colors.accent, 28), LinearLayout.LayoutParams(ui.dp(40), ui.dp(44)))
        val identityText = ui.column()
        identityText.addView(ui.text("本机 · Android", 17f, bold = true))
        summary = ui.text("读取连接状态…", 13f, ui.colors.secondary).apply { setPadding(0, ui.dp(5), 0, 0) }
        identityText.addView(summary)
        identity.addView(identityText, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        context.addView(identity)
        body.addView(context)
        error = ui.text("", 14f, ui.colors.danger).apply {
            visibility = View.GONE
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            setPadding(0, ui.dp(12), 0, 0)
        }
        body.addView(error)

        body.addView(ui.sectionTitle("连接"))
        val connectionCard = ui.card(0)
        continuous = ui.actionRow("持续连接", "读取后台连接状态…", "activity", "读取中") {
            val runtime = latest.optJSONObject("android_runtime") ?: JSONObject()
            if (runtime.optBoolean("continuous_requested") || runtime.optBoolean("foreground")) confirmStop()
            else enableContinuous()
        }
        connectionCard.addView(continuous.view)
        connectionCard.addView(ui.divider())
        connectionAction = ui.actionRow("连接节点", "启动本机节点服务", "activity") { toggleConnection() }
        connectionCard.addView(connectionAction.view)
        connectionCard.addView(ui.divider())
        diagnostics = ui.actionRow("连接诊断", "查看本机网络和同步状态", "refresh") { showDiagnostics() }
        connectionCard.addView(diagnostics.view)
        connectionCard.addView(ui.divider())
        connectionCard.addView(ui.actionRow("后台连接帮助", "通知、电池优化与系统限制", "info") { showBackgroundHelp() }.view)
        body.addView(connectionCard)

        body.addView(ui.sectionTitle("系统授权"))
        val permissions = ui.card(0)
        notifications = ui.actionRow("通知", "读取连接通知频道…", "bell", "读取中") { openNotificationSettings() }
        permissions.addView(notifications.view)
        permissions.addView(ui.divider())
        battery = ui.actionRow("电池优化", "读取系统设置…", "battery") {
            openSettings(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        }
        permissions.addView(battery.view)
        permissions.addView(ui.divider())
        accessibility = ui.actionRow("无障碍授权", "读取系统服务状态…", "shield", "读取中") {
            openSettings(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
        }
        permissions.addView(accessibility.view)
        body.addView(permissions)

        body.addView(ui.sectionTitle("织域开放"))
        val sharing = ui.card(0)
        control = ui.actionRow("手机控制", "读取开放状态…", "phone") {
            startActivity(Intent(this, ComputerUseActivity::class.java))
        }
        sharing.addView(control.view)
        sharing.addView(ui.divider())
        directories = ui.actionRow("开放目录", "读取目录授权…", "folder") {
            startActivity(Intent(this, StorageActivity::class.java).putExtra("storage_tab", "grants"))
        }
        sharing.addView(directories.view)
        body.addView(sharing)

        body.addView(ui.sectionTitle("外观与版本"))
        val app = ui.card(0)
        appearance = ui.actionRow("明暗主题", themeLabel(UiKit.themeMode(this)), "palette") { showAppearance() }
        app.addView(appearance.view)
        app.addView(ui.divider())
        updates = UpdatePanel(this, ui) { service }
        app.addView(updates.row)
        app.addView(ui.divider())
        app.addView(ui.actionRow("关于织域", versionLabel(), "info") { showAbout() }.view)
        body.addView(app)
        AndroidNavigation.setContent(this, "settings", screen.root)
        render(latest)
    }

    private fun render(value: JSONObject) {
        AndroidNavigation.unread(this, ExchangeRepository.unread(value))
        if (isFinishing || isDestroyed || !::summary.isInitialized) return
        latest = value
        val runtime = value.optJSONObject("android_runtime") ?: JSONObject()
        val phase = runtime.optString("phase")
        val mode = connectionLabel(runtime)
        val member = value.optJSONObject("admission")?.optString("state")
            ?.takeIf { it.isNotBlank() } ?: value.optString("membership")
        val membership = when (member) {
            "active" -> "已加入织域"
            "pending" -> "等待接纳"
            "retired" -> "已退役"
            "never_joined" -> "未加入织域"
            else -> "读取成员状态…"
        }
        summary.text = "$membership · $mode"
        val report = ConnectionReport.from(value)
        diagnostics.subtitle.text = report.hint
        updateReport?.invoke(report)
        val requested = runtime.optBoolean("continuous_requested")
        continuous.subtitle.text = when {
            requested && phase == "running" && runtime.optBoolean("foreground") -> "后台连接已开启"
            requested && phase == "starting" -> "正在启动后台连接"
            requested -> "持续连接已请求 · $mode"
            phase == "running" -> "仅页面打开时连接"
            phase == "stopped" -> "开启后可在后台保持连接"
            else -> mode
        }
        continuous.value.text = when {
            phase == "starting" -> "启动中"
            phase == "stopping" -> "停止中"
            requested && runtime.optBoolean("foreground") -> "已开启"
            requested -> "已请求"
            else -> "未开启"
        }
        continuous.value.setTextColor(if (requested && phase == "running") ui.colors.good else ui.colors.secondary)
        val changing = phase == "starting" || phase == "stopping"
        val connected = phase == "running" && value.optBoolean("running", true)
        connectionAction.title.text = when {
            phase == "stopping" -> "正在停止连接"
            phase == "starting" -> "正在启动连接"
            connected -> "停止连接"
            else -> "连接节点"
        }
        connectionAction.subtitle.text = when {
            phase == "stopping" -> "正在结束当前工作，成员身份和本机记录会保留"
            phase == "starting" -> "节点服务正在启动"
            connected -> "保留成员身份与本机记录"
            else -> "重新启动本机节点服务"
        }
        setEnabled(continuous, service != null && !changing)
        setEnabled(connectionAction, service != null && !changing)

        val p = value.optJSONObject("permissions") ?: PlatformStatus.permissions(this)
        val c = ComputerUse.status(this)
        val granted = p.optBoolean("notifications_granted")
        val enabled = p.optBoolean("notifications_enabled")
        notifications.value.text = if (!granted) "未授权" else if (enabled) "已开启" else "已关闭"
        notifications.value.setTextColor(if (granted && enabled) ui.colors.good else ui.colors.warning)
        notifications.subtitle.text = if (!granted || !enabled) "点按允许新消息、附件和传输结果提醒" else
            listOf("连接" to "connection", "消息" to "message", "传输" to "transfer", "中控" to "assistant").joinToString(" · ") { (label, key) ->
                label + if (p.optBoolean("${key}_channel_enabled")) "开" else "关"
            }
        battery.subtitle.text = if (p.optBoolean("battery_optimization_exempt")) "已获系统豁免" else "遵循系统电池优化"
        accessibility.value.text = if (c.optBoolean("granted")) "已授权" else "未授权"
        accessibility.value.setTextColor(if (c.optBoolean("granted")) ui.colors.good else ui.colors.warning)
        accessibility.subtitle.text = when {
            !c.optBoolean("granted") -> "在系统中启用「织域手机控制」"
            c.optBoolean("connected") -> "无障碍服务已连接"
            else -> "已授权，等待无障碍服务连接"
        }
        control.subtitle.text = when {
            !c.optBoolean("enabled") -> "已暂停 · 需主动开启"
            !c.optBoolean("available") -> "已开放 · ${ComputerUse.availabilityLabel(c)}"
            member != "active" -> "已开放 · 等待有效织域成员身份"
            !connected -> "已开放 · 等待节点连接"
            value.optJSONObject("computer_use")?.optJSONObject("session")?.optBoolean("active") == true -> "控制会话进行中"
            else -> "已开放 · 可建立控制会话"
        }
        val grants = value.optJSONObject("storage")?.optJSONArray("roots")
        directories.subtitle.text = if (grants == null) "读取目录授权…" else rootsLabel(grants)
        appearance.subtitle.text = themeLabel(UiKit.themeMode(this))
    }

    private fun rootsLabel(roots: JSONArray): String {
        var open = 0
        var paused = 0
        var withdrawn = 0
        for (index in 0 until roots.length()) {
            val root = roots.optJSONObject(index) ?: continue
            when {
                !root.optBoolean("granted") -> withdrawn++
                root.optBoolean("enabled") -> open++
                else -> paused++
            }
        }
        if (roots.length() == 0) return "尚未开放目录 · 添加系统授权"
        return buildList {
            add("$open 个目录正在开放")
            if (paused > 0) add("$paused 个已暂停")
            if (withdrawn > 0) add("$withdrawn 个授权已撤回")
        }.joinToString(" · ")
    }

    private fun connectionLabel(runtime: JSONObject): String = when (runtime.optString("phase")) {
        "running" -> if (runtime.optBoolean("foreground")) "持续连接" else "仅页面打开时连接"
        "starting" -> "正在启动"
        "stopping" -> "正在停止"
        "stopped" -> "连接已停止"
        "error" -> "连接失败"
        else -> "读取连接状态…"
    }

    private fun setEnabled(row: UiRow, enabled: Boolean) {
        row.view.isEnabled = enabled
        row.view.alpha = if (enabled) 1f else 0.5f
    }

    private fun toggleConnection() {
        val runtime = latest.optJSONObject("android_runtime") ?: JSONObject()
        if (runtime.optString("phase") in setOf("starting", "stopping")) return
        if (runtime.optString("phase") == "running" && latest.optBoolean("running", true)) confirmStop()
        else submit("start")
    }

    private fun confirmStop() {
        ui.confirm("停止连接？", "节点连接和手机控制会停止，成员身份、开放目录与本机记录会保留。", "停止连接", danger = true) {
            submit("stop")
        }
    }

    private fun enableContinuous() {
        clearError()
        runCatching { CoreService.enableContinuous(this) }
            .onFailure { showError(it.message ?: "无法开启持续连接。") }
    }

    private fun submit(operation: String) {
        val active = service ?: return showError("节点服务尚未连接，请稍后重试。")
        clearError()
        active.submit(JSONObject().put("op", operation)) { response ->
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                if (!response.optBoolean("ok")) showError(response.optString("message", "操作未完成，请重试。"))
            }
        }
    }

    private fun refresh() { if (service != null) submit("status") }

    private fun openSettings(intent: Intent) {
        runCatching { startActivity(intent) }.onFailure { showError("系统未能打开此设置，请从应用信息中查看。") }
    }

    private fun openNotificationSettings() = openSettings(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
        .putExtra(Settings.EXTRA_APP_PACKAGE, packageName))

    private fun showDiagnostics() {
        val content = ui.column()
        val hint = ui.text("", 15f, bold = true)
        val details = ui.text("", 14f, ui.colors.secondary).apply { setTextIsSelectable(true) }
        val result = ui.text("", 13f, ui.colors.secondary).apply {
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        var pending = false
        val retry = ui.button("重新检查网络", primary = true) {
            val owner = service ?: return@button
            if (pending) return@button
            pending = true
            result.text = "正在检查网络…"
            updateReport?.invoke(ConnectionReport.from(latest))
            owner.submit(JSONObject().put("op", "network_changed")) { reply ->
                runOnUiThread {
                    if (isDestroyed || isFinishing) return@runOnUiThread
                    pending = false
                    result.text = if (reply.optBoolean("ok") && reply.optJSONObject("result")?.optBoolean("submitted") == true)
                        "已请求重新检查连接。成员同步结果可能稍后更新。"
                    else "未能提交网络重检，请确认连接和网络状态。"
                    updateReport?.invoke(ConnectionReport.from(latest))
                }
            }
        }
        val version = versionLabel()
        updateReport = { report ->
            hint.text = report.hint
            details.text = version + "\n" + report.summary
            retry.isEnabled = !pending && service != null && report.canRecheck
        }
        updateReport?.invoke(ConnectionReport.from(latest))
        content.addView(hint)
        content.addView(ui.spacer())
        content.addView(details)
        content.addView(ui.spacer())
        content.addView(retry)
        content.addView(result)
        content.addView(ui.button("刷新本机状态") { refresh() })
        ui.sheet("连接诊断", content).setOnDismissListener { updateReport = null }
        refresh()
    }

    private fun showBackgroundHelp() {
        val content = ui.column()
        content.addView(ui.text("开启持续连接后，可从通知查看运行状态。荣耀手机可在「应用启动管理」允许织域后台活动。升级后若系统阻止自动启动，打开一次织域即可恢复之前开启的持续连接。", 15f, ui.colors.secondary))
        content.addView(ui.spacer())
        content.addView(ui.button("电池优化设置") { openSettings(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) })
        content.addView(ui.spacer(8))
        content.addView(ui.button("通知设置") { openNotificationSettings() })
        content.addView(ui.spacer(8))
        content.addView(ui.button("应用信息") { openSettings(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:$packageName"))) })
        ui.sheet("后台连接帮助", content)
    }

    private fun showAppearance() {
        val content = ui.column()
        var dialog: android.app.Dialog? = null
        val current = UiKit.themeMode(this)
        listOf("system" to "跟随系统", "light" to "浅色模式", "dark" to "深色模式").forEachIndexed { index, (mode, title) ->
            if (index > 0) content.addView(ui.divider())
            content.addView(ui.actionRow(title, if (mode == "system") "随 Android 的外观设置切换" else null,
                "palette", if (mode == current) "已选" else null) {
                dialog?.dismiss()
                if (mode != current) UiKit.setThemeMode(this, mode)
            }.view)
        }
        dialog = ui.sheet("明暗主题", content)
    }

    private fun themeLabel(mode: String) = when (mode) {
        "light" -> "浅色模式"
        "dark" -> "深色模式"
        else -> "跟随系统"
    }

    private fun versionLabel(): String = runCatching {
        @Suppress("DEPRECATION")
        val info = packageManager.getPackageInfo(packageName, 0)
        "Android ${info.versionName ?: "未知版本"} · ${info.longVersionCode}"
    }.getOrDefault("Android · 版本暂不可用")

    private fun showAbout() {
        val content = ui.column()
        content.addView(ui.text("织域 · Weviar", 22f, bold = true))
        content.addView(ui.spacer(8))
        content.addView(ui.text(versionLabel(), 15f, ui.colors.secondary))
        content.addView(ui.spacer())
        content.addView(ui.text("连接你的设备，使用文件与手机能力。", 15f, ui.colors.secondary))
        ui.sheet("关于织域", content)
    }

    private fun clearError() { error.text = ""; error.visibility = View.GONE }
    private fun showError(message: String) { error.text = message; error.visibility = View.VISIBLE }

    override fun onStart() {
        super.onStart()
        updates.attach()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        if (::ui.isInitialized) {
            // System settings may have changed while this Activity was stopped.
            render(JSONObject(latest.toString()).put("permissions", PlatformStatus.permissions(this)))
            service?.let { refresh() }
        }
    }

    override fun onStop() {
        updates.detach()
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false
        service = null
        super.onStop()
    }
}
