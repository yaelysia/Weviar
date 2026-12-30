package org.weviar.android

import android.animation.ValueAnimator
import android.app.Activity
import android.app.AlertDialog
import android.app.Dialog
import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.widget.Button
import android.widget.ImageButton
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView

internal data class UiColors(
    val background: Int, val surface: Int, val text: Int, val secondary: Int,
    val muted: Int, val accent: Int, val onAccent: Int, val soft: Int, val line: Int,
    val good: Int, val warning: Int, val danger: Int,
    val goodSoft: Int, val warningSoft: Int, val dangerSoft: Int,
    val hero: Int = Color.rgb(29, 95, 214), val heroText: Int = Color.WHITE,
)

internal data class UiScreen(
    val root: LinearLayout, val body: LinearLayout, val scroll: ScrollView,
    val title: TextView, val subtitle: TextView?,
)
internal data class UiRow(val view: LinearLayout, val title: TextView, val subtitle: TextView, val value: TextView)

/** Shared native presentation only. Activities continue to use the existing node Service. */
internal class UiKit(val activity: Activity) {
    val colors = palette(isDark(activity))

    init {
        activity.window.statusBarColor = colors.background
        activity.window.navigationBarColor = colors.surface
    }

    fun dp(value: Int) = (value * activity.resources.displayMetrics.density + .5f).toInt()

    fun text(value: String = "", size: Float = 16f, color: Int = colors.text, bold: Boolean = false) = TextView(activity).apply {
        text = value
        textSize = size
        setTextColor(color)
        typeface = Typeface.create("sans-serif", if (bold) Typeface.BOLD else Typeface.NORMAL)
        setLineSpacing(dp(2).toFloat(), 1f)
        includeFontPadding = false
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
    }

    fun column(padding: Int = 0) = LinearLayout(activity).apply {
        orientation = LinearLayout.VERTICAL
        setPadding(dp(padding), dp(padding), dp(padding), dp(padding))
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
    }

