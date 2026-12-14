package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject

class SettingsActivity : Activity() {
    private var service: CoreService? = null
    private var bound = false
    private lateinit var status: TextView
    private lateinit var permissions: LinearLayout
    private lateinit var roots: LinearLayout
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service; service?.observe(observer)
            service?.submit(JSONObject().put("op", "status")) {}
        }
        override fun onServiceDisconnected(name: ComponentName) { service = null; status.text = "节点服务已停止。" }
    }
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val body = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(20), dp(18), dp(20), dp(24)) }
        text(body, "设置", 24f)
        status = text(body, "读取系统授权与本地开放状态…", 14f)
        text(body, "系统授权", 20f); permissions = section(body)
        button(body, "打开无障碍设置") { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
        button(body, "通知设置") { startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName)) }
        button(body, "电池优化设置") { startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }
        text(body, "连接模式", 20f)
        button(body, "开启持续连接") { runCatching { CoreService.enableContinuous(this) }.onFailure { status.text = it.message ?: "无法开启持续连接。" } }
        button(body, "停止连接") {
            service?.submit(JSONObject().put("op", "stop")) {
                if (!it.optBoolean("ok")) runOnUiThread { status.text = it.optString("message", "停止请求失败。") }
            }
        }
        text(body, "手机控制", 20f)
        button(body, "打开手机控制") { startActivity(Intent(this, ComputerUseActivity::class.java)) }
        text(body, "存储授权根", 20f); roots = section(body)
        button(body, "管理存储目录") { startActivity(Intent(this, StorageActivity::class.java)) }
        AndroidNavigation.setContent(this, "settings", ScrollView(this).apply { isFillViewport = true; addView(body) })
    }
    private fun render(value: JSONObject) {
        if (isFinishing || isDestroyed) return
        val runtime = value.optJSONObject("android_runtime") ?: JSONObject()
        val member = value.optJSONObject("admission")?.optString("state") ?: value.optString("membership", "unknown")
        val mode = when (runtime.optString("phase")) {
            "running" -> if (runtime.optBoolean("foreground")) "持续连接" else "仅页面打开时连接"
            "starting" -> "正在启动"
            "stopping" -> "正在停止"
            "stopped" -> "已停止"
            "error" -> "连接失败"
            else -> "读取中"
        }
        status.text = "成员状态：${when (member) { "active" -> "已加入织域"; "pending" -> "等待接纳"; "retired" -> "已退役"; else -> "未加入" }} · 连接：$mode"
        permissions.removeAllViews()
        val p = value.optJSONObject("permissions") ?: JSONObject()
        val c = value.optJSONObject("computer_use") ?: JSONObject()
        val a = c.optJSONObject("availability") ?: JSONObject()
        line(permissions, "无障碍授权：${flag(a.optBoolean("granted"))}；服务连接：${flag(a.optBoolean("connected"))}")
        line(permissions, "手机控制开放：${flag(a.optBoolean("enabled"))}")
        line(permissions, "控制状态：${ComputerUse.availabilityLabel(a)}")
        line(permissions, "通知：${flag(p.optBoolean("notifications_enabled"))}；通知频道：${if (p.isNull("connection_channel_enabled")) "未创建" else flag(p.optBoolean("connection_channel_enabled"))}")
        line(permissions, "电池优化豁免：${flag(p.optBoolean("battery_optimization_exempt"))}")
        line(permissions, "屏幕：${if (a.optBoolean("locked")) "已锁定" else if (a.optBoolean("interactive")) "交互中" else "未交互"}")
        roots.removeAllViews()
        val grants = value.optJSONObject("storage")?.optJSONArray("roots") ?: JSONArray()
        if (grants.length() == 0) line(roots, "尚未开放存储目录。")
        for (i in 0 until grants.length()) {
            val root = grants.optJSONObject(i) ?: continue
            line(roots, "${root.optString("name", "未命名目录")} · ${if (!root.optBoolean("granted")) "系统授权已撤回" else if (root.optBoolean("enabled")) "已开放" else "已暂停"}")
        }
    }
    private fun flag(value: Boolean) = if (value) "已开启" else "未开启"
    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
    private fun section(parent: LinearLayout) = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; parent.addView(this) }
    private fun text(parent: LinearLayout, value: String, size: Float = 16f) = TextView(this).apply { text = value; textSize = size; setPadding(0, dp(7), 0, dp(7)); parent.addView(this) }
    private fun line(parent: LinearLayout, value: String) = text(parent, value, 14f)
    private fun button(parent: LinearLayout, value: String, action: () -> Unit) = android.widget.Button(this).apply {
        text = value; isAllCaps = false; minHeight = dp(44); setOnClickListener { action() }
        parent.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
    }
    override fun onStart() { super.onStart(); bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE) }
    override fun onStop() { service?.removeObserver(observer); if (bound) unbindService(connection); bound = false; service = null; super.onStop() }
}
