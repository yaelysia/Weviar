package org.weviar.android

import android.app.AlertDialog
import android.app.Dialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.RippleDrawable
import android.text.Editable
import android.text.InputType
import android.text.SpannableString
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.TextUtils
import android.text.TextWatcher
import android.text.style.BackgroundColorSpan
import android.text.style.ForegroundColorSpan
import android.text.style.StyleSpan
import android.text.style.TypefaceSpan
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast

/* Parts shared by the console pages. They only add to UiKit and follow its sizes and colours. */

internal fun fill(top: Int = 0) = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
    ViewGroup.LayoutParams.WRAP_CONTENT).apply { topMargin = top }
internal fun wrap(start: Int = 0, top: Int = 0) = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT,
    ViewGroup.LayoutParams.WRAP_CONTENT).apply { marginStart = start; topMargin = top }
internal fun grow(start: Int = 0) = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
    .apply { marginStart = start }

private val lightThreads = listOf("#a8456b", "#1f7a6c", "#8f5a2b", "#7350a8", "#27709a", "#66702a", "#93508f", "#4f6272")
private val darkThreads = listOf("#e08aa9", "#5fc2b0", "#d3a071", "#b498e0", "#74b8de", "#b3bf6b", "#d396cf", "#9db0bf")

internal fun UiKit.threadColor(device: String): Int =
    Color.parseColor((if (UiKit.isDark(activity)) darkThreads else lightThreads)[ConsoleHub.thread(device) % 8])

/** The colour says which machine something is on, always together with its name. */
internal fun UiKit.deviceTag(device: ConsoleDevice, size: Float = 13f): LinearLayout = row().apply {
    layoutParams = wrap()
    addView(View(activity).apply { background = rounded(threadColor(device.id), 2) },
        LinearLayout.LayoutParams(dp(3), dp(13)).apply { marginEnd = dp(6) })
    addView(text(device.name, size, colors.secondary).apply {
        layoutParams = wrap(); maxLines = 1; ellipsize = TextUtils.TruncateAt.END
    })
}

internal fun UiKit.badge(state: SessionState): TextView = badge(state.label, state.tone)

internal fun UiKit.note(value: String, tone: String = "muted"): TextView = text(value, 13f, when (tone) {
    "warning" -> colors.warning
    "danger" -> colors.danger
    else -> colors.secondary
})

internal fun UiKit.chip(label: String, selected: Boolean = false, icon: String? = null, action: () -> Unit): LinearLayout = row().apply {
    layoutParams = wrap()
    gravity = Gravity.CENTER
    minimumHeight = dp(40)
    setPadding(dp(12), dp(8), dp(12), dp(8))
    val ink = if (selected) colors.accent else colors.secondary
    if (icon != null) addView(icon(icon, ink, 16), LinearLayout.LayoutParams(dp(16), dp(16)).apply { marginEnd = dp(6) })
    addView(text(label, 13f, ink, selected).apply { layoutParams = wrap(); maxLines = 1; ellipsize = TextUtils.TruncateAt.END })
    background = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(colors.accent, 28)),
        rounded(if (selected) colors.soft else colors.surface, 20, if (selected) null else colors.line), null)
    isFocusable = true
    isSelected = selected
    contentDescription = label
    setOnClickListener { action() }
}

/** One line of chips that scrolls sideways instead of wrapping. */
internal fun UiKit.chips(vararg views: View): HorizontalScrollView = HorizontalScrollView(activity).apply {
    isHorizontalScrollBarEnabled = false
    layoutParams = fill()
    addView(row().apply {
        views.forEachIndexed { index, view -> addView(view, wrap(if (index == 0) 0 else dp(8))) }
    })
}

internal fun UiKit.field(hint: String, value: String = "", lines: Int = 1, secret: Boolean = false, changed: (String) -> Unit = {}): EditText =
    EditText(activity).apply {
        setTextColor(this@field.colors.text)
        setHintTextColor(this@field.colors.muted)
        textSize = 15f
        this.hint = hint
        inputType = when {
            secret -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            lines > 1 -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            else -> InputType.TYPE_CLASS_TEXT
        }
        maxLines = lines
        minHeight = dp(46)
        setPadding(dp(12), dp(10), dp(12), dp(10))
        background = rounded(this@field.colors.background, 12, this@field.colors.line)
        layoutParams = fill()
        setText(value)
        setSelection(value.length)
        addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) = changed(s?.toString().orEmpty())
        })
    }

