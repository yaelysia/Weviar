package org.weviar.android

import android.app.Activity
import android.app.AlertDialog
import android.app.Dialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.graphics.Typeface
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.provider.Settings as AndroidSettings
import android.text.Editable
import android.text.InputType
import android.text.SpannableString
import android.text.Spanned
import android.text.TextUtils
import android.text.TextWatcher
import android.text.style.BackgroundColorSpan
import android.text.style.StyleSpan
import android.text.style.TypefaceSpan
import android.view.Gravity
import android.view.View
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

class AssistantActivity : Activity() {
    private data class Reply(val result: JSONObject?, val code: String, val message: String) {
        val ok: Boolean get() = code.isEmpty()
    }
    private data class ComputerStatus(val state: String, val message: String)
    private data class EventRow(val wrapper: LinearLayout)

    private lateinit var ui: UiKit
    private lateinit var scroll: ScrollView
    private lateinit var dynamic: LinearLayout
    private lateinit var computerSection: LinearLayout
    private lateinit var listSection: LinearLayout
    private lateinit var listPendingSection: LinearLayout
    private lateinit var sessionSection: LinearLayout
    private lateinit var pageTitle: TextView
    private var pageSubtitle: TextView? = null
    private lateinit var earlierView: TextView
    private lateinit var eventsCard: LinearLayout
    private lateinit var draftCard: LinearLayout
    private lateinit var draftView: TextView
    private lateinit var pendingSection: LinearLayout
    private lateinit var uncertainView: TextView
    private lateinit var waitsSection: LinearLayout
    private lateinit var approvalSection: LinearLayout
    private lateinit var statusSection: LinearLayout
    private lateinit var inputCard: LinearLayout
    private lateinit var input: EditText
    private lateinit var sendButton: Button
    private lateinit var sendHint: TextView

    private val store by lazy(LazyThreadSafetyMode.NONE) { AssistantStore(applicationContext) }
    private val notifier by lazy(LazyThreadSafetyMode.NONE) { AssistantNotifier(applicationContext) }
    private val main = Handler(Looper.getMainLooper())

    private var service: CoreService? = null
    private var bound = false
    private var visible = false
    private var darkTheme = false
    private var snapshot = JSONObject()
    private val statuses = mutableMapOf<String, ComputerStatus>()
    private var computers: List<AssistantComputer> = emptyList()
    private var selected: AssistantComputer? = null
    private var currentSession: String? = null
    private var sessions: List<JSONObject> = emptyList()
    private var nextBefore: Long? = null
    private var listError: String? = null
    private var loadedEarlier = false
    private var listLoaded = false
    private var events: MutableList<JSONObject> = mutableListOf()
    private val eventRows = mutableListOf<EventRow?>()
    private var localName = ""
    private var eventsEarlier = false
    private var eventsOverflow = false
    private var view: JSONObject? = null
    private var viewError: String? = null
    private var serverDraft = ""
    private var draftTruncated = false
    private var viewAfter = 0L
    private var knownVersion: Long? = null
    private var viewGeneration = 0L
    private var actionGeneration = 0L

    private var probeQueue = ArrayDeque<AssistantComputer>()
    private var probeGeneration = 0L
    private var probeFallback: List<AssistantComputer> = emptyList()
    private var probing = false
    private var probedSignature = ""
    private var pollBusy = false
    private var actionBusy: String? = null
    private var decisionPending: String? = null
    private var refreshRequested = false
    private var loadingDraft = false
    private var activeDraftTarget: String? = null
    private var activeDraftSession: String? = null
    private var intentComputer: AssistantComputer? = null
    private var intentSession: String? = null
    private var pendingScrollToBottom = false
    private var chooserDialog: Dialog? = null
    private var chooserBody: LinearLayout? = null
    private var backCallback: OnBackInvokedCallback? = null
    private var recreating = false
    private var lastPageMode = ""
    private var pageTitleSessionStyle = false

    private var computerRenderKey = ""
    private var listRenderKey = ""
    private var pendingRenderKey = ""
    private var waitsRenderKey = ""
    private var approvalRenderKey = ""
    private var statusRenderKey = ""
    private var pageTitleShown = ""
    private var pageSubtitleShown = ""
    private var earlierShown = ""
    private var draftShown = ""
    private var uncertainShown = ""

    private val pollTask = Runnable { pollNow() }
    private val observer: (JSONObject) -> Unit = { renderSnapshot(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            probedSignature = ""
            resetProbe()
            pollBusy = false
            service?.observe(observer)
            render()
            if (visible) schedulePoll(0)
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            resetProbe()
            invalidateViewCalls()
            actionGeneration += 1
            actionBusy = null
            decisionPending = null
            main.removeCallbacks(pollTask)
            render()
        }
    }

