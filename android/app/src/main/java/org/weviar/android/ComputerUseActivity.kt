package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.res.ColorStateList
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.Switch
import android.widget.TextView
import org.json.JSONObject
import java.util.Date

/** The local takeover action remains independent of queued network requests. */
class ComputerUseActivity : Activity() {
    private var owner: CoreService? = null
    private var bound = false
    private var rendering = false
    private var latest = JSONObject()
    private lateinit var ui: UiKit
    private lateinit var status: TextView
    private lateinit var statusCaption: TextView
    private lateinit var sharing: Switch
    private lateinit var stop: Button
    private lateinit var error: TextView
    private lateinit var permission: UiRow
    private lateinit var screenState: UiRow
    private lateinit var serviceState: UiRow
    private lateinit var sessionState: UiRow
    private lateinit var availability: UiRow
    private lateinit var connectionState: UiRow
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            owner = (binder as CoreService.LocalBinder).service
            owner?.observe(observer, watchControl = true)
            refresh()
        }

        override fun onServiceDisconnected(name: ComponentName) {
            owner = null
            render(JSONObject(latest.toString()).put("running", false)
                .put("android_runtime", JSONObject().put("phase", "stopped"))
                .put("computer_use", JSONObject()))
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(savedInstanceState)
        ui = UiKit(this)
        val page = ui.screen("手机控制", "观察与输入权限", onRefresh = { refresh() }, onBack = { finish() })
        val body = page.body
        val hero = ui.card(20).apply { gravity = Gravity.CENTER_HORIZONTAL }
        hero.addView(ui.icon("phone", ui.colors.accent, 36), LinearLayout.LayoutParams(ui.dp(52), ui.dp(52)))
        hero.addView(ui.spacer(8))
        status = ui.text("读取手机控制状态…", 22f, bold = true).apply {
            gravity = Gravity.CENTER
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        hero.addView(status)
        hero.addView(ui.spacer(8))
        statusCaption = ui.text("已加入织域的设备和 Agent 可在开放后观察界面和输入。", 14f, ui.colors.secondary).apply { gravity = Gravity.CENTER }
        hero.addView(statusCaption)
        hero.addView(ui.spacer(16))
        stop = ui.button("立即停止并暂停开放", danger = true) { stopLocally() }
        hero.addView(stop, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        body.addView(hero)
        error = ui.text("", 14f, ui.colors.danger).apply {
            visibility = View.GONE
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            setPadding(0, ui.dp(12), 0, 0)
        }
        body.addView(error)

        body.addView(ui.sectionTitle("权限与开放"))
        val permissionCard = ui.card(0)
        permission = ui.actionRow("系统无障碍授权", "读取授权状态…", "shield", "读取中") { openAccessibilitySettings() }
        permissionCard.addView(permission.view)
        permissionCard.addView(ui.divider())
        val toggle = ui.column(16)
        sharing = Switch(this).apply {
            text = "开放手机控制"
            textSize = 16f
            setTextColor(ui.colors.text)
            minHeight = ui.dp(56)
            switchPadding = ui.dp(16)
            thumbTintList = ColorStateList(
                arrayOf(intArrayOf(android.R.attr.state_checked), intArrayOf()),
                intArrayOf(ui.colors.accent, ui.colors.muted))
            trackTintList = ColorStateList(
                arrayOf(intArrayOf(android.R.attr.state_checked), intArrayOf()),
                intArrayOf(ui.colors.soft, ui.colors.line))
            setOnCheckedChangeListener { _, enabled ->
                if (!rendering) setSharing(enabled)
            }
        }
        toggle.addView(sharing, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        toggle.addView(ui.text("系统授权与织域开放分别管理。仅开放后才允许织域控制。", 13f, ui.colors.secondary))
        permissionCard.addView(toggle)
        body.addView(permissionCard)

        body.addView(ui.sectionTitle("当前状态"))
        val details = ui.card(0)
        screenState = ui.actionRow("屏幕", "读取屏幕状态…", "phone")
        details.addView(screenState.view)
        details.addView(ui.divider())
        serviceState = ui.actionRow("无障碍服务", "读取连接状态…", "shield")
        details.addView(serviceState.view)
        details.addView(ui.divider())
        sessionState = ui.actionRow("控制会话", "读取会话状态…", "activity")
        details.addView(sessionState.view)
        details.addView(ui.divider())
        availability = ui.actionRow("控制状态", "读取可用条件…", "info")
        details.addView(availability.view)
        details.addView(ui.divider())
        connectionState = ui.actionRow("节点连接", "读取连接模式…", "globe")
        details.addView(connectionState.view)
        body.addView(details)
        body.addView(ui.spacer(16))
        body.addView(ui.text("开启手机控制会使用持续连接。同一时刻只允许一个输入会话；锁屏、权限撤回或节点重启会结束会话，解锁后需要重新建立。", 14f, ui.colors.secondary))
        body.addView(ui.spacer(10))
        body.addView(ui.text("也可通过连接通知中的「停止手机控制」立即暂停开放。", 13f, ui.colors.secondary))
        AndroidNavigation.setDetailContent(this, page.root)
        render(latest)
    }

    private fun render(snapshot: JSONObject) {
        if (!::status.isInitialized || isFinishing || isDestroyed) return
        latest = snapshot
        // Read the local switch and system permission directly, including immediately after takeover.
        val state = ComputerUse.status(this)
        val runtime = snapshot.optJSONObject("android_runtime") ?: JSONObject()
        val member = snapshot.optJSONObject("admission")?.optString("state")
            ?.takeIf { it.isNotBlank() } ?: snapshot.optString("membership")
        val phase = runtime.optString("phase")
        val running = phase == "running" && snapshot.optBoolean("running", true)
        val enabled = state.optBoolean("enabled")
        val granted = state.optBoolean("granted")
        val connected = state.optBoolean("connected")
        val session = snapshot.optJSONObject("computer_use")?.optJSONObject("session")
        val active = session?.optBoolean("active") == true && running && member == "active" && state.optBoolean("available")
        val busy = session?.optBoolean("busy") == true
        val available = enabled && running && member == "active" && state.optBoolean("available")
        status.text = when {
            !enabled -> "手机控制已暂停"
            !granted -> "需要无障碍授权"
            member == "retired" -> "本机已退役"
            member == "pending" || member == "never_joined" -> "等待加入织域"
            member.isBlank() || phase.isBlank() -> "读取节点状态…"
            !running -> "等待节点连接"
            !connected -> "等待系统服务连接"
            state.optBoolean("locked") -> "手机已锁定"
            !state.optBoolean("interactive") -> "屏幕已关闭"
            active -> "控制会话进行中"
            available -> "已开放，等待控制会话"
            else -> "手机控制暂不可用"
        }
        statusCaption.text = when {
            !enabled -> "开启后，已加入织域的设备和 Agent 可观察界面并输入。"
            !granted -> "在系统设置中启用「织域手机控制」，再返回此页。"
            member == "retired" -> "本机成员身份已退役，当前不能建立控制会话。"
            member == "pending" -> "入域申请等待接纳。加入后即可使用已开放的能力。"
            member == "never_joined" -> "请在设备页加入织域，然后使用手机控制。"
            !running -> "开放偏好已保留；节点连接恢复后才能建立会话。"
            !state.optBoolean("available") -> ComputerUse.availabilityLabel(state)
            active -> "同一时刻只允许一个输入会话。你随时可以在本机停止。"
            else -> "已加入织域的设备和 Agent 可以请求建立控制会话。"
        }
        stop.isEnabled = enabled || active || busy
        stop.alpha = if (stop.isEnabled) 1f else 0.5f
        rendering = true
        sharing.isChecked = enabled
        rendering = false
        permission.value.text = if (granted) "已授权" else "未授权"
        permission.value.setTextColor(if (granted) ui.colors.good else ui.colors.warning)
        permission.subtitle.text = when {
            !granted -> "在系统中启用「织域手机控制」"
            connected -> "系统授权已生效，服务已连接"
            else -> "已授权，等待系统重新绑定服务。长时间未连接时请检查系统限制。"
        }
        screenState.subtitle.text = "${if (state.optBoolean("interactive")) "亮屏" else "屏幕已关闭"} · ${if (state.optBoolean("locked")) "已锁定" else "未锁定"}"
        serviceState.subtitle.text = if (connected) "服务已连接" else if (granted) "已授权，等待系统连接" else "尚未获得系统授权"
        sessionState.subtitle.text = when {
            active -> sessionDescription(session!!, snapshot) + if (busy) " · 正在执行操作" else ""
            busy -> "已暂停 · 等待当前系统操作结束"
            session == null && running -> "等待会话状态"
            else -> "无控制会话"
        }
        availability.subtitle.text = when {
            !enabled -> "已暂停开放"
            !state.optBoolean("available") -> ComputerUse.availabilityLabel(state)
            member == "retired" -> "成员身份已退役"
            member != "active" -> "等待有效织域成员身份"
            !running -> "等待节点连接"
            available -> "可建立控制会话"
            else -> "当前不可用"
        }
        availability.subtitle.setTextColor(if (available) ui.colors.good else ui.colors.secondary)
        connectionState.subtitle.text = when (phase) {
            "running" -> if (runtime.optBoolean("foreground")) "持续连接" else "仅页面打开时连接"
            "starting" -> "节点正在启动"
            "stopping" -> "正在停止连接"
            "stopped" -> "连接已停止"
            "error" -> "连接失败"
            else -> "读取连接模式…"
        }
    }

    private fun sessionDescription(session: JSONObject, snapshot: JSONObject): String {
        val ref = session.optJSONObject("owner")
        val members = snapshot.optJSONArray("members")
        var name: String? = null
        val identityFields = listOf("endpoint", "member", "incarnation")
        if (ref != null && members != null && identityFields.all { ref.optString(it).isNotBlank() }) {
            for (index in 0 until members.length()) {
                val member = members.optJSONObject(index) ?: continue
                if (identityFields.all { member.optString(it) == ref.optString(it) }) {
                    name = member.optString("name").takeIf { it.isNotBlank() }
                    break
                }
            }
        }
        val opened = session.optLong("opened_at_ms")
        val started = if (opened > 0L) " · ${android.text.format.DateFormat.getTimeFormat(this).format(Date(opened))} 开始" else ""
        return "${name ?: "已授权成员"}正在控制$started"
    }

    private fun setSharing(enabled: Boolean) {
        clearError()
        try {
            if (enabled) CoreService.enableContinuous(this)
            ComputerUse.setEnabled(this, enabled)
            render(owner?.snapshot() ?: latest)
        } catch (failure: Exception) {
            render(owner?.snapshot() ?: latest)
            showError(failure.message ?: "无法更改手机控制开放状态。")
        }
    }

    private fun stopLocally() {
        clearError()
        try {
            ComputerUse.stopLocally(this)
            render(owner?.snapshot() ?: latest)
        } catch (failure: Exception) {
            render(owner?.snapshot() ?: latest)
            showError(failure.message ?: "停止操作未完成，请重试。")
        }
    }

    private fun openAccessibilitySettings() {
        runCatching { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
            .onFailure { showError("系统未能打开无障碍设置，请从系统设置中进入。") }
    }

    private fun refresh() {
        val service = owner ?: return
        clearError()
        service.submit(JSONObject().put("op", "status")) { response ->
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                if (!response.optBoolean("ok")) showError(response.optString("message", "状态刷新未完成。"))
            }
        }
    }

    private fun clearError() { error.text = ""; error.visibility = View.GONE }
    private fun showError(message: String) { error.text = message; error.visibility = View.VISIBLE }

    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        render(owner?.snapshot() ?: latest)
        refresh()
    }

    override fun onStop() {
        owner?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false
        owner = null
        super.onStop()
    }
}