/** Commands, paths and diffs scroll sideways so a long line stays readable. What asks for approval wraps. */
internal fun UiKit.code(value: CharSequence, maxLines: Int = 0, wrap: Boolean = false): View {
    val body = text("", 12.5f, colors.text).apply {
        text = value
        typeface = Typeface.MONOSPACE
        setTextIsSelectable(true)
        layoutParams = ViewGroup.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT)
        if (maxLines > 0) this.maxLines = maxLines
    }
    if (wrap) return body.apply {
        background = rounded(this@code.colors.background, 10, this@code.colors.line)
        setPadding(dp(12), dp(10), dp(12), dp(10))
        layoutParams = fill()
    }
    return HorizontalScrollView(activity).apply {
        isHorizontalScrollBarEnabled = false
        background = rounded(this@code.colors.background, 10, this@code.colors.line)
        setPadding(dp(10), dp(8), dp(10), dp(8))
        layoutParams = fill()
        addView(body)
    }
}

internal fun UiKit.diff(value: String, limit: Int = 1500): View {
    val lines = value.split('\n')
    val out = SpannableStringBuilder()
    for (line in lines.take(limit)) {
        val start = out.length
        out.append(line).append('\n')
        val ink = when { line.startsWith("@@") -> colors.muted; line.startsWith("+") -> colors.good; line.startsWith("-") -> colors.danger; else -> null }
        if (ink != null) out.setSpan(ForegroundColorSpan(ink), start, out.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
    }
    if (lines.size > limit) out.append("后面还有 ${lines.size - limit} 行")
    return code(out.trimEnd())
}

internal fun UiKit.meter(percent: Int, label: String): View = ProgressBar(activity, null, android.R.attr.progressBarStyleHorizontal).apply {
    max = 100
    progress = percent.coerceIn(0, 100)
    progressTintList = ColorStateList.valueOf(if (percent >= 90) this@meter.colors.warning else this@meter.colors.accent)
    progressBackgroundTintList = ColorStateList.valueOf(this@meter.colors.line)
    contentDescription = "$label ${progress}%"
    layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(6)).apply { topMargin = dp(6) }
}

internal fun UiKit.markdown(value: String, size: Float = 15f): TextView = text("", size).apply {
    setTextIsSelectable(true)
    text = styled(assistantMarkdown(value))
}

internal fun UiKit.styled(parsed: AssistantMarkdown): CharSequence {
    if (parsed.spans.isEmpty()) return parsed.text
    val out = SpannableString(parsed.text)
    for (span in parsed.spans) {
        val start = span.start.coerceIn(0, out.length)
        val end = span.end.coerceIn(start, out.length)
        if (start == end) continue
        val styles = when (span.style) {
            AssistantMarkdownStyle.Bold, AssistantMarkdownStyle.Heading -> listOf(StyleSpan(Typeface.BOLD))
            AssistantMarkdownStyle.InlineCode, AssistantMarkdownStyle.CodeBlock ->
                listOf(TypefaceSpan("monospace"), BackgroundColorSpan(colors.soft))
        }
        styles.forEach { out.setSpan(it, start, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE) }
    }
    return out
}

internal fun UiKit.toast(value: String) {
    if (!activity.isDestroyed) Toast.makeText(activity, value, Toast.LENGTH_SHORT).show()
}

internal fun UiKit.copy(label: String, value: String) {
    activity.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText(label, value))
    toast("已复制$label")
}

/** Say what happened when there is nothing to decide. A toast cuts a longer reason off. */
internal fun UiKit.tell(title: String, message: String) {
    if (!activity.isDestroyed && !activity.isFinishing)
        AlertDialog.Builder(activity).setTitle(title).setMessage(message).setPositiveButton("知道了", null).show()
}

/** Ask for one line of text. The dialog stays open until the value is usable. */
internal fun UiKit.ask(title: String, hint: String, value: String = "", confirm: String = "确定", done: (String) -> Unit) {
    val input = field(hint, value)
    val box = column(20).apply { addView(input) }
    val dialog = AlertDialog.Builder(activity).setTitle(title).setView(box)
        .setNegativeButton("取消", null).setPositiveButton(confirm, null).create()
    dialog.setOnShowListener {
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
            val next = input.text.toString().trim()
            if (next.isEmpty()) input.error = "请先填写" else { dialog.dismiss(); done(next) }
        }
        input.requestFocus()
    }
    dialog.show()
}

