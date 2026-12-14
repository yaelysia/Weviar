package org.weviar.android

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.graphics.Typeface
import android.os.Build
import android.os.Bundle
import android.os.IBinder
import android.os.PersistableBundle
import android.provider.Settings
import android.text.TextUtils
import android.text.format.Formatter
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date
import java.util.Locale

/** A2 admission and runtime page. UI and debug commands use the same service/core. */
class MainActivity : Activity() {
    private var service: CoreService? = null
    private var bound = false
    private var currentCode = ""
    private lateinit var nodeState: TextView
    private lateinit var memberState: TextView
    private lateinit var code: TextView
    private lateinit var expiry: TextView
    private lateinit var permissions: TextView
    private lateinit var devices: TextView
    private lateinit var metrics: TextView
    private lateinit var errors: TextView
    private lateinit var start: Button
    private lateinit var stop: Button
    private lateinit var continuous: Button
    private var backgroundHelp: Button? = null
    private lateinit var requestJoin: Button
    private lateinit var cancelJoin: Button
    private lateinit var copyJoin: Button
    private lateinit var refresh: Button
    private val observer: (JSONObject) -> Unit = { render(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
        }
        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            nodeState.text = "连接服务已停止，重新打开页面可恢复。"
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(24), dp(20), dp(32))
        }
        fun text(value: String = "", size: Float = 16f, identifier: Int = View.NO_ID): TextView = TextView(this).apply {
            id = identifier; text = value; textSize = size; setPadding(0, dp(8), 0, dp(8))
            content.addView(this)
        }
        fun button(label: String, identifier: Int, action: () -> Unit): Button = Button(this).apply {
            id = identifier; text = label; minHeight = dp(48); setOnClickListener { action() }
            content.addView(this, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        }
        text("织域", 26f)
        nodeState = text("正在读取节点状态…", identifier = R.id.node_status)
        memberState = text(identifier = R.id.member_status)
        start = button("连接节点", R.id.node_start) { send("start") }
        continuous = button("开启持续连接", R.id.continuous_start) {
            try {
                CoreService.enableContinuous(this)
                val prefs = getPreferences(Context.MODE_PRIVATE)
                if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                    && !prefs.getBoolean("notification_requested", false)) {
                    prefs.edit().putBoolean("notification_requested", true).apply()
                    requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
                }
            } catch (error: Exception) { errors.text = error.message ?: "无法开启持续连接。" }
        }
        if (Build.BRAND.equals("HONOR", ignoreCase = true)) {
            backgroundHelp = button("熄屏后连不上？", View.NO_ID) {
                AlertDialog.Builder(this)
                    .setTitle("检查荣耀后台设置")
                    .setMessage("在系统设置中搜索「应用启动管理」，找到织域，关闭自动管理，允许后台活动。按需开启自启动。后台运行可能增加耗电。\n\n若清理任务时停止了织域，请重新打开应用。可在最近任务中锁定织域，避免误清理。")
                    .setPositiveButton("打开系统设置") { _, _ -> startActivity(Intent(Settings.ACTION_SETTINGS)) }
                    .setNegativeButton("关闭", null)
                    .show()
            }.apply { visibility = View.GONE }
        }
        stop = button("停止连接", R.id.node_stop) { send("stop") }
        text("加入织域", 20f)
        text("生成申请码，在已加入织域的设备面板中接纳此手机。申请码有效期为 10 分钟。")
        requestJoin = button("生成申请码", R.id.join_request) { send("request_join") }
        code = text(identifier = R.id.join_code).apply {
            typeface = Typeface.MONOSPACE; maxLines = 3; ellipsize = TextUtils.TruncateAt.END
        }
        expiry = text(size = 14f)
        copyJoin = button("复制完整申请码", R.id.join_copy) {
            if (currentCode.isNotEmpty()) {
                val clip = ClipData.newPlainText("织域入域申请码", currentCode)
                if (Build.VERSION.SDK_INT >= 33) clip.description.extras = PersistableBundle().apply {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                }
                getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
                Toast.makeText(this, "申请码已复制", Toast.LENGTH_SHORT).show()
            }
        }
        cancelJoin = button("取消申请", R.id.join_cancel) { send("cancel_join_request") }
        refresh = button("刷新成员状态", R.id.member_refresh) { send("refresh_membership") }
        devices = text(size = 14f)
        button("打开手机控制", View.NO_ID) { startActivity(Intent(this, ComputerUseActivity::class.java)) }
        text("本机状态", 20f)
        metrics = text(identifier = R.id.device_status)
        text("运行权限", 20f)
        permissions = text(identifier = R.id.permission_status)
        button("通知设置", R.id.notification_settings) {
            startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName))
        }
        text("关闭页面后，只有已开启的持续连接会继续运行。系统仍可能限制后台网络；离线会保留成员身份。", 14f)
        errors = text(size = 14f)
        AndroidNavigation.setContent(this, "device", ScrollView(this).apply {
            isFillViewport = true
            addView(content)
        })
    }

    private fun send(op: String) {
        val owner = service ?: return
        errors.text = ""
        owner.submit(JSONObject().put("op", op)) { result ->
            runOnUiThread {
                if (!isFinishing && !isDestroyed && !result.optBoolean("ok")) errors.text = result.optString("message", "操作失败。")
            }
        }
    }

    private fun render(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        val runtime = state.optJSONObject("android_runtime") ?: JSONObject()
        val admission = state.optJSONObject("admission") ?: JSONObject()
        val platform = state.optJSONObject("platform_status") ?: JSONObject()
        val network = platform.optJSONObject("network")
        val running = state.optBoolean("running")
        val working = !runtime.isNull("busy") && runtime.optString("busy").isNotEmpty()
        val member = admission.optString("state")
        val foreground = runtime.optBoolean("foreground")
        val stopping = runtime.optString("phase") == "stopping"
        val networkLabel = when {
            network == null -> "网络状态读取中"
            !network.optBoolean("available") -> "等待默认网络"
            network.isNull("validated") -> "网络可用，互联网状态读取中"
            network.optBoolean("validated") -> "网络可用"
            else -> "网络可用，互联网尚未验证"
        }
        nodeState.text = "${if (stopping) "正在停止连接…" else if (running) "节点运行中" else if (runtime.optString("phase") == "starting") "节点启动中" else "节点已停止"} · $networkLabel\n" +
            if (foreground) "持续连接已开启" else "仅在页面打开期间保持连接"
        memberState.text = when (member) {
            "never_joined" -> "本机尚未加入织域。"
            "pending" -> "等待现有成员接纳。"
            "active" -> "本机已加入织域。"
            "retired" -> "本机成员已退役，原身份不再接受业务访问。"
            else -> "正在读取成员身份…"
        }
        start.isEnabled = service != null && !running && !working && !stopping
        stop.isEnabled = service != null && (running || foreground) && !stopping
        continuous.isEnabled = service != null && !foreground && !stopping
        continuous.text = if (foreground) "持续连接已开启" else "开启持续连接"
        backgroundHelp?.visibility = if (foreground && !stopping) View.VISIBLE else View.GONE
        requestJoin.isEnabled = running && !working && !stopping && member in setOf("never_joined", "pending")
        requestJoin.text = if (member == "pending") "重新生成申请码（旧码失效）" else "生成申请码"
        cancelJoin.isEnabled = running && !working && !stopping && member == "pending"
        refresh.isEnabled = running && !working && !stopping
        currentCode = if (member == "pending") admission.optString("code") else ""
        code.text = currentCode
        code.visibility = if (currentCode.isEmpty()) View.GONE else View.VISIBLE
        copyJoin.isEnabled = currentCode.isNotEmpty()
        expiry.text = when {
            currentCode.isNotEmpty() -> "有效期至 ${time(admission.optLong("expires_at_ms"))}"
            admission.optString("request_state") == "expired" -> "申请码已过期，可以重新生成。"
            member == "retired" -> "此阶段不提供退役成员重新入域入口。"
            else -> ""
        }
        val roster = state.optJSONArray("members")
        devices.text = if (roster != null && roster.length() > 0) {
            "已登记成员（名册）：\n" + (0 until roster.length()).joinToString("\n") { index ->
                roster.optJSONObject(index)?.optString("name", "未命名设备") ?: "未命名设备"
            }
        } else ""
        val granted = state.optJSONObject("permissions") ?: JSONObject()
        permissions.text = "通知：${if (granted.optBoolean("notifications_enabled")) "已开启" else "已关闭（持续连接仍可启动）"}\n" +
            "连接通知频道：${if (granted.isNull("connection_channel_enabled")) "尚未创建" else if (granted.optBoolean("connection_channel_enabled")) "已开启" else "已关闭"}\n" +
            "电池策略：${if (granted.optBoolean("battery_optimization_exempt")) "已获系统电池优化豁免" else "遵循系统电池优化"}"
        metrics.text = describeDevice(platform)
        errors.text = if (runtime.isNull("last_error")) "" else runtime.optString("last_error")
    }

    private fun describeDevice(value: JSONObject): String {
        val device = value.optJSONObject("device") ?: return "正在采集…"
        val resources = value.optJSONObject("resources") ?: JSONObject()
        val memory = resources.optJSONObject("memory")
        val disk = resources.optJSONArray("disks")?.optJSONObject(0)
        val battery = value.optJSONObject("battery")
        val screen = value.optJSONObject("screen")
        fun space(section: JSONObject?) = if (section?.optBoolean("supported") == true) {
            "${Formatter.formatFileSize(this, section.optLong("available"))} 可用 / ${Formatter.formatFileSize(this, section.optLong("total"))} 总量"
        } else "暂不可用"
        fun flag(section: JSONObject?, key: String, yes: String, no: String) = when {
            section == null || section.isNull(key) -> "未知"
            section.optBoolean(key) -> yes
            else -> no
        }
        val percent = if (battery == null || battery.isNull("percent")) "未知" else String.format(Locale.getDefault(), "%.0f%%", battery.optDouble("percent"))
        return "${device.optString("manufacturer")} ${device.optString("model")}\n" +
            "Android ${device.optString("os_version", "未知")} · API ${if (device.isNull("api_level")) "未知" else device.optInt("api_level")}\n" +
            "电池：$percent · ${flag(battery, "charging", "充电中", "未充电")}\n" +
            "内存：${space(memory)}\n内部数据分区：${space(disk)}\n" +
            "屏幕：${flag(screen, "interactive", "亮屏", "未亮屏")} · ${flag(screen, "locked", "已锁定", "未锁定")}\n" +
            "采样时间：${time(value.optLong("sampled_at_ms"))}"
    }

    private fun time(millis: Long): String = if (millis > 0) DateFormat.getTimeInstance().format(Date(millis)) else "未知"
    private fun dp(value: Int): Int = (value * resources.displayMetrics.density).toInt()

    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }
    override fun onResume() {
        super.onResume()
        try { CoreService.restoreContinuous(this) }
        catch (error: Exception) { errors.text = error.message ?: "无法恢复持续连接。" }
        service?.submit(JSONObject().put("op", "status")) {}
    }
    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        service?.submit(JSONObject().put("op", "status")) {}
    }
    override fun onStop() {
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false; service = null
        super.onStop()
    }
}
