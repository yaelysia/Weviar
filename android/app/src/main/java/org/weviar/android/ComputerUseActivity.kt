package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Bundle
import android.os.IBinder
import android.provider.Settings
import android.view.WindowInsets
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Switch
import android.widget.TextView
import org.json.JSONObject

/** A4's local permission and takeover page; the complete product navigation belongs to A5. */
class ComputerUseActivity : Activity() {
    private var owner: CoreService? = null
    private var bound = false
    private var rendering = false
    private lateinit var status: TextView
    private lateinit var sharing: Switch
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            owner = (binder as CoreService.LocalBinder).service
            owner?.observe(observer)
        }
        override fun onServiceDisconnected(name: ComponentName) { owner = null; render(JSONObject()) }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val column = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(16), dp(20), dp(24))
        }
        fun text(value: String, size: Float = 16f) = TextView(this).apply {
            text = value; textSize = size; setPadding(0, dp(8), 0, dp(8)); column.addView(this)
        }
        fun button(value: String, action: () -> Unit) = Button(this).apply {
            text = value; minHeight = dp(48); setOnClickListener { action() }; column.addView(this)
        }
        text("手机控制", 24f)
        text("已加入织域的设备和 Agent 可在开放后观察界面、操作元素及发送手势。输入同时只允许一个控制会话。")
        status = text("")
        button("打开系统无障碍设置") { startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }
        text("在系统设置中启用“织域手机控制”，再开启下面的织域开放。系统授权和织域开放分别管理。", 14f)
        sharing = Switch(this).apply {
            text = "开放手机控制"
            minHeight = dp(48)
            setOnCheckedChangeListener { _, enabled ->
                if (!rendering) {
                    try {
                        if (enabled) CoreService.enableContinuous(this@ComputerUseActivity)
                        ComputerUse.setEnabled(this@ComputerUseActivity, enabled)
                        render(owner?.snapshot() ?: JSONObject())
                    } catch (error: Exception) {
                        status.text = error.message ?: "无法开启手机控制。"
                    }
                }
            }
            column.addView(this)
        }
        button("立即停止并暂停开放") {
            ComputerUse.stopLocally(this)
            render(owner?.snapshot() ?: JSONObject())
        }
        text("开启后会使用持续连接。锁屏、权限撤回或节点重启会结束控制会话；解锁后需要重新建立会话。", 14f)
        text("通知中的“停止手机控制”、此页面和系统无障碍按钮都可停止控制。无障碍按钮是否显示取决于系统配置。", 14f)
        button("返回织域") { finish() }
        setContentView(ScrollView(this).apply {
            addView(column)
            setOnApplyWindowInsetsListener { view, insets ->
                val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                view.setPadding(bars.left, bars.top, bars.right, bars.bottom); insets
            }
        })
    }

    private fun render(snapshot: JSONObject) {
        if (!::status.isInitialized) return
        val available = ComputerUse.status(this)
        val session = snapshot.optJSONObject("computer_use")?.optJSONObject("session")
        val details = buildList {
            add("系统无障碍：" + if (available.optBoolean("granted")) "已授权" else "未授权")
            add("织域开放：" + if (available.optBoolean("enabled")) "已开启" else "已暂停")
            add("当前状态：" + ComputerUse.availabilityLabel(available))
            add("控制会话：" + if (session?.optBoolean("active") == true) "进行中" else "无")
            if (session?.optBoolean("busy") == true) add("正在等待当前系统操作回调")
        }
        status.text = details.joinToString("\n")
        if (::sharing.isInitialized) {
            rendering = true
            sharing.isChecked = available.optBoolean("enabled")
            rendering = false
        }
    }
    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()
    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }
    override fun onResume() { super.onResume(); render(owner?.snapshot() ?: JSONObject()) }
    override fun onStop() {
        owner?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false; owner = null
        super.onStop()
    }
}