    fun row() = LinearLayout(activity).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
    }

    fun card(padding: Int = 16, color: Int = colors.surface) = column(padding).apply {
        background = rounded(color, 16, if (color == colors.surface) colors.line else null)
    }

    fun button(label: String, primary: Boolean = false, danger: Boolean = false, action: () -> Unit) = Button(activity).apply {
        text = label
        textSize = 15f
        isAllCaps = false
        typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
        minHeight = dp(48)
        minimumHeight = dp(48)
        minWidth = 0
        minimumWidth = 0
        gravity = Gravity.CENTER
        setPadding(dp(14), dp(10), dp(14), dp(10))
        val fill = when { danger -> colors.dangerSoft; primary -> colors.accent; else -> colors.soft }
        val ink = when { danger -> colors.danger; primary -> colors.onAccent; else -> colors.accent }
        setTextColor(ColorStateList(arrayOf(intArrayOf(-android.R.attr.state_enabled), intArrayOf()), intArrayOf(colors.muted, ink)))
        val states = android.graphics.drawable.StateListDrawable().apply {
            addState(intArrayOf(-android.R.attr.state_enabled), rounded(colors.line, 12))
            addState(intArrayOf(), RippleDrawable(ColorStateList.valueOf(withAlpha(ink, 32)), rounded(fill, 12), null))
        }
        backgroundTintList = null
        background = states
        stateListAnimator = null
        setOnClickListener { action() }
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
    }

    fun icon(name: String, tint: Int = colors.secondary, size: Int = 22) = ImageView(activity).apply {
        setImageDrawable(UiIcon(name, tint))
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        layoutParams = LinearLayout.LayoutParams(dp(size), dp(size))
    }

    fun iconButton(name: String, label: String, action: () -> Unit): View = ImageButton(activity).apply {
        setImageDrawable(UiIcon(name, colors.secondary))
        layoutParams = LinearLayout.LayoutParams(dp(48), dp(48))
        setPadding(dp(12), dp(12), dp(12), dp(12))
        contentDescription = label
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
        isFocusable = true
        background = RippleDrawable(ColorStateList.valueOf(withAlpha(colors.accent, 28)), rounded(Color.TRANSPARENT, 24), null)
        setOnClickListener { action() }
    }

    fun sectionTitle(title: String) = text(title, 16f, colors.text, true).apply {
        setPadding(0, dp(22), 0, dp(12))
        isAccessibilityHeading = true
    }

    fun badge(text: String, tone: String = "muted"): TextView {
        val (ink, fill) = when (tone) {
            "good" -> colors.good to colors.goodSoft
            "warning" -> colors.warning to colors.warningSoft
            "danger" -> colors.danger to colors.dangerSoft
            "accent" -> colors.accent to colors.soft
            else -> colors.secondary to colors.background
        }
        return this.text(text, 12f, ink, true).apply {
            setPadding(dp(9), dp(5), dp(9), dp(5))
            background = rounded(fill, 8)
            layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        }
    }

    /** A quiet text link with a full-size touch target. */
    fun link(label: String, action: () -> Unit) = text(label, 14f, colors.accent, true).apply {
        minHeight = dp(48)
        gravity = Gravity.CENTER_VERTICAL
        setPadding(0, 0, dp(16), 0)
        isFocusable = true
        background = RippleDrawable(ColorStateList.valueOf(withAlpha(colors.accent, 24)), null, rounded(Color.WHITE, 8))
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        setOnClickListener { action() }
    }

    fun divider() = View(activity).apply {
        setBackgroundColor(colors.line)
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(1))
    }

    fun spacer(height: Int = 12) = View(activity).apply {
        importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
        layoutParams = LinearLayout.LayoutParams(1, dp(height))
    }

    fun screen(title: String, subtitle: String? = null, onRefresh: (() -> Unit)? = null, onBack: (() -> Unit)? = null): UiScreen {
        val root = column().apply { setBackgroundColor(colors.background) }
        val header = row().apply { setPadding(dp(if (onBack == null) 20 else 8), dp(12), dp(12), dp(12)) }
        onBack?.let { header.addView(iconButton("back", "返回", it)) }
        val titleView = text(title, 24f, colors.text, true).apply { isAccessibilityHeading = true }
        val subtitleView = subtitle?.let {
            text(it, 13f, colors.secondary).apply { setPadding(0, dp(5), 0, 0) }
        }
        val labels = column().apply {
            addView(titleView)
            if (subtitleView != null) addView(subtitleView)
        }
        header.addView(labels, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        if (onBack == null) header.addView(iconButton("tasks", "后台活动") {
            activity.startActivity(Intent(activity, ActivitiesActivity::class.java))
        })
        onRefresh?.let { header.addView(iconButton("refresh", "刷新", it)) }
        root.addView(header)
        val body = column().apply { setPadding(dp(20), dp(4), dp(20), dp(24)) }
        val scroll = ScrollView(activity).apply {
            isFillViewport = true
            isVerticalScrollBarEnabled = false
            clipToPadding = false
            addView(body)
        }
        root.addView(scroll, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))
        return UiScreen(root, body, scroll, titleView, subtitleView)
    }

    fun actionRow(title: String, subtitle: String? = null, icon: String? = null, value: String? = null, action: (() -> Unit)? = null): UiRow {
        val container = row().apply { minimumHeight = dp(64); setPadding(dp(14), dp(12), dp(12), dp(12)) }
        if (icon != null) container.addView(this.icon(icon, colors.accent, 22), LinearLayout.LayoutParams(dp(22), dp(22)).apply { marginEnd = dp(12) })
        val heading = text(title, 15f)
        val secondary = text(subtitle.orEmpty(), 13f, colors.secondary).apply {
            setPadding(0, dp(5), 0, 0)
            visibility = if (subtitle == null) View.GONE else View.VISIBLE
        }
        val labels = column().apply { addView(heading); addView(secondary) }
        container.addView(labels, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        val trailing = text(value.orEmpty(), 13f, colors.secondary).apply {
            gravity = Gravity.END
            maxWidth = dp(100)
            setPadding(dp(8), 0, 0, 0)
            visibility = if (value == null) View.GONE else View.VISIBLE
        }
        container.addView(trailing, LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        if (action != null) {
            container.addView(this.icon("chevron", colors.muted, 18), LinearLayout.LayoutParams(dp(18), dp(18)).apply { marginStart = dp(4) })
            container.isFocusable = true
            container.background = RippleDrawable(ColorStateList.valueOf(withAlpha(colors.accent, 24)), rounded(Color.TRANSPARENT, 12), null)
            container.setOnClickListener { action() }
        }
        return UiRow(container, heading, secondary, trailing)
    }

    fun sheet(title: String, content: View): Dialog {
        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        val sheet = column(20).apply {
            background = GradientDrawable().apply {
                setColor(this@UiKit.colors.surface)
                cornerRadii = floatArrayOf(dp(24).toFloat(), dp(24).toFloat(), dp(24).toFloat(), dp(24).toFloat(), 0f, 0f, 0f, 0f)
            }
        }
        val heading = row()
        heading.addView(text(title, 20f, colors.text, true).apply { isAccessibilityHeading = true }, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        heading.addView(iconButton("close", "关闭", dialog::dismiss))
        sheet.addView(heading)
        val scroll = object : ScrollView(activity) {
            override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
                val available = (activity.windowManager.currentWindowMetrics.bounds.height() * .74f).toInt()
                val limit = if (MeasureSpec.getMode(heightMeasureSpec) == MeasureSpec.UNSPECIFIED) available
                    else minOf(MeasureSpec.getSize(heightMeasureSpec), available)
                super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(limit, MeasureSpec.AT_MOST))
            }
        }.apply { isVerticalScrollBarEnabled = false; addView(content) }
        sheet.addView(scroll, LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        dialog.setContentView(sheet)
        dialog.setCanceledOnTouchOutside(true)
        dialog.window?.apply {
            setBackgroundDrawableResource(android.R.color.transparent)
            setGravity(Gravity.BOTTOM)
            addFlags(WindowManager.LayoutParams.FLAG_DIM_BEHIND)
            setDimAmount(.32f)
            setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
            navigationBarColor = colors.surface
        }
        dialog.show()
        dialog.window?.setLayout(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        if (ValueAnimator.areAnimatorsEnabled()) {
            sheet.translationY = dp(20).toFloat()
            sheet.alpha = .5f
            sheet.animate().translationY(0f).alpha(1f).setDuration(180L).start()
        }
        return dialog
    }

    fun confirm(title: String, message: String, confirmLabel: String = "确认", danger: Boolean = false, onConfirm: () -> Unit) {
        val dialog = AlertDialog.Builder(activity).setTitle(title).setMessage(message)
            .setNegativeButton("取消", null).setPositiveButton(confirmLabel) { _, _ -> onConfirm() }.create()
        dialog.setOnShowListener {
            dialog.getButton(AlertDialog.BUTTON_POSITIVE).setTextColor(if (danger) colors.danger else colors.accent)
        }
        dialog.show()
    }

    fun rounded(color: Int, radius: Int = 12, stroke: Int? = null) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = dp(radius).toFloat()
        if (stroke != null) setStroke(dp(1), stroke)
    }

    companion object {
        private const val PREFS = "weviar_appearance"
        fun themeMode(context: Context): String = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString("theme", "system")?.takeIf { it in setOf("system", "light", "dark") } ?: "system"

        fun isDark(context: Context): Boolean = when (themeMode(context)) {
            "light" -> false
            "dark" -> true
            else -> context.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES
        }

        fun applyTheme(activity: Activity) {
            activity.setTheme(if (isDark(activity)) R.style.WeviarTheme_Dark else R.style.WeviarTheme_Light)
        }

        fun setThemeMode(activity: Activity, mode: String) {
            require(mode in setOf("system", "light", "dark"))
            if (themeMode(activity) == mode) return
            activity.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putString("theme", mode).apply()
            activity.recreate()
        }

        fun withAlpha(color: Int, alpha: Int) = (color and 0x00ffffff) or (alpha shl 24)

        private fun palette(dark: Boolean): UiColors {
            fun c(hex: String) = Color.parseColor(hex)
            return if (dark) UiColors(
                c("#111720"), c("#18202c"), c("#e8eef7"), c("#a8b5c8"), c("#95a4b8"),
                c("#78aeff"), c("#0a1424"), c("#203554"), c("#2b3748"),
                c("#75d8b1"), c("#f6cd7a"), c("#ff9a9a"), c("#183c33"), c("#403620"), c("#452a32"),
            ) else UiColors(
                c("#f5f7fb"), c("#ffffff"), c("#131b26"), c("#475569"), c("#64748b"),
                c("#1d5fd6"), c("#ffffff"), c("#e6f0fd"), c("#e2e8f0"),
                c("#167755"), c("#8b590b"), c("#b72f40"), c("#e7f6ef"), c("#fff4dc"), c("#fcebef"),
            )
        }
    }
}
