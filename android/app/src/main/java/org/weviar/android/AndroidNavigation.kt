package org.weviar.android

import android.app.Activity
import android.animation.ValueAnimator
import android.content.Intent
import android.content.res.ColorStateList
import android.graphics.drawable.RippleDrawable
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.widget.LinearLayout

/** Shared top-level navigation; page Activities keep the node Service as the owner. */
internal object AndroidNavigation {
    private data class Page(val id: String, val label: String, val activity: Class<out Activity>)
    private val pages = listOf(
        Page("device", "设备", MainActivity::class.java),
        Page("assistant", "中控", AssistantActivity::class.java),
        Page("sessions", "会话", SessionsActivity::class.java),
        Page("storage", "存储", StorageActivity::class.java),
        Page("exchange", "消息", ExchangeActivity::class.java),
        Page("settings", "设置", SettingsActivity::class.java),
    )

    fun setContent(activity: Activity, selected: String, content: View) {
        val ui = UiKit(activity)
        val root = ui.column().apply { setBackgroundColor(ui.colors.background) }
        root.addView(content, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
        root.addView(ui.divider())
        val navigation = ui.row().apply {
            setBackgroundColor(ui.colors.surface)
            setPadding(ui.dp(4), ui.dp(4), ui.dp(4), ui.dp(4))
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
        }
        pages.forEach { page ->
            val active = page.id == selected
            val ink = if (active) ui.colors.accent else ui.colors.secondary
            val button = ui.column().apply {
                gravity = Gravity.CENTER
                minimumHeight = ui.dp(60)
                setPadding(ui.dp(2), ui.dp(7), ui.dp(2), ui.dp(7))
                background = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(ui.colors.accent, 24)),
                    ui.rounded(if (active) ui.colors.soft else ui.colors.surface, 12), null)
                val header = ui.row().apply {
                    gravity = Gravity.CENTER
                    addView(ui.icon(page.id, ink, 22))
                    if (page.id == "exchange") addView(ui.text("", 11f, ui.colors.onAccent, true).apply {
                        tag = "exchange-unread"
                        gravity = Gravity.CENTER
                        minWidth = ui.dp(18)
                        background = ui.rounded(ui.colors.danger, 10)
                        visibility = View.GONE
                    })
                }
                addView(header)
                addView(ui.text(page.label, 12f, ink, active).apply {
                    gravity = Gravity.CENTER
                    setPadding(0, ui.dp(4), 0, 0)
                    importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                })
                contentDescription = page.label
                isSelected = active
                isFocusable = true
                setOnClickListener {
                    if (active) return@setOnClickListener
                    activity.startActivity(Intent(activity, page.activity)
                        .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
                    activity.finish()
                    activity.overridePendingTransition(0, 0)
                }
            }
            navigation.addView(button, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        }
        root.addView(navigation)
        install(activity, root)
    }

    fun unread(activity: Activity, count: Int) {
        val badge = activity.window.decorView.findViewWithTag<android.widget.TextView>("exchange-unread") ?: return
        badge.visibility = if (count > 0) View.VISIBLE else View.GONE
        badge.text = if (count > 99) "99+" else count.toString()
        ((badge.parent as View).parent as View).contentDescription = if (count > 0) "消息，$count 条未读" else "消息"
    }

    fun setDetailContent(activity: Activity, content: View) {
        val root = UiKit(activity).column()
        root.addView(content, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        install(activity, root)
    }

    private fun install(activity: Activity, root: View) {
        activity.window.setDecorFitsSystemWindows(false)
        root.setOnApplyWindowInsetsListener { view, insets ->
            val bars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            val keyboard = insets.getInsets(WindowInsets.Type.ime())
            view.setPadding(bars.left, bars.top, bars.right, maxOf(bars.bottom, keyboard.bottom))
            insets
        }
        activity.setContentView(root)
        // Some ROMs have no DecorView until setContentView. Only ask the
        // attached root for the controller, including on a cold share launch.
        root.post {
            val light = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
                WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
            root.windowInsetsController?.setSystemBarsAppearance(if (UiKit.isDark(activity)) 0 else light, light)
        }
        root.requestApplyInsets()
        if (ValueAnimator.areAnimatorsEnabled()) {
            root.alpha = .65f
            root.animate().alpha(1f).setDuration(130L).start()
        }
    }
}
