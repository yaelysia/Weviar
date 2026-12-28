package org.weviar.android

import android.Manifest
import android.app.ActivityManager
import android.app.KeyguardManager
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.hardware.display.DisplayManager
import android.os.BatteryManager
import android.os.Build
import android.os.Environment
import android.os.PowerManager
import android.os.StatFs
import android.view.Display
import org.json.JSONArray
import org.json.JSONObject

/** Public Android measurements. No file, app-content or privileged telemetry access. */
internal object PlatformStatus {
    private fun unavailable(reason: String) = JSONObject()
        .put("supported", false).put("reason", reason)

    private inline fun section(block: () -> JSONObject): JSONObject = try {
        block().put("supported", true)
    } catch (error: Exception) {
        unavailable(error.javaClass.simpleName)
    }

    // Resource age is independent of network, battery and lock-screen updates.
    fun resources(context: Context): JSONObject {
        val now = System.currentTimeMillis()
        val memory = section {
            val info = ActivityManager.MemoryInfo()
            context.getSystemService(ActivityManager::class.java).getMemoryInfo(info)
            check(info.totalMem > 0 && info.availMem in 0..info.totalMem)
            JSONObject().put("total", info.totalMem).put("available", info.availMem)
                .put("used", info.totalMem - info.availMem).put("low_memory", info.lowMemory)
        }
        val disk = section {
            val path = Environment.getDataDirectory()
            val fs = StatFs(path.absolutePath)
            JSONObject().put("name", "内部数据分区").put("scope", "internal_data")
                .put("resource_id", "android/internal-data").put("path", path.absolutePath)
                .put("total", fs.totalBytes).put("available", fs.availableBytes)
                .put("used", fs.totalBytes - fs.freeBytes)
        }
        return JSONObject().put("os", "Android ${Build.VERSION.RELEASE}")
            .put("arch", Build.SUPPORTED_ABIS.firstOrNull() ?: JSONObject.NULL)
            .put("memory", memory).put("disks", JSONArray().put(disk))
            .put("sampled_at", now / 1000.0).put("sampler", "android-api")
    }

    @Suppress("DEPRECATION")
    fun sample(context: Context, network: JSONObject, resources: JSONObject): JSONObject {
        val now = System.currentTimeMillis()
        val device = section {
            val info = context.packageManager.getPackageInfo(context.packageName, 0)
            JSONObject().put("manufacturer", Build.MANUFACTURER).put("model", Build.MODEL)
                .put("os_version", Build.VERSION.RELEASE).put("api_level", Build.VERSION.SDK_INT)
                .put("version", info.versionName ?: JSONObject.NULL)
        }
        val battery = section {
            val intent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
                ?: error("battery_sample_unavailable")
            val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
            val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, -1)
            val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN)
            JSONObject().put("percent", if (level >= 0 && scale > 0) level * 100.0 / scale else JSONObject.NULL)
                .put("charging", when (status) {
                    BatteryManager.BATTERY_STATUS_CHARGING, BatteryManager.BATTERY_STATUS_FULL -> true
                    BatteryManager.BATTERY_STATUS_DISCHARGING, BatteryManager.BATTERY_STATUS_NOT_CHARGING -> false
                    else -> JSONObject.NULL
                }).put("present", intent.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true))
        }
        val screen = section {
            val power = context.getSystemService(PowerManager::class.java)
            val lock = context.getSystemService(KeyguardManager::class.java)
            val display = context.getSystemService(DisplayManager::class.java)
                .getDisplay(Display.DEFAULT_DISPLAY) ?: error("default_display_unavailable")
            JSONObject().put("interactive", power.isInteractive).put("locked", lock.isDeviceLocked)
                .put("keyguard_showing", lock.isKeyguardLocked).put("rotation", display.rotation * 90)
                .put("display_id", display.displayId).put("display_state", display.state)
                .put("physical_width_px", display.mode.physicalWidth)
                .put("physical_height_px", display.mode.physicalHeight)
                .put("resolution_scope", "display_mode_physical_pixels")
        }
        return JSONObject().put("device", device).put("resources", resources)
            .put("battery", battery).put("screen", screen).put("network", network)
            .put("unsupported", JSONObject()
                .put("cpu_usage", unavailable("not_sampled_by_android_adapter"))
                .put("gpu_usage", unavailable("not_sampled_by_android_adapter")))
            .put("sampled_at_ms", now)
    }

    fun permissions(context: Context): JSONObject {
        val manager = context.getSystemService(NotificationManager::class.java)
        val granted = Build.VERSION.SDK_INT < 33 || context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED
        val channel = manager.getNotificationChannel(CoreService.CHANNEL)
        return JSONObject().put("notifications_granted", granted)
            .put("notifications_enabled", manager.areNotificationsEnabled())
            .put("message_channel_enabled", manager.getNotificationChannel(StorageNotices.MESSAGES)?.importance?.let { it != NotificationManager.IMPORTANCE_NONE } == true)
            .put("transfer_channel_enabled", manager.getNotificationChannel(StorageNotices.TRANSFERS)?.importance?.let { it != NotificationManager.IMPORTANCE_NONE } == true)
            .put("assistant_channel_enabled", manager.getNotificationChannel(AssistantNotifier.CHANNEL)?.importance?.let { it != NotificationManager.IMPORTANCE_NONE } == true)
            .put("connection_channel_enabled", channel?.let { it.importance != NotificationManager.IMPORTANCE_NONE } ?: JSONObject.NULL)
            .put("battery_optimization_exempt", context.getSystemService(PowerManager::class.java)
                .isIgnoringBatteryOptimizations(context.packageName))
    }
}