    override fun onCreate(state: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(state)
        ui = UiKit(this)
        darkTheme = UiKit.isDark(this)
        if (state != null) {
            selected = parseComputer(state.getString("selected"))
            currentSession = state.getString("session")?.takeIf { it.isNotBlank() }
            pendingScrollToBottom = currentSession != null
        } else {
            readIntentTarget(intent)
            selected = intentComputer ?: store.selected()
            currentSession = if (intentComputer != null) intentSession else null
            intentSession = null
        }
        if (currentSession == null && selected != null) {
            val pending = store.pending(selected!!.key)
            if (pending != null && pending.session != null) currentSession = pending.session
        }
        val screen = ui.screen("中控", "在手机上使用电脑中控", onRefresh = { refreshAll() }, onBack = { goBack() })
        scroll = screen.scroll
        pageTitle = screen.title
        pageSubtitle = screen.subtitle
        dynamic = ui.column()
        computerSection = ui.column()
        listSection = ui.column().apply { visibility = View.GONE }
        listPendingSection = ui.column().apply { visibility = View.GONE }
        sessionSection = ui.column().apply { visibility = View.GONE }
        earlierView = ui.text("", 13f, ui.colors.secondary).apply { visibility = View.GONE }
        eventsCard = ui.card(12).apply { visibility = View.GONE }
        draftCard = ui.card(12).apply { visibility = View.GONE }
        draftView = ui.text("", 14f, ui.colors.secondary)
        draftCard.addView(draftView)
        pendingSection = ui.column()
        uncertainView = ui.text("", 14f, ui.colors.warning).apply { visibility = View.GONE }
        waitsSection = ui.column()
        approvalSection = ui.column()
        statusSection = ui.column()

        sessionSection.addView(earlierView)
        sessionSection.addView(eventsCard, topMargin(8))
        sessionSection.addView(draftCard, topMargin(8))
        sessionSection.addView(pendingSection)
        sessionSection.addView(uncertainView, topMargin(8))
        sessionSection.addView(waitsSection)
        sessionSection.addView(approvalSection)
        sessionSection.addView(statusSection, topMargin(8))

        dynamic.addView(computerSection)
        dynamic.addView(listSection)
        dynamic.addView(listPendingSection)
        dynamic.addView(sessionSection)
        screen.body.addView(dynamic)

        inputCard = ui.card(14)
        sendHint = ui.text("", 13f, ui.colors.secondary).apply {
            setPadding(0, 0, 0, ui.dp(8))
            visibility = View.GONE
        }
        inputCard.addView(sendHint)
        input = EditText(this).apply {
            setTextColor(ui.colors.text)
            setHintTextColor(ui.colors.muted)
            hint = "开始新的中控会话"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            minLines = 1
            maxLines = 5
            gravity = Gravity.TOP
            setPadding(ui.dp(12), ui.dp(10), ui.dp(12), ui.dp(10))
            background = ui.rounded(ui.colors.background, 12, ui.colors.line)
        }
        input.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
            override fun afterTextChanged(s: Editable?) {
                if (loadingDraft) return
                val target = activeDraftTarget
                if (target != null) store.saveDraft(target, activeDraftSession, s?.toString().orEmpty())
                updateInputState()
            }
        })
        val inputRow = ui.row()
        input.layoutParams = LinearLayout.LayoutParams(
            0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f,
        )
        inputRow.addView(input)
        sendButton = ui.button("发送", primary = true) { submitInput() }
        inputRow.addView(sendButton, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.WRAP_CONTENT,
            LinearLayout.LayoutParams.WRAP_CONTENT,
        ).apply { marginStart = ui.dp(8) })
        inputCard.addView(inputRow)
        screen.root.addView(inputCard, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT,
        ).apply {
            marginStart = ui.dp(12)
            marginEnd = ui.dp(12)
            topMargin = ui.dp(8)
            bottomMargin = ui.dp(8)
        })

        AndroidNavigation.setContent(this, "assistant", screen.root)
        if (Build.VERSION.SDK_INT >= 33) {
            backCallback = OnBackInvokedCallback { goBack() }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(
                OnBackInvokedDispatcher.PRIORITY_DEFAULT, backCallback!!,
            )
        }
        if (selected != null) loadDraftFor(selected!!.key, currentSession)
        render()
    }

    private fun readIntentTarget(value: Intent?) {
        val endpoint = value?.getStringExtra(AssistantNotifier.EXTRA_ENDPOINT).orEmpty()
        val member = value?.getStringExtra(AssistantNotifier.EXTRA_MEMBER).orEmpty()
        val incarnation = value?.getStringExtra(AssistantNotifier.EXTRA_INCARNATION).orEmpty()
        if (endpoint.isBlank() || member.isBlank() || incarnation.isBlank()) return
        intentComputer = AssistantComputer(endpoint, member, incarnation, endpoint.take(10))
        intentSession = value?.getStringExtra(AssistantNotifier.EXTRA_SESSION)?.takeIf { it.isNotBlank() }
    }

    private fun computerJson(computer: AssistantComputer?): String? = computer?.let {
        JSONObject().put("endpoint", it.endpoint).put("member", it.member)
            .put("incarnation", it.incarnation).put("name", it.name).put("native", it.native).toString()
    }

    private fun parseComputer(value: String?): AssistantComputer? {
        if (value.isNullOrBlank()) return null
        return try {
            val json = JSONObject(value)
            val endpoint = json.optString("endpoint")
            val member = json.optString("member")
            val incarnation = json.optString("incarnation")
            if (endpoint.isBlank() || member.isBlank() || incarnation.isBlank()) null
            else AssistantComputer(endpoint, member, incarnation, json.optString("name"), json.optBoolean("native", true))
        } catch (_: Exception) {
            null
        }
    }

    private fun topMargin(top: Int) = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT,
    ).apply { topMargin = ui.dp(top) }

    private fun optionalText(value: JSONObject?, key: String): String =
        if (value == null || value.isNull(key)) "" else value.optString(key)

    private fun enabled(view: View, value: Boolean) {
        view.isEnabled = value
        view.alpha = if (value) 1f else .48f
    }

    private fun notice(message: String) {
        if (!isDestroyed) Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    private fun randomRequestId(): String = UUID.randomUUID().toString().replace("-", "")

    private fun statusFor(computer: AssistantComputer): ComputerStatus {
        if (!computer.native) return ComputerStatus("unsupported", "电脑端需要更新")
        return statuses[computer.key] ?: ComputerStatus("unknown", "检查中…")
    }

    private fun isConnectionRetry(computer: AssistantComputer?): Boolean {
        if (computer == null) return false
        val state = statusFor(computer).state
        return state == "offline" || state == "unknown"
    }

    private fun canActOnComputer(computer: AssistantComputer? = selected): Boolean =
        computer != null && statusFor(computer).state == "available"

    private fun sessionRetainedOffline(computer: AssistantComputer? = selected): Boolean =
        computer != null && currentSession != null && view != null && isConnectionRetry(computer)

    private fun inputPageAvailable(computer: AssistantComputer?): Boolean =
        canActOnComputer(computer) || sessionRetainedOffline(computer)

    private fun parseReply(raw: JSONObject): Reply {
        val response = raw.optJSONObject("response")
        if (response == null) {
            val code = optionalText(raw, "error").ifBlank { "internal" }
            val message = optionalText(raw, "message").ifBlank { "请求失败" }
            return Reply(null, code, message)
        }
        if (response.optString("status") == "ok") {
            return Reply(response.optJSONObject("result") ?: JSONObject(), "", "")
        }
        val error = response.optJSONObject("error")
        return Reply(null, optionalText(error, "code").ifBlank { "internal" },
            optionalText(error, "message").ifBlank { "请求失败" })
    }

    private fun call(
        computer: AssistantComputer,
        operation: JSONObject,
        requestId: String,
        timeoutMs: Long,
        done: (Reply) -> Unit,
    ) {
        val owner = service
        if (owner == null) {
            main.post { if (!isFinishing && !isDestroyed) done(Reply(null, "connection_closed", "服务尚未连接")) }
            return
        }
        val target = JSONObject().put("member", JSONObject()
            .put("endpoint", computer.endpoint)
            .put("member", computer.member)
            .put("incarnation", computer.incarnation))
        owner.assistantCall(target, operation, requestId, timeoutMs) { raw ->
            done(parseReply(raw))
        }
    }

    private fun updatePresence() {
        val computer = selected
        val nextVisible = visible && computer != null
        val leaving = AssistantPresence.update(
            nextVisible,
            if (nextVisible) computer!!.key else "",
            if (nextVisible) currentSession.orEmpty() else "",
        )
        if (leaving != null) notifier.flushSuppressed(leaving.computer, leaving.session)
    }

    private fun saveDraftNow(immediate: Boolean) {
        val target = activeDraftTarget ?: return
        if (!::input.isInitialized) return
        store.saveDraft(target, activeDraftSession, input.text.toString(), immediate)
    }

    private fun loadDraftFor(target: String, session: String?) {
        activeDraftTarget = target
        activeDraftSession = session
        if (!::input.isInitialized) return
        val pending = store.pending(target)
        val draft = store.draft(target, session)
        val text = when {
            draft.isNotEmpty() -> draft
            pending != null && pending.session == session -> pending.text
            else -> ""
        }
        loadingDraft = true
        input.setText(text)
        input.setSelection(text.length)
        loadingDraft = false
        updateInputState()
    }

    private fun updateInputState() {
        if (!::inputCard.isInitialized) return
        val computer = selected
        val pageAvailable = inputPageAvailable(computer)
        inputCard.visibility = if (pageAvailable) View.VISIBLE else View.GONE
        val hintText = if (currentSession != null) "继续对话" else "开始新的中控会话"
        if (input.hint?.toString() != hintText) input.hint = hintText
        val state = optionalText(view, "state")
        val blocked = assistantSendBlocked(state)
        val blockedHint = assistantSendBlockedHint(state)
        if (sendHint.text.toString() != blockedHint) sendHint.text = blockedHint
        sendHint.visibility = if (blockedHint.isEmpty()) View.GONE else View.VISIBLE
        if (input.isEnabled != pageAvailable) input.isEnabled = pageAvailable
        val hasText = input.text.toString().trim().isNotEmpty()
        val sendEnabled = canActOnComputer(computer) && actionBusy == null &&
            decisionPending == null && !blocked && hasText
        if (sendButton.isEnabled != sendEnabled) sendButton.isEnabled = sendEnabled
        sendButton.alpha = if (sendEnabled) 1f else .48f
    }

    private fun isScrollAtBottom(): Boolean = !scroll.canScrollVertically(1)

    private fun scrollToBottom() {
        scroll.post {
            if (isFinishing || isDestroyed) return@post
            val content = scroll.getChildAt(0) ?: return@post
            scroll.scrollTo(0, content.height)
        }
    }

    private fun scrollToTop() {
        scroll.post { if (!isFinishing && !isDestroyed) scroll.scrollTo(0, 0) }
    }

    private fun sessionTitle(session: String): String {
        val fromView = view?.takeIf { optionalText(it, "id") == session }
            ?.let { optionalText(it, "title") }.orEmpty()
        val fromList = sessions.find { optionalText(it, "id") == session }
            ?.let { optionalText(it, "title") }.orEmpty()
        return fromView.ifBlank { fromList }.ifBlank { if (view == null) "读取中…" else "会话" }
    }

    private fun pendingForSelected(): AssistantPending? = selected?.let { store.pending(it.key) }

    private fun updateEarlierView() {
        val text = when {
            eventsOverflow -> "更早的记录请在电脑上查看"
            eventsEarlier -> "只显示最近的消息。"
            else -> ""
        }
        if (earlierShown != text) {
            earlierShown = text
            earlierView.text = text
        }
        earlierView.visibility = if (text.isEmpty()) View.GONE else View.VISIBLE
    }

    private fun updateDraftView() {
        val text = if (serverDraft.isBlank()) "" else {
            val label = if (draftTruncated) "正在生成（内容已截断）" else "正在生成"
            "$label\n$serverDraft"
        }
        draftCard.visibility = if (text.isEmpty()) View.GONE else View.VISIBLE
        if (draftShown != text) {
            draftShown = text
            draftView.text = text
        }
    }

    private fun eventBody(event: JSONObject): String {
        val text = optionalText(event, "text")
        val note = optionalText(event, "note")
        return buildString {
            if (note.isNotBlank()) append(note).append('\n')
            append(text)
            if (event.optBoolean("truncated")) append("\n（内容已截断）")
        }
    }

    private fun isOwnPhoneMessage(event: JSONObject): Boolean {
        if (optionalText(event, "kind") != "status") return false
        val name = localName.trim()
        if (name.isEmpty()) return false
        return optionalText(event, "text").trim() == "由手机「$name」发来消息"
    }

    private fun assistantMarkdownText(event: JSONObject): CharSequence {
        val text = optionalText(event, "text")
        val note = optionalText(event, "note")
        val parsed = assistantMarkdown(text)
        val prefix = if (note.isNotBlank()) "$note\n" else ""
        val suffix = if (event.optBoolean("truncated")) "\n（内容已截断）" else ""
        val full = prefix + parsed.text + suffix
        if (parsed.spans.isEmpty()) return full
        return try {
            val spannable = SpannableString(full)
            val shift = prefix.length
            for (span in parsed.spans) {
                val start = (shift + span.start).coerceIn(0, full.length)
                val end = (shift + span.end).coerceIn(start, full.length)
                if (start >= end) continue
                when (span.style) {
                    AssistantMarkdownStyle.Bold, AssistantMarkdownStyle.Heading ->
                        spannable.setSpan(
                            StyleSpan(Typeface.BOLD), start, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
                        )
                    AssistantMarkdownStyle.InlineCode, AssistantMarkdownStyle.CodeBlock -> {
                        spannable.setSpan(
                            TypefaceSpan("monospace"), start, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
                        )
                        spannable.setSpan(
                            BackgroundColorSpan(ui.colors.soft), start, end, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE,
                        )
                    }
                }
            }
            spannable
        } catch (_: Exception) {
            full
        }
    }

    private fun appendEventRow(event: JSONObject): EventRow? {
        if (isOwnPhoneMessage(event)) return null
        val kind = optionalText(event, "kind")
        val wrapper = ui.column()
        when (kind) {
            "user" -> {
                val bubble = ui.text(eventBody(event), 15f, ui.colors.text).apply {
                    setTextIsSelectable(true)
                    background = ui.rounded(ui.colors.soft, 14)
                    setPadding(ui.dp(12), ui.dp(9), ui.dp(12), ui.dp(9))
                    maxWidth = (resources.displayMetrics.widthPixels * 0.85f).toInt()
                }
                bubble.layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply { gravity = Gravity.END }
                wrapper.addView(bubble)
            }
            "assistant" -> wrapper.addView(ui.text("", 15f, ui.colors.text).apply {
                setTextIsSelectable(true)
                text = assistantMarkdownText(event)
            })
            else -> wrapper.addView(ui.text(eventBody(event), 13f, ui.colors.secondary).apply {
                setTextIsSelectable(true)
            })
        }
        hubSession(event.optJSONObject("session"))?.let { row ->
            val computer = selected
            val session = currentSession
            if (computer != null && session != null) row.task?.let { HubOrigins.remember(it.id, HubOrigins.Origin(computer, session)) }
            wrapper.addView(sessionLink(row))
        }
        val first = eventsCard.childCount == 0
        eventsCard.addView(wrapper, if (first) topMargin(0) else topMargin(if (kind == "user" || kind == "assistant") 10 else 6))
        eventsCard.visibility = View.VISIBLE
        return EventRow(wrapper)
    }

    private fun sessionLink(row: AgentSession) =
        ui.link("打开 ${agentName(row.provider)} 会话") { startActivity(SessionActivity.intent(this, row)) }

    private fun rebuildEventRows() {
        if (!::eventsCard.isInitialized) return
        eventRows.clear()
        eventsCard.removeAllViews()
        for (event in events) eventRows.add(appendEventRow(event))
        eventsCard.visibility = if (eventRows.any { it != null }) View.VISIBLE else View.GONE
    }

    private fun trimEvents() {
        while (events.size > 200) {
            events.removeAt(0)
            val row = eventRows.removeAt(0)
            if (row != null) eventsCard.removeView(row.wrapper)
            eventsOverflow = true
        }
    }

    private fun applyEvents(result: JSONObject, reset: Boolean) {
        if (reset) {
            events.clear()
            eventRows.clear()
            eventsEarlier = false
            eventsOverflow = false
            eventsCard.removeAllViews()
            eventsCard.visibility = View.GONE
        }
        if (result.optBoolean("earlier")) eventsEarlier = true
        val incoming = result.optJSONArray("events")
        if (incoming != null) {
            for (index in 0 until incoming.length()) {
                val event = incoming.optJSONObject(index) ?: continue
                events.add(event)
                eventRows.add(appendEventRow(event))
            }
        }
        trimEvents()
        updateEarlierView()
    }

    private fun clearViewState() {
        viewGeneration += 1
        pollBusy = false
        refreshRequested = false
        events = mutableListOf()
        eventRows.clear()
        eventsEarlier = false
        eventsOverflow = false
        if (::eventsCard.isInitialized) {
            eventsCard.removeAllViews()
            eventsCard.visibility = View.GONE
        }
        if (::earlierView.isInitialized) {
            earlierShown = ""
            earlierView.text = ""
            earlierView.visibility = View.GONE
        }
        if (::uncertainView.isInitialized) {
            uncertainShown = ""
            uncertainView.text = ""
            uncertainView.visibility = View.GONE
        }
        view = null
        viewError = null
        serverDraft = ""
        draftTruncated = false
        viewAfter = 0L
        knownVersion = null
        pendingScrollToBottom = false
        if (::draftCard.isInitialized) {
            draftCard.visibility = View.GONE
            draftShown = ""
            if (::draftView.isInitialized) draftView.text = ""
        }
        waitsRenderKey = ""
        approvalRenderKey = ""
        statusRenderKey = ""
        pendingRenderKey = ""
        uncertainShown = ""
    }

    private fun invalidateViewCalls() {
        viewGeneration += 1
        pollBusy = false
        refreshRequested = false
    }

    /** The user stopped this phone's own connection, so the computer is not the thing to check. */
    private fun phoneStopped() = optionalText(snapshot.optJSONObject("android_runtime"), "phase") in setOf("stopping", "stopped")

    private fun unavailableText(computer: AssistantComputer): String {
        val status = statusFor(computer)
        if (phoneStopped() && status.state in setOf("offline", "unknown")) {
            return "手机已停止连接织域，请在「设备」页点「连接节点」"
        }
        return when (status.state) {
            "unknown" -> "正在检查这台电脑是否可用…"
            "denied" -> "这台电脑还没有允许本手机使用中控，请在电脑的 设置 → 中控 AI → 手机 中开启"
            "unsupported" -> "电脑端需要更新"
            "not_ready" -> {
                val base = status.message.ifBlank { "电脑端中控尚未配置" }
                if (base.contains("设置")) base else "$base，请在电脑的「设置 → 中控 AI」里完成配置"
            }
            "offline" -> status.message.ifBlank { "无法连接这台电脑，请确认电脑在线且织域正在运行" }
            else -> status.message.ifBlank { "这台电脑暂时不可用" }
        }
    }

    private fun statusSummary(computer: AssistantComputer): String {
        val status = statusFor(computer)
        return when (status.state) {
            "available" -> if (status.message.isBlank()) "可用" else "可用 · ${status.message}"
            "unknown" -> "检查中…"
            "unsupported" -> "电脑端需要更新"
            "denied" -> "未获准使用中控"
            "not_ready" -> "中控未配置"
            "offline" -> "无法连接"
            else -> status.message.ifBlank { "无法连接" }
        }
    }

    private fun unavailableHint(): String? {
        if (computers.isEmpty()) return null
        val states = computers.map { statusFor(it) }
        if (states.any { it.state == "available" } || states.any { it.state == "unknown" }) return null
        val parts = linkedSetOf<String>()
        if (states.any { it.state == "denied" }) parts.add("这台电脑还没有允许本手机使用中控，请在电脑的 设置 → 中控 AI → 手机 中开启")
        if (states.any { it.state == "unsupported" }) parts.add("电脑端需要更新")
        if (states.any { it.state == "not_ready" }) parts.add("电脑端中控尚未配置")
        if (parts.isEmpty()) parts.add("这台电脑还没有允许本手机使用中控，请在电脑的 设置 → 中控 AI → 手机 中开启")
        return parts.joinToString("；")
    }

    private fun connectionNotice(): Pair<String, String>? {
        val runtime = snapshot.optJSONObject("android_runtime") ?: return null
        val permissions = snapshot.optJSONObject("permissions")
        if (permissions != null) {
            val granted = permissions.optBoolean("notifications_granted", true)
            val enabled = permissions.optBoolean("notifications_enabled", true)
            val channel = !permissions.has("assistant_channel_enabled") || permissions.optBoolean("assistant_channel_enabled")
            if (!granted || !enabled) return "通知权限未开启，点按去开启通知权限" to "notifications"
            if (!channel) return "中控通知已关闭，点按去开启通知权限" to "notifications"
        }
        if (!runtime.optBoolean("continuous_requested")) {
            return "离开页面后可能收不到通知，可以在设置里开启持续连接" to "continuous"
        }
        return null
    }

    private fun openNotificationSettings() {
        runCatching {
            startActivity(Intent(AndroidSettings.ACTION_APP_NOTIFICATION_SETTINGS)
                .putExtra(AndroidSettings.EXTRA_APP_PACKAGE, packageName))
        }.onFailure { notice("无法打开系统通知设置") }
    }

    private fun openSettingsPage() {
        startActivity(Intent(this, SettingsActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP))
        finish()
        overridePendingTransition(0, 0)
    }

    private fun renderComputerSection() {
        val computer = selected
        val title = computer?.name?.ifBlank { computer.endpoint.take(10) } ?: "选择电脑"
        val subtitle = if (computer == null) {
            if (computers.isEmpty()) "没有可选的电脑" else "${computers.size} 台电脑"
        } else statusSummary(computer)
        val hint = if (computer != null) {
            val status = statusFor(computer)
            if (status.state == "available" || status.state == "unknown") unavailableHint() else unavailableText(computer)
        } else unavailableHint()
        val notice = connectionNotice()
        val key = buildString {
            append(title).append('|').append(subtitle).append('|').append(computers.size).append('|')
            for (row in computers) {
                val status = statusFor(row)
                append(row.key).append(':').append(row.name).append(':')
                    .append(status.state).append(':').append(status.message).append(',')
            }
            append('|').append(hint).append('|').append(notice?.first).append(':').append(notice?.second)
        }
        if (key == computerRenderKey) return
        computerRenderKey = key
        computerSection.removeAllViews()
        computerSection.addView(ui.sectionTitle("电脑"))
        val card = ui.card(14)
        val selector = ui.actionRow(title, subtitle, "computer") { chooseComputer() }
        selector.title.maxLines = 1
        selector.title.ellipsize = TextUtils.TruncateAt.END
        card.addView(selector.view)
        if (computers.isEmpty()) {
            card.addView(ui.text("加入织域后，可在这里选择一台电脑使用中控。", 13f, ui.colors.secondary), topMargin(8))
        }
        if (hint != null) card.addView(ui.text(hint, 13f, ui.colors.warning), topMargin(8))
        if (notice != null) {
            val row = ui.actionRow(notice.first, null, "bell") {
                if (notice.second == "notifications") openNotificationSettings() else openSettingsPage()
            }
            card.addView(row.view, topMargin(8))
        }
        computerSection.addView(card)
    }

    private fun showComputerProblem(computer: AssistantComputer) {
        val title = computer.name.ifBlank { computer.endpoint.take(10) }
        val message = when (statusFor(computer).state) {
            "unknown" -> "正在检查这台电脑是否可用。请稍候，检查完成后再试。"
            "unsupported" -> "电脑端需要更新。请在电脑上升级织域后再试。"
            "denied" -> "这台电脑还没有允许本手机使用中控，请在电脑的 设置 → 中控 AI → 手机 中开启"
            else -> unavailableText(computer)
        }
        AlertDialog.Builder(this).setTitle(title)
            .setMessage(message)
            .setPositiveButton("知道了", null)
            .show()
    }

    private fun updateChooserRows() {
        val body = chooserBody ?: return
        if (chooserDialog?.isShowing != true) return
        body.removeAllViews()
        computers.forEachIndexed { index, computer ->
            if (index > 0) body.addView(ui.divider())
            val status = statusFor(computer)
            val subtitle = if (status.state == "available") statusSummary(computer) else unavailableText(computer)
            val current = if (selected?.key == computer.key) "当前" else null
            val row = ui.actionRow(computer.name.ifBlank { computer.endpoint.take(10) }, subtitle, "computer", current) {
                if (statusFor(computer).state == "available") {
                    chooserDialog?.dismiss()
                    selectComputer(computer)
                } else {
                    showComputerProblem(computer)
                }
            }
            body.addView(row.view)
        }
    }

    private fun chooseComputer() {
        if (computers.isEmpty()) {
            notice("没有可选的电脑")
            return
        }
        if (chooserDialog?.isShowing != true) {
            val body = ui.column(4)
            val dialog = ui.sheet("选择电脑", body)
            chooserBody = body
            chooserDialog = dialog
            dialog.setOnDismissListener {
                if (chooserDialog === dialog) {
                    chooserDialog = null
                    chooserBody = null
                }
            }
        }
        updateChooserRows()
        probeForChooser()
    }

    private fun renderListSection() {
        val canAct = canActOnComputer()
        val key = buildString {
            append(sessions.toString()).append('|').append(nextBefore).append('|').append(listError)
                .append('|').append(actionBusy).append('|').append(pollBusy).append('|').append(canAct)
        }
        if (key == listRenderKey) return
        listRenderKey = key
        listSection.removeAllViews()
        listSection.addView(ui.sectionTitle("会话"))
        if (listError != null) listSection.addView(ui.text(listError.orEmpty(), 13f, ui.colors.danger))
        if (sessions.isEmpty()) {
            listSection.addView(ui.text("还没有会话，在下方输入开始新的中控。", 14f, ui.colors.secondary))
            return
        }
        val card = ui.card(0)
        sessions.forEachIndexed { index, row ->
            if (index > 0) card.addView(ui.divider())
            val title = optionalText(row, "title").ifBlank { "未命名会话" }
            val parts = mutableListOf<String>()
            parts.add(assistantStateLabel(optionalText(row, "state")))
            if (row.optBoolean("waiting_problem")) parts.add("等待需处理")
            else if (row.optInt("waiting") > 0) parts.add("等待 ${row.optInt("waiting")} 项")
            if (row.optBoolean("uncertain")) parts.add("结果待核对")
            val item = ui.actionRow(title, parts.joinToString(" · "), "text") {
                if (canActOnComputer()) openSession(optionalText(row, "id"))
                else notice("连接中断，恢复后再打开")
            }
            item.title.maxLines = 2
            item.title.ellipsize = TextUtils.TruncateAt.END
            card.addView(item.view)
        }
        listSection.addView(card, topMargin(8))
        if (nextBefore != null) {
            val more = ui.button("加载更早会话") { loadMoreList() }
            enabled(more, actionBusy == null && !pollBusy && canAct)
            listSection.addView(more, topMargin(10))
        }
    }

    private fun renderPendingSection(container: LinearLayout, pending: AssistantPending?, sessionMode: Boolean) {
        val show = pending != null
        val sameSession = pending != null && pending.session == currentSession
        val sending = actionBusy == "send"
        val canAct = canActOnComputer()
        val auto = pending != null && assistantPendingCanAutoRetry(pending.firstSentAt, System.currentTimeMillis())
        val mode = if (sessionMode) "s|${currentSession.orEmpty()}" else "l"
        val key = "$mode|$show|$sameSession|$sending|$canAct|${pending?.target}|${pending?.session}|${pending?.text}|${pending?.requestId}|${pending?.firstSentAt}|$auto|$actionBusy|$decisionPending"
        if (key == pendingRenderKey) return
        pendingRenderKey = key
        container.removeAllViews()
        container.visibility = if (show && pending != null) View.VISIBLE else View.GONE
        if (!show || pending == null) return
        val card = ui.card(14)
        val label = when {
            sending -> "正在发送"
            !sameSession -> "另一个会话的消息没有确认送达"
            auto -> "上一条消息结果未确认，将自动重发"
            else -> "上一条消息没有确认送达"
        }
        card.addView(ui.text(label, 14f, ui.colors.warning, true))
        card.addView(ui.text(pending.text, 14f).apply { setTextIsSelectable(true) }, topMargin(8))
        if (!sending) {
            val blocked = actionBusy != null || decisionPending != null || !canAct
            val retry = ui.button("重发", primary = true) { retryPending(pending) }
            enabled(retry, !blocked)
            card.addView(retry, topMargin(10))
            val abandon = ui.button("放弃", danger = true) { abandonPending(pending) }
            enabled(abandon, !blocked)
            card.addView(abandon, topMargin(8))
        }
        container.addView(card, topMargin(8))
    }

    private fun renderWaits(form: JSONObject?) {
        val waits = form?.optJSONArray("waits")
        val canAct = canActOnComputer()
        val key = "${currentSession.orEmpty()}|${waits?.toString() ?: "null"}|$actionBusy|$decisionPending|$canAct"
        if (key == waitsRenderKey) return
        waitsRenderKey = key
        waitsSection.removeAllViews()
        if (waits == null || waits.length() == 0) {
            waitsSection.visibility = View.GONE
            return
        }
        waitsSection.visibility = View.VISIBLE
        waitsSection.addView(ui.sectionTitle("等待条件"))
        val card = ui.card(0)
        for (index in 0 until waits.length()) {
            val wait = waits.optJSONObject(index) ?: continue
            if (index > 0) card.addView(ui.divider())
            val column = ui.column(14)
            column.addView(ui.text(optionalText(wait, "detail").ifBlank { "等待条件" }, 15f, bold = true))
            val problem = optionalText(wait, "problem")
            if (problem.isNotBlank()) column.addView(ui.text(problem, 13f, ui.colors.danger), topMargin(6))
            val waitNotice = optionalText(wait, "notice")
            if (waitNotice.isNotBlank()) column.addView(ui.text(waitNotice, 13f, ui.colors.warning), topMargin(6))
            if (wait.optBoolean("stale")) {
                column.addView(ui.badge("已失效，请在电脑上处理", "warning"), topMargin(8))
            }
            if (wait.optBoolean("truncated")) {
                column.addView(ui.text("内容已截断", 12f, ui.colors.muted), topMargin(4))
            }
            hubSession(wait.optJSONObject("session"))?.let { column.addView(sessionLink(it)) }
            val ticket = optionalText(wait, "ticket")
            val cancel = ui.button("取消等待") { unwait(ticket) }
            enabled(cancel, actionBusy == null && decisionPending == null && canAct && ticket.isNotBlank())
            column.addView(cancel, topMargin(10))
            card.addView(column)
        }
        waitsSection.addView(card, topMargin(8))
    }

    private fun plainJson(value: Any?): Any? = when {
        value == null || value == JSONObject.NULL -> null
        value is JSONObject -> {
            val result = LinkedHashMap<String, Any?>()
            val keys = value.keys()
            while (keys.hasNext()) {
                val key = keys.next()
                result[key] = plainJson(value.opt(key))
            }
            result
        }
        value is JSONArray -> (0 until value.length()).map { plainJson(value.opt(it)) }
        value is String || value is Number || value is Boolean -> value
        else -> value.toString()
    }

    private fun buildApproval(approval: JSONObject) {
        approvalSection.visibility = View.VISIBLE
        approvalSection.addView(ui.sectionTitle("待确认操作"))
        val card = ui.card(16)
        card.addView(ui.badge("需要确认", "warning"))
        val description = optionalText(approval, "description").ifBlank { optionalText(approval, "operation") }
        card.addView(ui.text(description, 16f, bold = true), topMargin(10))
        card.addView(ui.text("操作：${optionalText(approval, "operation")}", 13f, ui.colors.secondary), topMargin(6))
        val devicesJson = approval.optJSONArray("devices")
        val devices = mutableListOf<String>()
        if (devicesJson != null) {
            for (index in 0 until devicesJson.length()) {
                val value = devicesJson.optString(index)
                if (value.isNotBlank()) devices.add(value)
            }
        }
        card.addView(ui.text("设备：${assistantDevicesLabel(devices)}", 13f, ui.colors.secondary), topMargin(6))
        val tooLarge = approval.optBoolean("too_large")
        if (tooLarge) {
            card.addView(ui.text("参数过大，请在电脑上确认。", 13f, ui.colors.danger), topMargin(6))
        } else {
            val params = approval.opt("params")
            val rendered = if (params == null || params == JSONObject.NULL) "" else assistantFormatParams(plainJson(params))
            if (rendered.isNotBlank()) {
                card.addView(ui.text("参数", 13f, ui.colors.secondary, true), topMargin(10))
                card.addView(ui.text(rendered, 12f).apply {
                    typeface = Typeface.MONOSPACE
                    setTextIsSelectable(true)
                }, topMargin(4))
            }
        }
        val ticket = optionalText(approval, "ticket")
        val disabled = decisionPending != null || actionBusy != null || !canActOnComputer()
        if (!tooLarge) {
            val allow = ui.button("允许一次", primary = true) { decide(ticket, true) }
            enabled(allow, !disabled && ticket.isNotBlank())
            card.addView(allow, topMargin(12))
        }
        val deny = ui.button("拒绝", danger = true) { decide(ticket, false) }
        enabled(deny, !disabled && ticket.isNotBlank())
        card.addView(deny, topMargin(8))
        approvalSection.addView(card)
    }

    private fun renderApproval(form: JSONObject?) {
        val approval = form?.optJSONObject("approval")
        val canAct = canActOnComputer()
        val key = "${currentSession.orEmpty()}|${approval?.toString() ?: "null"}|$actionBusy|$decisionPending|$canAct"
        if (key == approvalRenderKey) return
        approvalRenderKey = key
        approvalSection.removeAllViews()
        if (approval == null) {
            approvalSection.visibility = View.GONE
            return
        }
        buildApproval(approval)
    }

    private fun renderStatus(form: JSONObject?) {
        val state = optionalText(form, "state")
        val sessionError = optionalText(form, "error")
        val errorText = sessionError.ifBlank {
            if (canActOnComputer()) viewError.orEmpty() else ""
        }
        val canAnswer = form != null && form.optBoolean("can_answer")
        val canAct = canActOnComputer()
        val key = "${currentSession.orEmpty()}|${form != null}|$state|$errorText|$canAnswer|$actionBusy|$decisionPending|$canAct"
        if (key == statusRenderKey) return
        statusRenderKey = key
        statusSection.removeAllViews()
        var hasContent = false
        if (errorText.isNotBlank()) {
            statusSection.addView(ui.text(errorText, 14f, ui.colors.danger))
            hasContent = true
        }
        if (form != null) {
            val blocked = actionBusy != null || decisionPending != null || !canAct
            if (state in setOf("Running", "WaitingModel", "WaitingTool", "WaitingUser", "Recovering", "Paused")) {
                val stop = ui.button("停止", danger = true) {
                    sessionAction("stop", JSONObject().put("method", "assistant.stop").put("session", currentSession))
                }
                enabled(stop, !blocked)
                statusSection.addView(stop, topMargin(if (hasContent) 8 else 0))
                hasContent = true
            }
            if (state == "Paused") {
                val resume = ui.button("继续", primary = true) {
                    sessionAction("resume", JSONObject().put("method", "assistant.resume").put("session", currentSession))
                }
                enabled(resume, !blocked)
                statusSection.addView(resume, topMargin(if (hasContent) 8 else 0))
                hasContent = true
            }
            if (canAnswer) {
                val answer = ui.button("根据已有结果回答", primary = true) {
                    sessionAction("answer", JSONObject().put("method", "assistant.answer").put("session", currentSession))
                }
                enabled(answer, !blocked)
                statusSection.addView(answer, topMargin(if (hasContent) 8 else 0))
                hasContent = true
            }
        }
        statusSection.visibility = if (hasContent) View.VISIBLE else View.GONE
    }

    private fun updateUncertainView(form: JSONObject?) {
        val text = optionalText(form, "uncertain")
        if (uncertainShown != text) {
            uncertainShown = text
            uncertainView.text = text
        }
        uncertainView.visibility = if (text.isBlank()) View.GONE else View.VISIBLE
    }

    private fun renderSessionSections() {
        updateEarlierView()
        updateDraftView()
        renderPendingSection(pendingSection, pendingForSelected(), true)
        val form = view
        updateUncertainView(form)
        renderWaits(form)
        renderApproval(form)
        renderStatus(form)
    }

    private fun updatePageHeader(showSession: Boolean, computer: AssistantComputer?, session: String?) {
        val sessionMode = showSession && computer != null && session != null
        val title = if (showSession && session != null) sessionTitle(session) else "中控"
        val subtitle = if (showSession && computer != null && session != null) {
            val name = computer.name.ifBlank { computer.endpoint.take(10) }
            val status = statusFor(computer).state
            val state = optionalText(view, "state")
            when {
                status == "offline" || status == "unknown" -> "$name · 连接中断，正在重试"
                view == null || state.isBlank() -> "$name · 读取中…"
                else -> "$name · ${assistantSubtitleState(state)}"
            }
        } else "在手机上使用电脑中控"
        if (pageTitleSessionStyle != sessionMode) {
            pageTitleSessionStyle = sessionMode
            if (sessionMode) {
                pageTitle.textSize = 18f
                pageTitle.maxLines = 2
                pageTitle.ellipsize = TextUtils.TruncateAt.END
            } else {
                pageTitle.textSize = 24f
                pageTitle.maxLines = Int.MAX_VALUE
                pageTitle.ellipsize = null
            }
        }
        if (pageTitleShown != title) {
            pageTitleShown = title
            pageTitle.text = title
        }
        if (pageSubtitleShown != subtitle) {
            pageSubtitleShown = subtitle
            pageSubtitle?.text = subtitle
        }
    }

    private fun render(wasAtBottom: Boolean? = null) {
        if (isFinishing || isDestroyed || !::dynamic.isInitialized) return
        val computer = selected
        val status = if (computer != null) statusFor(computer).state else ""
        val available = status == "available"
        val retrying = status == "offline" || status == "unknown"
        val session = currentSession
        val keepSession = retrying && computer != null && session != null && view != null
        val showSession = computer != null && session != null && (available || keepSession)
        val keepList = retrying && computer != null && session == null && listLoaded
        val showList = computer != null && session == null && (available || keepList)
        val atBottom = if (showSession) (wasAtBottom ?: isScrollAtBottom()) else false
        val previousMode = lastPageMode
        val mode = when {
            showSession -> "session"
            showList -> "list"
            else -> "computer"
        }
        lastPageMode = mode
        updateInputState()
        computerSection.visibility = if (showSession) View.GONE else View.VISIBLE
        if (!showSession) renderComputerSection()
        updatePageHeader(showSession, computer, session)
        listSection.visibility = if (showList) View.VISIBLE else View.GONE
        listPendingSection.visibility = if (showList) View.VISIBLE else View.GONE
        sessionSection.visibility = if (showSession) View.VISIBLE else View.GONE
        if (showList && computer != null) {
            renderListSection()
            renderPendingSection(listPendingSection, store.pending(computer.key), false)
        }
        if (showSession && session != null) {
            renderSessionSections()
        }
        if (showSession) {
            val force = pendingScrollToBottom && (view != null || events.isNotEmpty())
            if (force) pendingScrollToBottom = false
            if (atBottom || force) scrollToBottom()
        } else if (showList && previousMode != "list") {
            scrollToTop()
        }
    }

    private fun classify(reply: Reply): ComputerStatus {
        if (reply.ok) {
            val result = reply.result ?: JSONObject()
            return if (result.optBoolean("available")) {
                ComputerStatus("available", optionalText(result, "model"))
            } else {
                ComputerStatus("not_ready", optionalText(result, "missing").ifBlank { "电脑端中控尚未配置" })
            }
        }
        return errorStatus(reply) ?: ComputerStatus("offline", reply.message.ifBlank { "无法连接这台电脑" })
    }

    private fun errorStatus(reply: Reply): ComputerStatus? = when (reply.code) {
        "permission_denied" -> ComputerStatus("denied",
            "这台电脑还没有允许本手机使用中控，请在电脑的 设置 → 中控 AI → 手机 中开启")
        "unsupported_capability", "unsupported_protocol" -> ComputerStatus("unsupported", "电脑端需要更新")
        "connection_closed", "deadline_exceeded", "service_stopped", "invalid_response" ->
            ComputerStatus("offline", "无法连接这台电脑，请确认电脑在线且织域正在运行")
        "member_revoked" -> ComputerStatus("offline", "这台电脑已不在当前织域中")
        else -> null
    }

    private fun noteComputerFailure(computer: AssistantComputer, reply: Reply): ComputerStatus? {
        val status = errorStatus(reply) ?: return null
        statuses[computer.key] = status
        updateChooserRows()
        return status
    }

    private fun resetProbe() {
        probeGeneration += 1
        probeQueue.clear()
        probeFallback = emptyList()
        probing = false
    }

    private fun startProbe(first: List<AssistantComputer>, fallback: List<AssistantComputer> = emptyList()) {
        resetProbe()
        val generation = probeGeneration
        probeQueue.addAll(first)
        probeFallback = fallback
        probeNext(generation)
    }

    private fun probeForCurrentSelection() {
        val native = computers.filter { it.native }
        val chosen = selected?.let { current -> native.find { it.key == current.key } }
        if (chosen != null) {
            val chosenKey = chosen.key
            startProbe(listOf(chosen), native.filter { it.key != chosenKey })
        } else {
            startProbe(native)
        }
    }

    private fun probeForChooser() {
        val native = computers.filter { it.native }
        val chosen = selected?.let { current -> native.find { it.key == current.key } }
        val first = if (chosen != null) {
            val chosenKey = chosen.key
            listOf(chosen) + native.filter { it.key != chosenKey }
        } else native
        startProbe(first)
    }

    private fun probeNext(generation: Long) {
        if (generation != probeGeneration) return
        if (probing) return
        if (probeQueue.isEmpty()) {
            autoSelectIfNeeded()
            updateChooserRows()
            if (selected == null && visible) schedulePoll(15_000)
            return
        }
        if (service == null) return
        val next = probeQueue.removeFirst()
        probing = true
        call(next, JSONObject().put("method", "assistant.status"), randomRequestId(), 8_000) { reply ->
            if (generation != probeGeneration) return@call
            probing = false
            if (!isFinishing && !isDestroyed) {
                statuses[next.key] = classify(reply)
                var justSelected = false
                if (selected == null) {
                    autoSelectIfNeeded()
                    justSelected = selected != null
                    if (justSelected) {
                        probeQueue.clear()
                        probeFallback = emptyList()
                    }
                } else if (next.key == selected?.key && statuses[next.key]?.state != "available" && probeFallback.isNotEmpty()) {
                    val fallback = probeFallback
                    probeFallback = emptyList()
                    for (item in fallback) {
                        if (probeQueue.none { it.key == item.key }) probeQueue.addLast(item)
                    }
                } else if (next.key == selected?.key && statuses[next.key]?.state == "available") {
                    probeFallback = emptyList()
                }
                updateChooserRows()
                if (probeQueue.isEmpty()) {
                    val computer = selected
                    if (computer != null && statusFor(computer).state == "available" && visible && !justSelected) {
                        startSelectedWork()
                    } else if (computer != null && statusFor(computer).state != "available" && computer.native && visible) {
                        schedulePoll(15_000)
                    } else if (selected == null && visible) {
                        schedulePoll(15_000)
                    }
                }
                render()
                probeNext(generation)
            }
        }
    }

    private fun autoSelectIfNeeded() {
        if (selected != null) return
        val choice = computers.firstOrNull { it.native && statuses[it.key]?.state == "available" } ?: return
        selectComputer(choice)
    }

    private fun selectComputer(computer: AssistantComputer, session: String? = null) {
        if (actionBusy == "send") {
            notice("消息正在发送，请稍候")
            return
        }
        saveDraftNow(false)
        val same = selected?.key == computer.key
        if (!same) {
            selected = computer
            store.saveSelected(computer)
            currentSession = null
            sessions = emptyList()
            nextBefore = null
            listError = null
            loadedEarlier = false
            listLoaded = false
            listRenderKey = ""
            clearViewState()
        }
        if (session != null) {
            currentSession = session
            clearViewState()
            pendingScrollToBottom = true
        }
        updatePresence()
        loadDraftFor(computer.key, currentSession)
        main.removeCallbacks(pollTask)
        render()
        if (visible && service != null) {
            if (statusFor(computer).state == "available") {
                startSelectedWork()
            } else if (computer.native && statuses[computer.key] == null) {
                probeForCurrentSelection()
            }
        }
    }

    private fun openSession(id: String) {
        if (id.isBlank()) return
        val computer = selected ?: return
        if (actionBusy == "send") {
            notice("消息正在发送，请稍候")
            return
        }
        saveDraftNow(false)
        currentSession = id
        updatePresence()
        clearViewState()
        pendingScrollToBottom = true
        loadDraftFor(computer.key, id)
        main.removeCallbacks(pollTask)
        render()
        if (visible && service != null && statusFor(computer).state == "available") startSelectedWork()
    }

    private fun closeSession() {
        val computer = selected ?: return
        if (actionBusy == "send") {
            notice("消息正在发送，请稍候")
            return
        }
        saveDraftNow(false)
        currentSession = null
        updatePresence()
        clearViewState()
        loadDraftFor(computer.key, null)
        main.removeCallbacks(pollTask)
        render()
        if (visible && service != null && statusFor(computer).state == "available") startSelectedWork()
    }

    private fun goBack() {
        if (currentSession != null) closeSession() else finish()
    }

    @Deprecated("Compatibility with Android 12 and earlier")
    override fun onBackPressed() { goBack() }

    private fun isRecreatingPage(): Boolean = isChangingConfigurations || recreating

    private fun startSelectedWork() {
        val computer = selected ?: return
        if (!visible || service == null || statusFor(computer).state != "available") return
        if (pollBusy || actionBusy != null || decisionPending != null) {
            schedulePoll(500)
            return
        }
        main.removeCallbacks(pollTask)
        val pending = store.pending(computer.key)
        if (pending != null && assistantPendingCanAutoRetry(pending.firstSentAt, System.currentTimeMillis())) {
            actionBusy = "send"
            render()
            sendPending(pending, computer)
            return
        }
        if (currentSession != null) fetchView() else loadList(null)
    }

    private fun schedulePoll(delay: Long) {
        main.removeCallbacks(pollTask)
        if (!visible || service == null) return
        if (selected == null && computers.isEmpty()) return
        main.postDelayed(pollTask, delay)
    }

    private fun pollNow() {
        if (!visible || service == null) return
        val computer = selected
        if (computer == null) {
            if (computers.isNotEmpty() && !probing) probeForCurrentSelection()
            schedulePoll(15_000)
            return
        }
        if (statusFor(computer).state != "available") {
            if (computer.native) {
                if (!probing) {
                    val chosen = computers.find { it.key == computer.key && it.native }
                    if (chosen != null) startProbe(listOf(chosen)) else probeForCurrentSelection()
                }
                schedulePoll(15_000)
            }
            return
        }
        if (pollBusy) return
        if (actionBusy != null || decisionPending != null) {
            schedulePoll(1000)
            return
        }
        val pending = store.pending(computer.key)
        val now = System.currentTimeMillis()
        if (pending != null && assistantPendingCanAutoRetry(pending.firstSentAt, now)) {
            actionBusy = "send"
            render()
            sendPending(pending, computer)
            return
        }
        if (pending != null) render()
        if (currentSession != null) fetchView() else loadList(null)
    }

    private fun fetchView() {
        if (pollBusy) return
        val computer = selected ?: return
        val session = currentSession ?: return
        if (statusFor(computer).state != "available") return
        pollBusy = true
        val generation = viewGeneration
        val operation = JSONObject().put("method", "assistant.get").put("session", session).put("after", viewAfter)
        val version = knownVersion
        if (version != null) operation.put("known_version", version)
        val readStarted = System.currentTimeMillis()
        call(computer, operation, randomRequestId(), 15_000) { reply ->
            if (generation != viewGeneration) return@call
            if (isFinishing || isDestroyed) return@call
            pollBusy = false
            if (selected?.key != computer.key || currentSession != session) {
                if (visible) schedulePoll(0)
                return@call
            }
            if (reply.ok) {
                val wasAtBottom = isScrollAtBottom()
                val result = reply.result ?: JSONObject()
                if (visible) {
                    val current = if (result.optBoolean("same")) view else result
                    notifier.clearSessionNotices(computer.key, session, readStarted,
                        approvalGone = current != null && current.optJSONObject("approval") == null, read = true)
                }
                viewError = null
                if (result.optBoolean("same")) {
                    serverDraft = optionalText(result, "draft")
                    draftTruncated = result.optBoolean("draft_truncated")
                    knownVersion = if (result.isNull("version")) null else result.optLong("version")
                    render(wasAtBottom)
                    if (!visible) return@call
                    if (refreshRequested) {
                        refreshRequested = false
                        fetchView()
                    } else schedulePoll(assistantPollInterval(optionalText(view, "state")))
                    return@call
                }
                applyEvents(result, result.optBoolean("reset"))
                viewAfter = result.optLong("after", viewAfter)
                knownVersion = if (result.isNull("version")) null else result.optLong("version")
                view = result
                serverDraft = optionalText(result, "draft")
                draftTruncated = result.optBoolean("draft_truncated")
                render(wasAtBottom)
                if (!visible) return@call
                if (result.optBoolean("more")) {
                    fetchView()
                } else if (refreshRequested) {
                    refreshRequested = false
                    fetchView()
                } else {
                    schedulePoll(assistantPollInterval(optionalText(result, "state")))
                }
            } else {
                viewError = reply.message
                noteComputerFailure(computer, reply)
                render()
                if (visible) {
                    if (statusFor(computer).state == "available") schedulePoll(6000) else schedulePoll(15_000)
                }
            }
        }
    }

    private fun fetchViewNow() {
        main.removeCallbacks(pollTask)
        if (!visible || selected == null || currentSession == null) return
        if (pollBusy) {
            refreshRequested = true
            return
        }
        if (actionBusy != null || decisionPending != null) {
            schedulePoll(500)
            return
        }
        fetchView()
    }

    private fun loadList(before: Long?) {
        if (pollBusy) return
        val computer = selected ?: return
        if (statusFor(computer).state != "available") return
        pollBusy = true
        val generation = viewGeneration
        val operation = JSONObject().put("method", "assistant.list")
        if (before != null) operation.put("before", before)
        call(computer, operation, randomRequestId(), 12_000) { reply ->
            if (generation != viewGeneration) return@call
            if (isFinishing || isDestroyed) return@call
            pollBusy = false
            if (selected?.key != computer.key) {
                if (visible) schedulePoll(0)
                return@call
            }
            if (reply.ok) {
                val result = reply.result ?: JSONObject()
                val freshNext = if (result.isNull("next")) null else result.optLong("next").takeIf { it > 0 }
                val rows = parseSessions(result.optJSONArray("sessions"))
                sessions = mergeSessionRows(sessions, rows, before == null, freshNext)
                if (before == null) {
                    listLoaded = true
                    if (!loadedEarlier || freshNext == null) {
                        nextBefore = freshNext
                        if (freshNext == null) loadedEarlier = false
                    }
                } else {
                    loadedEarlier = true
                    nextBefore = freshNext
                }
                listError = null
            } else {
                if (before == null) listError = reply.message
                noteComputerFailure(computer, reply)
            }
            render()
            if (!visible) return@call
            if (statusFor(computer).state != "available") {
                schedulePoll(15_000)
            } else if (currentSession != null) {
                schedulePoll(0)
            } else {
                schedulePoll(6000)
            }
        }
    }

    private fun parseSessions(array: JSONArray?): List<JSONObject> {
        if (array == null) return emptyList()
        return (0 until array.length()).mapNotNull { index ->
            val row = array.optJSONObject(index) ?: return@mapNotNull null
            if (optionalText(row, "id").isBlank()) null else row
        }
    }

    private fun mergeSessionRows(
        existing: List<JSONObject>,
        fresh: List<JSONObject>,
        firstPage: Boolean,
        next: Long?,
    ): List<JSONObject> {
        val byId = LinkedHashMap<String, JSONObject>()
        for (row in existing) byId[optionalText(row, "id")] = row
        for (row in fresh) byId[optionalText(row, "id")] = row
        val order = assistantMergeSessionOrder(
            existing.map { AssistantSessionRef(optionalText(it, "id"), it.optLong("version")) },
            fresh.map { AssistantSessionRef(optionalText(it, "id"), it.optLong("version")) },
            firstPage,
            next,
        )
        return order.mapNotNull { byId[it] }
    }

    private fun loadMoreList() {
        val before = nextBefore ?: return
        if (actionBusy != null || decisionPending != null || pollBusy) return
        loadList(before)
    }

    private fun refreshAll() {
        if (service == null) {
            notice("服务尚未连接")
            return
        }
        probeForCurrentSelection()
    }

    private fun submitInput() {
        val computer = selected ?: return
        if (statusFor(computer).state != "available") {
            notice("这台电脑当前不可用")
            return
        }
        if (actionBusy != null || decisionPending != null) return
        val state = optionalText(view, "state")
        if (assistantSendBlocked(state)) {
            notice(assistantSendBlockedHint(state))
            return
        }
        val text = input.text.toString()
        if (text.trim().isEmpty()) {
            input.error = "请输入消息"
            return
        }
        if (text.toByteArray(Charsets.UTF_8).size > 32_000) {
            input.error = "消息最多 32000 字节"
            return
        }
        input.error = null
        val previous = store.pending(computer.key)
        val pending = assistantSendRequest(previous, computer.key, currentSession, text, System.currentTimeMillis()) {
            randomRequestId()
        }
        if (pending == null) {
            notice("上一条消息还没有确认送达，请先重发或放弃")
            render()
            return
        }
        store.savePending(pending)
        store.saveDraft(computer.key, currentSession, text, immediate = true)
        actionBusy = "send"
        render()
        sendPending(pending, computer)
    }

    private fun retryPending(pending: AssistantPending) {
        val computer = selected ?: return
        if (actionBusy != null || decisionPending != null) return
        if (statusFor(computer).state != "available") {
            notice("这台电脑当前不可用")
            return
        }
        if (store.pending(computer.key)?.requestId != pending.requestId) return
        actionBusy = "send"
        render()
        sendPending(pending, computer)
    }

    private fun abandonPending(pending: AssistantPending) {
        val computer = selected ?: return
        if (actionBusy != null || decisionPending != null) return
        if (store.pending(computer.key)?.requestId != pending.requestId) return
        store.clearPending(computer.key, pending.requestId)
        if (currentSession == pending.session && input.text.toString() == pending.text) {
            loadingDraft = true
            input.setText("")
            loadingDraft = false
            store.clearDraft(computer.key, pending.session, immediate = true)
        }
        render()
    }

    private fun sendPending(pending: AssistantPending, computer: AssistantComputer) {
        val generation = actionGeneration
        if (service == null) {
            if (generation == actionGeneration) {
                actionBusy = null
                render()
                notice("服务尚未连接")
            }
            return
        }
        val operation = JSONObject().put("method", "assistant.send").put("text", pending.text)
        if (pending.session != null) operation.put("session", pending.session)
        call(computer, operation, pending.requestId, 30_000) { reply ->
            finishSend(pending, computer, reply, generation)
        }
    }

    private fun finishSend(pending: AssistantPending, computer: AssistantComputer, reply: Reply, generation: Long) {
        if (generation != actionGeneration || isFinishing || isDestroyed) {
            if (reply.ok) store.acknowledge(pending)
            return
        }
        actionBusy = null
        val stillTarget = selected?.key == computer.key
        if (reply.ok) {
            val result = reply.result ?: JSONObject()
            val id = optionalText(result, "id").ifBlank { pending.session.orEmpty() }
            val acknowledged = store.acknowledge(pending)
            if (acknowledged && stillTarget && currentSession == pending.session && input.text.toString() == pending.text) {
                loadingDraft = true
                input.setText("")
                loadingDraft = false
            }
            if (stillTarget) {
                if (pending.session == null && id.isNotEmpty() && currentSession == null) {
                    openSession(id)
                    return
                }
                if (currentSession == pending.session) {
                    fetchViewNow()
                } else if (currentSession == null) {
                    main.removeCallbacks(pollTask)
                    if (visible) loadList(null)
                } else {
                    fetchViewNow()
                }
            }
            render()
        } else {
            val failure = noteComputerFailure(computer, reply)
            if (assistantSendDefinitive(reply.code)) {
                store.clearPending(computer.key, pending.requestId)
                notice(failure?.message?.takeIf { it.isNotBlank() } ?: reply.message)
            } else {
                val reason = failure?.message?.takeIf { it.isNotBlank() }
                notice(if (reason != null) "$reason；发送结果未知，将用同一编号重发" else "发送结果未知，将用同一编号重发")
                if (stillTarget && currentSession == pending.session && input.text.toString().isEmpty()) {
                    loadingDraft = true
                    input.setText(pending.text)
                    input.setSelection(pending.text.length)
                    loadingDraft = false
                }
            }
            render()
            if (visible && selected?.key == computer.key) {
                schedulePoll(if (statusFor(computer).state == "available") 6000 else 15_000)
            }
        }
    }

    private fun decide(ticket: String, allow: Boolean) {
        val computer = selected ?: return
        val session = currentSession ?: return
        if (ticket.isBlank() || decisionPending != null || actionBusy != null) return
        val generation = actionGeneration
        decisionPending = ticket
        actionBusy = "decide"
        render()
        val operation = JSONObject().put("method", "assistant.decide")
            .put("session", session).put("ticket", ticket).put("allow", allow)
        val decidedAt = System.currentTimeMillis()
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            if (generation != actionGeneration) return@call
            decisionPending = null
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        notifier.clearSessionNotices(computer.key, session, decidedAt, approvalGone = true, read = false)
                        render()
                        fetchViewNow()
                    } else if (reply.code == "conflict") {
                        notice("这项操作已变化")
                        render()
                        fetchViewNow()
                    } else {
                        val failure = noteComputerFailure(computer, reply)
                        notice(failure?.message?.takeIf { it.isNotBlank() } ?: reply.message)
                        render()
                        schedulePoll(if (statusFor(computer).state == "available") 1000 else 15_000)
                    }
                } else {
                    render()
                }
            }
        }
    }

    private fun unwait(ticket: String) {
        val computer = selected ?: return
        val session = currentSession ?: return
        if (ticket.isBlank() || actionBusy != null || decisionPending != null) return
        val generation = actionGeneration
        actionBusy = "wait"
        render()
        val operation = JSONObject().put("method", "assistant.unwait").put("session", session).put("ticket", ticket)
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            if (generation != actionGeneration) return@call
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        render()
                        fetchViewNow()
                    } else {
                        val failure = noteComputerFailure(computer, reply)
                        notice(failure?.message?.takeIf { it.isNotBlank() } ?: reply.message)
                        render()
                        schedulePoll(if (statusFor(computer).state == "available") 1000 else 15_000)
                    }
                } else render()
            }
        }
    }

    private fun sessionAction(label: String, operation: JSONObject) {
        val computer = selected ?: return
        val session = currentSession ?: return
        if (actionBusy != null || decisionPending != null) return
        val generation = actionGeneration
        actionBusy = label
        render()
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            if (generation != actionGeneration) return@call
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        render()
                        fetchViewNow()
                    } else {
                        val failure = noteComputerFailure(computer, reply)
                        notice(failure?.message?.takeIf { it.isNotBlank() } ?: reply.message)
                        render()
                        schedulePoll(if (statusFor(computer).state == "available") 1000 else 15_000)
                    }
                } else render()
            }
        }
    }

    private fun renderSnapshot(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        snapshot = state
        val profile = state.optJSONObject("profile")
        val nextLocalName = optionalText(profile, "name").trim()
        if (nextLocalName != localName) {
            localName = nextLocalName
            rebuildEventRows()
        }
        val localEndpoint = optionalText(profile, "endpoint")
        val roster = state.optJSONArray("members") ?: JSONArray()
        val candidates = mutableListOf<AssistantComputer>()
        for (index in 0 until roster.length()) {
            val row = roster.optJSONObject(index) ?: continue
            val endpoint = optionalText(row, "endpoint")
            if (endpoint.isBlank() || endpoint == localEndpoint) continue
            if (row.isNull("ssh_access")) continue
            val member = optionalText(row, "member")
            val incarnation = optionalText(row, "incarnation")
            if (member.isBlank() || incarnation.isBlank()) continue
            val name = optionalText(row, "name").ifBlank { endpoint.take(10) }
            val native = !row.isNull("native_access")
            candidates.add(AssistantComputer(endpoint, member, incarnation, name, native))
        }
        computers = candidates
        val keys = candidates.map { it.key }.toSet()
        statuses.keys.retainAll(keys)
        selected = selected?.let { current ->
            candidates.find { it.key == current.key } ?: current
        }
        if (selected != null && optionalText(state, "membership") == "active" &&
            candidates.none { it.key == selected!!.key }) {
            val oldKey = selected!!.key
            saveDraftNow(false)
            selected = null
            currentSession = null
            activeDraftTarget = null
            activeDraftSession = null
            clearViewState()
            sessions = emptyList()
            nextBefore = null
            listError = null
            loadedEarlier = false
            listLoaded = false
            listRenderKey = ""
            store.saveSelected(null)
            if (intentComputer?.key == oldKey) {
                intentComputer = null
                intentSession = null
            }
            updatePresence()
        }
        if (intentComputer != null) {
            val target = intentComputer!!
            val candidate = candidates.find { it.key == target.key }
            if (candidate != null) {
                val session = intentSession
                intentComputer = null
                intentSession = null
                selectComputer(candidate, session)
            }
        }
        val probeSignature = buildString {
            append(state.optBoolean("running")).append('|')
            append(optionalText(state.optJSONObject("android_runtime"), "phase")).append('|')
            append(optionalText(state, "membership")).append('|')
            append(candidates.joinToString("|") { "${it.key}:${it.native}" })
        }
        if (service != null && probeSignature != probedSignature) {
            probedSignature = probeSignature
            probeForCurrentSelection()
        }
        render()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        readIntentTarget(intent)
        val target = intentComputer
        if (target != null) {
            val candidate = computers.find { it.key == target.key }
            if (candidate != null) {
                val session = intentSession
                intentComputer = null
                intentSession = null
                if (selected?.key == candidate.key && session != null) openSession(session)
                else selectComputer(candidate, session)
            }
        }
    }

    override fun onSaveInstanceState(state: Bundle) {
        state.putString("selected", computerJson(selected))
        state.putString("session", currentSession)
        saveDraftNow(true)
        super.onSaveInstanceState(state)
    }

    override fun onStart() {
        super.onStart()
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        if (UiKit.isDark(this) != darkTheme) {
            recreating = true
            recreate()
            return
        }
        visible = true
        updatePresence()
        render()
        val computer = selected
        if (service != null) {
            if (computer != null && statusFor(computer).state == "available" && !pollBusy) startSelectedWork()
            else schedulePoll(1500)
        }
    }

    override fun onPause() {
        visible = false
        main.removeCallbacks(pollTask)
        saveDraftNow(true)
        if (!isRecreatingPage()) updatePresence()
        super.onPause()
    }

    override fun onStop() {
        main.removeCallbacks(pollTask)
        saveDraftNow(true)
        if (!isRecreatingPage()) updatePresence()
        chooserDialog?.dismiss()
        chooserDialog = null
        chooserBody = null
        invalidateViewCalls()
        actionGeneration += 1
        actionBusy = null
        decisionPending = null
        resetProbe()
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false
        service = null
        super.onStop()
    }

    override fun onDestroy() {
        main.removeCallbacks(pollTask)
        chooserDialog?.dismiss()
        if (Build.VERSION.SDK_INT >= 33) {
            backCallback?.let { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(it) }
        }
        super.onDestroy()
    }
}
