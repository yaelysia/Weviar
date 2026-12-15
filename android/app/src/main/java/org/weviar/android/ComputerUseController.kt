package org.weviar.android

import android.accessibilityservice.AccessibilityServiceInfo
import android.app.KeyguardManager
import android.content.Context
import android.os.PowerManager
import android.view.accessibility.AccessibilityManager
import org.json.JSONObject
import org.weviar.core.PlatformAndroidControl
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

/** System permission, local sharing preference and live availability are independent. */
internal object ComputerUse {
    private const val PREFERENCES = "computer-use"
    fun sharing(context: Context): Boolean =
        context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).getBoolean("enabled", false)

    fun status(context: Context): JSONObject {
        val enabled = sharing(context)
        val manager = context.getSystemService(AccessibilityManager::class.java)
        val bound = manager.getEnabledAccessibilityServiceList(AccessibilityServiceInfo.FEEDBACK_ALL_MASK).any {
            it.resolveInfo.serviceInfo.packageName == context.packageName &&
                it.resolveInfo.serviceInfo.name == ComputerUseService::class.java.name
        }
        val keyguard = context.getSystemService(KeyguardManager::class.java)
        val locked = keyguard.isKeyguardLocked || keyguard.isDeviceLocked
        val interactive = context.getSystemService(PowerManager::class.java).isInteractive
        val connected = ComputerUseService.instance != null
        // The enabled-service API may be empty while Android rebinds a replaced
        // package. The configured component is only a grant hint, never a session.
        val component = android.content.ComponentName(context, ComputerUseService::class.java)
        val configured = runCatching {
            android.provider.Settings.Secure.getString(context.contentResolver,
                android.provider.Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES)
                ?.split(':')?.any { android.content.ComponentName.unflattenFromString(it) == component }
        }.getOrNull()
        val granted = configured ?: (bound || connected)
        val reason = when {
            !granted -> "accessibility_not_granted"
            !enabled -> "sharing_disabled"
            locked -> "locked"
            !interactive -> "screen_off"
            !connected -> "accessibility_not_connected"
            else -> ""
        }
        return JSONObject().put("supported", true).put("granted", granted).put("enabled", enabled)
            .put("available", reason.isEmpty()).put("reason", reason).put("locked", locked)
            .put("interactive", interactive).put("connected", connected)
    }

    fun availabilityLabel(state: JSONObject): String = when (state.optString("reason")) {
        "accessibility_not_granted" -> "请先在系统设置中授权"
        "sharing_disabled" -> "尚未开放"
        "locked" -> "手机已锁定"
        "screen_off" -> "屏幕已关闭"
        "accessibility_not_connected" -> "等待无障碍服务连接"
        else -> if (state.optBoolean("available")) "可用" else "当前不可用"
    }

    fun setEnabled(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).edit().putBoolean("enabled", enabled).apply()
        changed()
    }

    /** A local stop also pauses sharing so a remote caller cannot immediately reopen. */
    fun stopLocally(context: Context) = setEnabled(context, false)

    fun changed() {
        ComputerUseService.instance?.stopPending()
        CoreService.instance?.computerUseChanged()
    }

    fun failure(code: String, message: String, execution: String = "not_started"): JSONObject =
        JSONObject().put("ok", false).put("error", JSONObject().put("code", code)
            .put("message", message).put("execution", execution))
}

/** Each registered bridge has the same lifetime and generation origin as its Rust dispatcher. */
internal class NativeAndroidControlBridge(context: Context) : PlatformAndroidControl {
    private val application = context.applicationContext
    private val generation = AtomicLong(0)

    override fun control(requestJson: String): String {
        var execute = false
        var service: ComputerUseService? = null
        var requestId = ""
        return try {
            val request = JSONObject(requestJson)
            val method = request.getJSONObject("operation").getString("method")
            if (method == "status") return JSONObject().put("ok", true)
                .put("result", ComputerUse.status(application)).toString()
            execute = method == "execute"
            val expected = if (execute) request.getLong("control_generation") else generation.get()
            val valid = { !execute || generation.get() == expected }
            if (!valid()) return ComputerUse.failure("session_ended", "控制会话已结束。").toString()
            val state = ComputerUse.status(application)
            if (!state.getBoolean("available")) return ComputerUse.failure(
                state.getString("reason"), "手机控制当前不可用。").toString()
            service = ComputerUseService.instance
                ?: return ComputerUse.failure("accessibility_not_connected", "无障碍服务尚未连接。").toString()
            requestId = request.getString("request_id")
            val remaining = (request.getLong("deadline_unix_ms") - System.currentTimeMillis()).coerceAtMost(30_000)
            if (remaining <= 0) return ComputerUse.failure("deadline_exceeded", "请求期限已过。").toString()
            val done = CountDownLatch(1)
            val result = AtomicReference<JSONObject>()
            service.handle(request, valid) { response ->
                if (result.compareAndSet(null, response)) done.countDown()
            }
            if (!done.await(remaining + 250, TimeUnit.MILLISECONDS)) {
                if (execute) service.cancelRequest(requestId)
                ComputerUse.failure("deadline_exceeded", "系统回调未在期限内返回，请查询原回执。",
                    if (execute) "unknown" else "not_started").toString()
            } else result.get().toString()
        } catch (error: InterruptedException) {
            Thread.currentThread().interrupt()
            if (execute) service?.cancelRequest(requestId)
            ComputerUse.failure("interrupted", "调用等待被中断。", if (execute) "unknown" else "not_started").toString()
        } catch (error: Exception) {
            ComputerUse.failure("platform_error", error.message ?: error.javaClass.simpleName,
                if (execute) "unknown" else "not_started").toString()
        }
    }

    override fun stop() {
        generation.incrementAndGet()
        ComputerUseService.instance?.stopPending()
    }
}