internal data class UiChoice(
    val title: String, val detail: String = "", val icon: String? = null,
    val selected: Boolean = false, val enabled: Boolean = true, val danger: Boolean = false, val action: () -> Unit,
)

/** A list of choices in a bottom sheet. Picking one closes it. */
internal fun UiKit.choose(title: String, choices: List<UiChoice>, empty: String = "没有可选的内容。"): Dialog {
    val body = column()
    val dialog = sheet(title, body)
    if (choices.isEmpty()) body.addView(note(empty), fill(dp(8)))
    choices.forEachIndexed { index, choice ->
        if (index > 0) body.addView(divider())
        val row = actionRow(choice.title, choice.detail.ifEmpty { null }, choice.icon, if (choice.selected) "✓" else null)
        if (choice.danger) row.title.setTextColor(colors.danger)
        if (choice.selected) row.value.contentDescription = "当前选择"
        row.view.isEnabled = choice.enabled
        row.view.alpha = if (choice.enabled) 1f else .5f
        if (choice.enabled) {
            row.view.isFocusable = true
            row.view.background = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(colors.accent, 24)), null, rounded(Color.WHITE, 12))
            row.view.setOnClickListener { dialog.dismiss(); choice.action() }
        }
        body.addView(row.view)
    }
    return dialog
}

/** Identifiers and timings stay folded; people need them only when something went wrong. */
internal fun UiKit.diagnosis(rows: List<Pair<String, String>>): View {
    val shown = rows.filter { it.second.isNotEmpty() }
    val body = column().apply { visibility = View.GONE }
    shown.forEach { (name, value) ->
        body.addView(note(name), fill(dp(8)))
        body.addView(text(value, 13f).apply { typeface = Typeface.MONOSPACE; setTextIsSelectable(true) }, fill(dp(2)))
    }
    body.addView(button("复制诊断信息") { copy("诊断信息", shown.joinToString("\n") { "${it.first}：${it.second}" }) }, fill(dp(12)))
    return column().apply {
        val head = actionRow("诊断信息", "排查问题时使用")
        head.view.isFocusable = true
        head.view.setOnClickListener { body.visibility = if (body.visibility == View.GONE) View.VISIBLE else View.GONE }
        addView(head.view)
        addView(body)
    }
}

/** Replace children only when what they show has changed, so scrolling and typing are not disturbed. */
internal fun LinearLayout.redraw(stamp: Any?, build: LinearLayout.() -> Unit) {
    if (tag == stamp) return
    tag = stamp
    removeAllViews()
    build()
}

/** One session in a list. It shows the state when something is going on and the time otherwise. */
internal fun ConsoleActivity.sessionLine(row: AgentSession, state: SessionState?, now: Long): View = ui.row().apply {
    val device = ConsoleHub.device(row.device)
    val title = row.title.ifEmpty { "没有标题的会话" }
    minimumHeight = ui.dp(66)
    setPadding(ui.dp(12), ui.dp(11), ui.dp(12), ui.dp(11))
    val labels = ui.column()
    labels.addView(ui.text(title, 15f).apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.END })
    val detail = ui.row()
    if (device != null) detail.addView(ui.deviceTag(device))
    detail.addView(ui.note(listOf(agentName(row.provider), folderName(row.workspace)).filter { it.isNotEmpty() }.joinToString(" · ")).apply {
        maxLines = 1; ellipsize = TextUtils.TruncateAt.END
    }, grow(ui.dp(8)))
    labels.addView(detail, fill(ui.dp(6)))
    addView(labels, grow())
    if (state != null) addView(ui.badge(state), wrap(ui.dp(8)))
    else addView(ui.note(if (row.offline) "离线" else consoleWhen(row.time, now)), wrap(ui.dp(8)))
    contentDescription = listOf(title, device?.name.orEmpty(), agentName(row.provider), state?.label ?: consoleWhen(row.time, now))
        .filter { it.isNotEmpty() }.joinToString("，")
    isFocusable = true
    background = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(ui.colors.accent, 24)), null, ui.rounded(Color.WHITE, 12))
    setOnClickListener { startActivity(SessionActivity.intent(this@sessionLine, row)) }
}
