package org.weviar.android

import android.app.Activity
import android.content.Intent
import android.view.View
import android.widget.Button
import android.widget.LinearLayout

/** Shared top-level navigation; page Activities keep the node Service as the owner. */
internal object AndroidNavigation {
    private data class Page(val id: String, val label: String, val activity: Class<out Activity>)
    private val pages = listOf(
        Page("device", "设备", MainActivity::class.java),
        Page("storage", "存储", StorageActivity::class.java),
        Page("tasks", "任务", TasksActivity::class.java),
        Page("settings", "设置", SettingsActivity::class.java),
    )

    fun setContent(activity: Activity, selected: String, content: View) {
        val root = LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL }
        root.addView(content, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
        val navigation = LinearLayout(activity).apply { orientation = LinearLayout.HORIZONTAL }
        pages.forEach { page ->
            val button = Button(activity).apply {
                text = page.label
                isAllCaps = false
                minHeight = dp(activity, 48)
                isEnabled = page.id != selected
                alpha = if (page.id == selected) 1f else 0.78f
                setOnClickListener {
                    if (page.id == selected) return@setOnClickListener
                    activity.startActivity(Intent(activity, page.activity)
                        .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
                    activity.finish()
                }
            }
            navigation.addView(button, LinearLayout.LayoutParams(0, dp(activity, 56), 1f))
        }
        root.addView(navigation, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, dp(activity, 56)))
        root.setOnApplyWindowInsetsListener { view, insets ->
            val bars = insets.getInsets(android.view.WindowInsets.Type.systemBars() or android.view.WindowInsets.Type.displayCutout())
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            insets
        }
        activity.setContentView(root)
    }

    private fun dp(activity: Activity, value: Int) = (value * activity.resources.displayMetrics.density).toInt()
}
