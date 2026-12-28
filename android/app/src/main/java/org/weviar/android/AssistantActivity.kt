package org.weviar.android

import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.graphics.Typeface
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.text.Editable
import android.text.InputType
import android.text.TextUtils
import android.text.TextWatcher
import android.view.Gravity
import android.view.View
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

    private lateinit var ui: UiKit
    private lateinit var dynamic: LinearLayout
    private lateinit var inputCard: LinearLayout
    private lateinit var input: EditText
    private lateinit var sendButton: Button
    private lateinit var pendingNote: TextView
    private lateinit var scroll: ScrollView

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
    private var events: MutableList<JSONObject> = mutableListOf()
    private var eventsEarlier = false
    private var view: JSONObject? = null
    private var viewError: String? = null
    private var serverDraft = ""
    private var draftTruncated = false
    private var viewAfter = 0L
    private var knownVersion: String? = null

    private var probeQueue = ArrayDeque<AssistantComputer>()
    private var probeGeneration = 0L
    private var probing = false
    private var probedSignature = ""
    private var pollBusy = false
    private var actionBusy: String? = null
    private var decisionPending: String? = null
    private var refreshRequested = false
    private var loadingDraft = false
    private var activeDraftTarget: String? = null
    private var activeDraftSession: String? = null
    private var lastRenderKey = ""
    private var intentComputer: AssistantComputer? = null
    private var intentSession: String? = null

    private val pollTask = Runnable { pollNow() }
    private val observer: (JSONObject) -> Unit = { renderSnapshot(it) }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = (binder as CoreService.LocalBinder).service
            service?.observe(observer)
            probedSignature = ""
            resetProbe()
            pollBusy = false
            if (snapshot.length() > 0) renderSnapshot(snapshot)
            render()
            if (visible) schedulePoll(0)
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            resetProbe()
            pollBusy = false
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
        dynamic = ui.column()
        screen.body.addView(dynamic)
        inputCard = ui.card(14)
        input = EditText(this).apply {
            setTextColor(ui.colors.text)
            setHintTextColor(ui.colors.muted)
            hint = "给中控发消息"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            minLines = 2
            maxLines = 6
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
        inputCard.addView(input)
        pendingNote = ui.text("", 13f, ui.colors.warning).apply { visibility = View.GONE }
        inputCard.addView(pendingNote, topMargin(8))
        sendButton = ui.button("发送", primary = true) { submitInput() }
        inputCard.addView(sendButton, topMargin(10))
        screen.body.addView(inputCard, topMargin(12))
        AndroidNavigation.setContent(this, "assistant", screen.root)
        if (selected != null) loadDraftFor(selected!!.key, currentSession)
        updatePresence()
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
            if (isFinishing || isDestroyed) return@assistantCall
            done(parseReply(raw))
        }
    }

    private fun updatePresence() {
        val computer = selected
        if (!visible || computer == null) AssistantPresence.update(false, "", "")
        else AssistantPresence.update(true, computer.key, currentSession.orEmpty())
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
        val text = if (pending != null && pending.session == session) pending.text else store.draft(target, session)
        loadingDraft = true
        input.setText(text)
        input.setSelection(text.length)
        loadingDraft = false
        updateInputState()
    }

    private fun updateInputState() {
        if (!::inputCard.isInitialized) return
        val computer = selected
        val available = computer != null && statusFor(computer).state == "available"
        inputCard.visibility = if (available) View.VISIBLE else View.GONE
        val editable = available && actionBusy == null
        input.isEnabled = editable
        val hasText = input.text.toString().trim().isNotEmpty()
        sendButton.isEnabled = editable && hasText
        sendButton.alpha = if (sendButton.isEnabled) 1f else .48f
        val pending = if (computer != null) store.pending(computer.key) else null
        val note = when {
            pending == null -> ""
            actionBusy == "send" -> ""
            pending.session == currentSession -> "上一条消息结果未确认，将用同一编号重发。"
            else -> ""
        }
        pendingNote.text = note
        pendingNote.visibility = if (note.isBlank()) View.GONE else View.VISIBLE
    }

    private fun renderKey(): String = buildString {
        append(selected?.key).append('|').append(currentSession).append('|')
        append(actionBusy).append('|').append(decisionPending).append('|')
        for (computer in computers) {
            val status = statusFor(computer)
            append(computer.key).append(':').append(computer.name).append(':')
                .append(status.state).append(':').append(status.message).append(',')
        }
        append('|')
        for (row in sessions) append(row.toString()).append(',')
        append('|').append(nextBefore).append('|').append(listError).append('|')
        append(eventsEarlier).append('|').append(events.size).append('|')
        if (events.isNotEmpty()) append(events.last().toString())
        append('|').append(serverDraft).append('|').append(draftTruncated).append('|')
        append(viewError).append('|').append(view?.toString())
    }

    private fun render() {
        if (isFinishing || isDestroyed || !::dynamic.isInitialized) return
        updateInputState()
        val key = renderKey()
        if (key == lastRenderKey) return
        lastRenderKey = key
        val atBottom = !scroll.canScrollVertically(1)
        dynamic.removeAllViews()
        buildComputerSection()
        val computer = selected
        if (computer != null && statusFor(computer).state == "available") {
            if (currentSession == null) buildListSection() else buildSessionSection()
        }
        if (atBottom) scroll.post { if (!isDestroyed) scroll.fullScroll(View.FOCUS_DOWN) }
    }

    private fun statusShort(computer: AssistantComputer): String = when (statusFor(computer).state) {
        "available" -> "可用"
        "not_ready" -> "中控未配置"
        "unsupported" -> "需要更新"
        "denied" -> "未获准"
        "offline" -> "无法连接"
        else -> "检查中"
    }

    private fun statusSummary(computer: AssistantComputer): String {
        val status = statusFor(computer)
        return when (status.state) {
            "available" -> if (status.message.isBlank()) "可用" else "可用 · ${status.message}"
            "unknown" -> "检查可用性…"
            else -> status.message.ifBlank { statusShort(computer) }
        }
    }

    private fun unavailableHint(): String? {
        if (computers.isEmpty()) return null
        val states = computers.map { statusFor(it) }
        if (states.none { it.state == "available" }) {
            val parts = mutableListOf<String>()
            if (states.any { it.state == "unsupported" }) parts.add("电脑端需要更新")
            if (states.any { it.state == "denied" }) parts.add("请在电脑的「设置 → 中控 AI」里允许这台手机")
            if (states.any { it.state == "not_ready" }) parts.add("电脑端中控尚未配置")
            if (states.none { it.state == "unknown" } && parts.isEmpty()) {
                parts.add("请在电脑的「设置 → 中控 AI」里允许这台手机")
            }
            return parts.takeIf { it.isNotEmpty() }?.joinToString("；")
        }
        val computer = selected ?: return null
        val status = statusFor(computer)
        if (status.state == "available" || status.state == "unknown") return null
        return when (status.state) {
            "unsupported" -> "电脑端需要更新"
            "denied" -> "请在电脑的「设置 → 中控 AI」里允许这台手机。"
            else -> status.message.ifBlank { "这台电脑暂时不可用。" }
        }
    }

    private fun buildComputerSection() {
        dynamic.addView(ui.sectionTitle("电脑"))
        val card = ui.card(14)
        val computer = selected
        val title = computer?.name?.ifBlank { computer.endpoint.take(10) } ?: "选择电脑"
        val subtitle = if (computer == null) {
            if (computers.isEmpty()) "没有可选的电脑" else "${computers.size} 台电脑"
        } else statusSummary(computer)
        val selector = ui.actionRow(title, subtitle, "computer") { chooseComputer() }
        selector.title.maxLines = 1
        selector.title.ellipsize = TextUtils.TruncateAt.END
        card.addView(selector.view)
        if (computers.isEmpty()) {
            card.addView(ui.text("加入织域后，可在这里选择一台电脑使用中控。", 13f, ui.colors.secondary), topMargin(8))
        }
        val hint = unavailableHint()
        if (hint != null) card.addView(ui.text(hint, 13f, ui.colors.warning), topMargin(8))
        dynamic.addView(card)
    }

    private fun chooseComputer() {
        val available = computers.filter { statusFor(it).state == "available" }
        if (available.isEmpty()) {
            notice(unavailableHint() ?: "没有可用的电脑")
            return
        }
        val labels = available.map { it.name.ifBlank { it.endpoint.take(10) } }.toTypedArray()
        AlertDialog.Builder(this).setTitle("选择电脑").setItems(labels) { _, index ->
            if (index in available.indices) selectComputer(available[index])
        }.show()
    }

    private fun buildListSection() {
        dynamic.addView(ui.sectionTitle("会话"))
        if (listError != null) {
            dynamic.addView(ui.text(listError.orEmpty(), 13f, ui.colors.danger))
        }
        if (sessions.isEmpty()) {
            dynamic.addView(ui.text("还没有会话，在下方输入开始新的中控。", 14f, ui.colors.secondary))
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
            val item = ui.actionRow(title, parts.joinToString(" · "), "text") { openSession(optionalText(row, "id")) }
            item.title.maxLines = 2
            item.title.ellipsize = TextUtils.TruncateAt.END
            card.addView(item.view)
        }
        dynamic.addView(card, topMargin(8))
        if (nextBefore != null) {
            val more = ui.button("加载更早会话") { loadMoreList() }
            enabled(more, actionBusy == null && !pollBusy)
            dynamic.addView(more, topMargin(10))
        }
    }

    private fun eventView(event: JSONObject): TextView {
        val kind = event.optString("kind")
        val text = event.optString("text")
        val note = event.optString("note")
        val body = buildString {
            if (note.isNotBlank()) append(note).append('\n')
            append(text)
            if (event.optBoolean("truncated")) append("\n（内容已截断）")
        }
        val color = when (kind) {
            "user" -> ui.colors.accent
            "assistant" -> ui.colors.text
            else -> ui.colors.secondary
        }
        val size = if (kind == "assistant" || kind == "user") 15f else 13f
        return ui.text(body, size, color).apply { setTextIsSelectable(true) }
    }

    private fun buildSessionSection() {
        val session = currentSession ?: return
        val title = sessions.find { optionalText(it, "id") == session }?.let { optionalText(it, "title") }?.takeIf { it.isNotBlank() }
            ?: "会话"
        dynamic.addView(ui.sectionTitle(title))
        val state = optionalText(view, "state")
        val stateText = if (state.isBlank()) "读取中…" else assistantStateLabel(state)
        dynamic.addView(ui.text(stateText, 14f, ui.colors.secondary))
        val errorText = optionalText(view, "error").ifBlank { viewError.orEmpty() }
        if (errorText.isNotBlank()) dynamic.addView(ui.text(errorText, 14f, ui.colors.danger), topMargin(6))

        val form = view
        if (form != null) {
            val blocked = actionBusy != null || decisionPending != null
            if (state in setOf("Running", "WaitingModel", "WaitingTool", "WaitingUser", "Recovering", "Paused")) {
                val stop = ui.button("停止", danger = true) {
                    sessionAction("stop", JSONObject().put("method", "assistant.stop").put("session", session))
                }
                enabled(stop, !blocked)
                dynamic.addView(stop, topMargin(8))
            }
            if (state == "Paused") {
                val resume = ui.button("继续", primary = true) {
                    sessionAction("resume", JSONObject().put("method", "assistant.resume").put("session", session))
                }
                enabled(resume, !blocked)
                dynamic.addView(resume, topMargin(8))
            }
            if (form.optBoolean("can_answer")) {
                val answer = ui.button("根据已有结果回答", primary = true) {
                    sessionAction("answer", JSONObject().put("method", "assistant.answer").put("session", session))
                }
                enabled(answer, !blocked)
                dynamic.addView(answer, topMargin(8))
            }
        }

        val uncertain = optionalText(form, "uncertain")
        if (uncertain.isNotBlank()) {
            val card = ui.card(14)
            card.addView(ui.text(uncertain, 14f, ui.colors.warning))
            dynamic.addView(card, topMargin(8))
        }

        val approval = form?.optJSONObject("approval")
        if (approval != null) buildApproval(approval)

        val waits = form?.optJSONArray("waits")
        if (waits != null && waits.length() > 0) {
            dynamic.addView(ui.sectionTitle("等待条件"))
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
                val ticket = optionalText(wait, "ticket")
                val cancel = ui.button("取消等待") { unwait(ticket) }
                enabled(cancel, actionBusy == null && ticket.isNotBlank())
                column.addView(cancel, topMargin(10))
                card.addView(column)
            }
            dynamic.addView(card, topMargin(8))
        }

        if (events.isNotEmpty() || form != null) {
            dynamic.addView(ui.sectionTitle("进展"))
            if (eventsEarlier) dynamic.addView(ui.text("只显示最近的消息。", 13f, ui.colors.secondary))
            if (events.isNotEmpty()) {
                val card = ui.card(12)
                events.forEachIndexed { index, event ->
                    if (index > 0) card.addView(ui.divider())
                    card.addView(eventView(event), topMargin(if (index == 0) 0 else 10))
                }
                dynamic.addView(card, topMargin(8))
            } else if (form == null || optionalText(form, "state").isBlank()) {
                dynamic.addView(ui.text("正在读取会话…", 14f, ui.colors.secondary), topMargin(8))
            }
        }
        if (serverDraft.isNotBlank()) {
            val card = ui.card(12)
            val label = if (draftTruncated) "正在生成（内容已截断）" else "正在生成"
            card.addView(ui.text("$label\n$serverDraft", 14f, ui.colors.secondary))
            dynamic.addView(card, topMargin(8))
        }
    }

    private fun buildApproval(approval: JSONObject) {
        dynamic.addView(ui.sectionTitle("待确认操作"))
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
            val rendered = if (params == null || params == JSONObject.NULL) {
                ""
            } else if (params is JSONObject) {
                params.toString(2)
            } else if (params is JSONArray) {
                params.toString(2)
            } else if (params is String) {
                params
            } else {
                params.toString()
            }
            if (rendered.isNotBlank()) {
                card.addView(ui.text("参数", 13f, ui.colors.secondary, true), topMargin(10))
                card.addView(ui.text(rendered, 12f).apply {
                    typeface = Typeface.MONOSPACE
                    setTextIsSelectable(true)
                }, topMargin(4))
            }
        }
        val ticket = optionalText(approval, "ticket")
        val disabled = decisionPending != null || actionBusy != null
        if (!tooLarge) {
            val allow = ui.button("允许一次", primary = true) { decide(ticket, true) }
            enabled(allow, !disabled && ticket.isNotBlank())
            card.addView(allow, topMargin(12))
        }
        val deny = ui.button("拒绝", danger = true) { decide(ticket, false) }
        enabled(deny, !disabled && ticket.isNotBlank())
        card.addView(deny, topMargin(8))
        dynamic.addView(card)
    }

    private fun renderSnapshot(state: JSONObject) {
        if (isFinishing || isDestroyed) return
        snapshot = state
        val localEndpoint = optionalText(state.optJSONObject("profile"), "endpoint")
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
            probeAll()
        }
        render()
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
        return when (reply.code) {
            "unsupported_capability", "unsupported_protocol" -> ComputerStatus("unsupported", "电脑端需要更新")
            "permission_denied" -> ComputerStatus("denied",
                reply.message.ifBlank { "这台手机尚未获准使用这台电脑的中控" })
            else -> ComputerStatus("offline", reply.message.ifBlank { "无法连接这台电脑" })
        }
    }

    private fun resetProbe() {
        probeGeneration += 1
        probeQueue.clear()
        probing = false
    }

    private fun probeAll() {
        resetProbe()
        val generation = probeGeneration
        for (computer in computers) {
            if (!computer.native) {
                statuses[computer.key] = ComputerStatus("unsupported", "电脑端需要更新")
            } else {
                statuses[computer.key] = ComputerStatus("unknown", "检查中…")
                probeQueue.addLast(computer)
            }
        }
        render()
        probeNext(generation)
    }

    private fun probeNext(generation: Long = probeGeneration) {
        if (generation != probeGeneration) return
        if (probing) return
        if (probeQueue.isEmpty()) {
            autoSelectIfNeeded()
            return
        }
        if (service == null) return
        val next = probeQueue.removeFirst()
        probing = true
        call(next, JSONObject().put("method", "assistant.status"), randomRequestId(), 8_000) { reply ->
            if (generation != probeGeneration) return@call
            probing = false
            if (!isFinishing && !isDestroyed) {
                val status = classify(reply)
                statuses[next.key] = status
                if (probeQueue.isEmpty()) {
                    val previous = selected
                    autoSelectIfNeeded()
                    val computer = selected
                    if (previous != null && computer != null && computer === previous &&
                        statusFor(computer).state == "available" && visible) {
                        startSelectedWork()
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

    private fun clearViewState() {
        events = mutableListOf()
        eventsEarlier = false
        view = null
        viewError = null
        serverDraft = ""
        draftTruncated = false
        viewAfter = 0L
        knownVersion = null
        refreshRequested = false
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
            clearViewState()
        }
        if (session != null) {
            currentSession = session
            clearViewState()
        }
        loadDraftFor(computer.key, currentSession)
        updatePresence()
        main.removeCallbacks(pollTask)
        render()
        if (visible && statusFor(computer).state == "available") startSelectedWork()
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
        clearViewState()
        loadDraftFor(computer.key, id)
        updatePresence()
        main.removeCallbacks(pollTask)
        render()
        if (visible && statusFor(computer).state == "available" && !pollBusy) {
            fetchView()
        } else if (visible && statusFor(computer).state == "available" && pollBusy) {
            refreshRequested = true
        }
    }

    private fun closeSession() {
        val computer = selected ?: return
        if (actionBusy == "send") {
            notice("消息正在发送，请稍候")
            return
        }
        saveDraftNow(false)
        currentSession = null
        clearViewState()
        loadDraftFor(computer.key, null)
        updatePresence()
        main.removeCallbacks(pollTask)
        render()
        if (visible && statusFor(computer).state == "available" && !pollBusy) {
            loadList(null)
        }
    }

    private fun goBack() {
        if (currentSession != null) closeSession() else finish()
    }

    private fun startSelectedWork() {
        val computer = selected ?: return
        if (!visible || statusFor(computer).state != "available") return
        if (pollBusy || actionBusy != null || decisionPending != null) {
            schedulePoll(500)
            return
        }
        main.removeCallbacks(pollTask)
        if (currentSession != null) fetchView() else loadList(null)
    }

    private fun schedulePoll(delay: Long) {
        main.removeCallbacks(pollTask)
        if (!visible || service == null || selected == null) return
        main.postDelayed(pollTask, delay)
    }

    private fun pollNow() {
        if (!visible || service == null) return
        val computer = selected ?: return
        if (statusFor(computer).state != "available") return
        if (pollBusy) return
        if (actionBusy != null || decisionPending != null) {
            schedulePoll(1000)
            return
        }
        val pending = store.pending(computer.key)
        if (pending != null && pending.session == currentSession) {
            actionBusy = "send"
            render()
            sendPending(pending, computer)
            return
        }
        if (currentSession != null) fetchView() else loadList(null)
    }

    private fun fetchView() {
        if (pollBusy) return
        val computer = selected ?: return
        val session = currentSession ?: return
        if (statusFor(computer).state != "available") return
        pollBusy = true
        val operation = JSONObject().put("method", "assistant.get").put("session", session).put("after", viewAfter)
        if (!knownVersion.isNullOrEmpty()) operation.put("known_version", knownVersion)
        call(computer, operation, randomRequestId(), 15_000) { reply ->
            pollBusy = false
            if (selected?.key != computer.key || currentSession != session) {
                if (visible) schedulePoll(0)
                return@call
            }
            if (reply.ok) {
                val result = reply.result ?: JSONObject()
                viewError = null
                if (result.optBoolean("same")) {
                    serverDraft = optionalText(result, "draft")
                    draftTruncated = result.optBoolean("draft_truncated")
                    val version = if (result.isNull("version")) "" else result.optString("version")
                    knownVersion = version.takeIf { it.isNotEmpty() }
                    render()
                    if (!visible) return@call
                    if (refreshRequested) {
                        refreshRequested = false
                        fetchView()
                    } else schedulePoll(assistantPollInterval(optionalText(view, "state")))
                    return@call
                }
                val reset = result.optBoolean("reset")
                if (reset) {
                    events.clear()
                    eventsEarlier = false
                }
                if (result.optBoolean("earlier")) eventsEarlier = true
                val incoming = result.optJSONArray("events")
                if (incoming != null) {
                    for (index in 0 until incoming.length()) {
                        incoming.optJSONObject(index)?.let { events.add(it) }
                    }
                }
                viewAfter = result.optLong("after", viewAfter)
                val version = if (result.isNull("version")) "" else result.optString("version")
                knownVersion = version.takeIf { it.isNotEmpty() }
                view = result
                serverDraft = optionalText(result, "draft")
                draftTruncated = result.optBoolean("draft_truncated")
                render()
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
                render()
                if (visible) schedulePoll(6000)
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
        val operation = JSONObject().put("method", "assistant.list")
        if (before != null) operation.put("before", before)
        call(computer, operation, randomRequestId(), 12_000) { reply ->
            pollBusy = false
            if (selected?.key != computer.key) {
                if (visible) schedulePoll(0)
                return@call
            }
            if (reply.ok) {
                val result = reply.result ?: JSONObject()
                val rows = parseSessions(result.optJSONArray("sessions"))
                sessions = if (before == null) rows else sessions + rows
                nextBefore = if (result.isNull("next")) null else result.optLong("next").takeIf { it > 0 }
                listError = null
            } else {
                if (before == null) listError = reply.message
            }
            render()
            if (!visible) return@call
            if (currentSession != null) schedulePoll(0) else schedulePoll(6000)
        }
    }

    private fun parseSessions(array: JSONArray?): List<JSONObject> {
        if (array == null) return emptyList()
        return (0 until array.length()).mapNotNull { array.optJSONObject(it) }
    }

    private fun loadMoreList() {
        val before = nextBefore ?: return
        if (actionBusy != null || pollBusy) return
        loadList(before)
    }

    private fun refreshAll() {
        if (service == null) {
            notice("服务尚未连接")
            return
        }
        probedSignature = ""
        val computer = selected
        if (computers.isNotEmpty()) {
            probeAll()
        }
        if (computer != null && statusFor(computer).state == "available") {
            main.removeCallbacks(pollTask)
            if (currentSession != null) fetchViewNow() else if (!pollBusy) loadList(null) else schedulePoll(0)
        }
    }

    private fun submitInput() {
        val computer = selected ?: return
        if (statusFor(computer).state != "available") {
            notice("这台电脑当前不可用")
            return
        }
        if (actionBusy != null) return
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
        val pending = assistantSendRequest(previous, computer.key, currentSession, text) { randomRequestId() }
        store.savePending(pending)
        store.saveDraft(computer.key, currentSession, text, immediate = true)
        actionBusy = "send"
        render()
        sendPending(pending, computer)
    }

    private fun sendPending(pending: AssistantPending, computer: AssistantComputer) {
        if (service == null) {
            actionBusy = null
            render()
            notice("服务尚未连接")
            return
        }
        val operation = JSONObject().put("method", "assistant.send").put("text", pending.text)
        if (pending.session != null) operation.put("session", pending.session)
        call(computer, operation, pending.requestId, 30_000) { reply ->
            finishSend(pending, computer, reply)
        }
    }

    private fun finishSend(pending: AssistantPending, computer: AssistantComputer, reply: Reply) {
        actionBusy = null
        val stillTarget = selected?.key == computer.key
        if (reply.ok) {
            val result = reply.result ?: JSONObject()
            val id = optionalText(result, "id").ifBlank { pending.session.orEmpty() }
            store.clearPending(computer.key, pending.requestId)
            store.clearDraft(computer.key, pending.session, immediate = true)
            if (stillTarget && currentSession == pending.session && input.text.toString() == pending.text) {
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
                }
            }
            render()
        } else {
            if (assistantSendDefinitive(reply.code)) {
                store.clearPending(computer.key, pending.requestId)
                notice(reply.message)
            } else {
                notice("发送结果未知，将用同一编号重发")
                if (stillTarget && currentSession == pending.session && input.text.toString().isEmpty()) {
                    loadingDraft = true
                    input.setText(pending.text)
                    input.setSelection(pending.text.length)
                    loadingDraft = false
                }
            }
            render()
            if (visible && selected?.key == computer.key) schedulePoll(6000)
        }
    }

    private fun decide(ticket: String, allow: Boolean) {
        val computer = selected ?: return
        val session = currentSession ?: return
        if (ticket.isBlank() || decisionPending != null || actionBusy != null) return
        decisionPending = ticket
        actionBusy = "decide"
        render()
        val operation = JSONObject().put("method", "assistant.decide")
            .put("session", session).put("ticket", ticket).put("allow", allow)
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            decisionPending = null
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        notifier.cancelSession(computer.endpoint, computer.member, computer.incarnation, session)
                        render()
                        fetchViewNow()
                    } else if (reply.code == "conflict") {
                        notice("这项操作已变化")
                        render()
                        fetchViewNow()
                    } else {
                        notice(reply.message)
                        render()
                        schedulePoll(1000)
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
        if (ticket.isBlank() || actionBusy != null) return
        actionBusy = "wait"
        render()
        val operation = JSONObject().put("method", "assistant.unwait").put("session", session).put("ticket", ticket)
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        render()
                        fetchViewNow()
                    } else {
                        notice(reply.message)
                        render()
                        schedulePoll(1000)
                    }
                } else render()
            }
        }
    }

    private fun sessionAction(label: String, operation: JSONObject) {
        val computer = selected ?: return
        val session = currentSession ?: return
        if (actionBusy != null || decisionPending != null) return
        actionBusy = label
        render()
        call(computer, operation, randomRequestId(), 30_000) { reply ->
            actionBusy = null
            if (!isFinishing && !isDestroyed) {
                if (selected?.key == computer.key && currentSession == session) {
                    if (reply.ok) {
                        render()
                        fetchViewNow()
                    } else {
                        notice(reply.message)
                        render()
                        schedulePoll(1000)
                    }
                } else render()
            }
        }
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
            recreate()
            return
        }
        visible = true
        updatePresence()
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
        updatePresence()
        super.onPause()
    }

    override fun onStop() {
        main.removeCallbacks(pollTask)
        saveDraftNow(true)
        updatePresence()
        service?.removeObserver(observer)
        if (bound) unbindService(connection)
        bound = false
        service = null
        resetProbe()
        pollBusy = false
        super.onStop()
    }

    override fun onDestroy() {
        main.removeCallbacks(pollTask)
        super.onDestroy()
    }
}
