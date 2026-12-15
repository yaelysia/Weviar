package org.weviar.android

import android.app.Activity
import android.app.Dialog
import android.content.Intent
import android.os.Bundle
import android.text.InputType
import android.text.TextUtils
import android.text.format.DateUtils
import android.text.format.Formatter
import android.view.Gravity
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import java.util.UUID

class ExchangeActivity : Activity() {
    private lateinit var ui: UiKit
    private lateinit var filters: LinearLayout
    private lateinit var feed: LinearLayout
    private lateinit var caption: TextView
    private val system = ExchangeSystem(this, ::notice)
    private val repository = ExchangeRepository(this, ::render) { info -> renderFeed(); notice(info) }
    private var mailbox: Mailbox? = null
    private var sheet: Dialog? = null
    private var filter = 0
    private var limit = 20
    private var pending: ExchangeInput? = null
    private var selecting: String? = null
    private var composeChoice: Choice? = null
    private var editing: EditText? = null

    override fun onCreate(state: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(state)
        ui = UiKit(this)
        system.restore(state)
        filter = state?.getInt("filter") ?: 0
        selecting = state?.getString("selecting")
        if (state == null && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0)
            pending = system.shared(intent)
        val screen = ui.screen("收发", onRefresh = repository::refresh)
        val body = screen.body
        body.addView(ui.sectionTitle("发送内容"))
        val actions = ui.card(8)
        for (group in Choice.values().toList().chunked(3)) {
            val row = ui.row()
            group.forEach { choice ->
                val tile = ui.column(8).apply {
                    gravity = Gravity.CENTER
                    addView(ui.icon(choice.icon, ui.colors.accent, 25))
                    addView(ui.spacer(6))
                    addView(ui.text(choice.title, 14f, bold = true))
                    isFocusable = true
                    background = android.graphics.drawable.RippleDrawable(
                        android.content.res.ColorStateList.valueOf(ui.colors.soft), null, ui.rounded(ui.colors.surface))
                    setOnClickListener {
                        if (choice == Choice.LINK || choice == Choice.TEXT) compose(choice)
                        else system.pick(choice)
                    }
                }
                row.addView(tile, weight())
            }
            actions.addView(row)
        }
        body.addView(actions)
        caption = ui.sectionTitle("最近收发")
        body.addView(caption)
        filters = ui.row()
        body.addView(filters)
        body.addView(ui.spacer())
        feed = ui.column()
        body.addView(feed)
        AndroidNavigation.setContent(this, "exchange", screen.root)
        state?.getString("compose")?.let { compose(Choice.valueOf(it), state.getString("draft").orEmpty()) }
    }

    private fun weight() = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
    private fun notice(message: String) {
        if (!isDestroyed) Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }

    private fun present(title: String, content: View) {
        sheet?.dismiss()
        sheet = ui.sheet(title, content)
    }

    private fun compose(choice: Choice, draft: String = "") {
        val link = choice == Choice.LINK
        val input = EditText(this).apply {
            setTextColor(ui.colors.text)
            setHintTextColor(ui.colors.muted)
            hint = if (link) "https://" else "输入要发送的文字"
            inputType = InputType.TYPE_CLASS_TEXT or if (link) InputType.TYPE_TEXT_VARIATION_URI else InputType.TYPE_TEXT_FLAG_MULTI_LINE
            setText(draft)
            minLines = if (link) 1 else 4
            maxLines = 10
            gravity = Gravity.TOP
        }
        val content = ui.column()
        content.addView(input)
        content.addView(ui.button("选择接收设备", primary = true) {
            val value = input.text.toString().let { if (link) it.trim() else it }
            if (value.isBlank()) input.error = "请输入内容"
            else if (link && !system.isLink(value)) input.error = "请填写完整的 HTTP 或 HTTPS 链接"
            else {
                sheet?.dismiss()
                enqueue(ExchangeInput(text = value, plain = !link))
            }
        })
        present(choice.title, content)
        composeChoice = choice
        editing = input
        sheet?.setOnDismissListener {
            if (editing === input) { composeChoice = null; editing = null }
        }
        input.requestFocus()
    }

    private fun enqueue(input: ExchangeInput) {
        pending = input
        if (mailbox != null) importPending()
    }

    private fun importPending() {
        val input = pending ?: return
        pending = null
        val id = UUID.randomUUID().toString().replace("-", "")
        selecting = id
        caption.text = "正在导入…"
        repository.prepare(input, id) { renderFeed() }
    }

    private fun render(value: Mailbox) {
        mailbox = value
        AndroidNavigation.unread(this, value.unread)
        renderFeed()
        val draft = value.messages.find { !it.incoming && it.id == selecting && it.status == Delivery.DRAFT }
        if (draft != null) { selecting = null; choose(draft) }
        importPending()
    }

    private fun choose(message: Message) {
        val box = mailbox ?: return
        val candidates = box.peers.filter { message.peer == null || message.peer == it }
        val content = ui.column()
        content.addView(ui.text(summary(message), 15f, bold = true).apply { maxLines = 3; ellipsize = TextUtils.TruncateAt.END })
        message.files.forEach { file ->
            content.addView(ui.text(file.name, 13f, ui.colors.secondary).apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.MIDDLE })
        }
        content.addView(ui.spacer())
        if (!box.active || candidates.isEmpty()) {
            content.addView(ui.text(if (box.active) "没有可用的接收设备" else "请先在设备页连接织域", 14f, ui.colors.secondary))
        } else candidates.forEach { peer ->
            content.addView(ui.actionRow(peer.label, peer.endpoint.take(10), "device", "发送") {
                sheet?.dismiss()
                repository.send(message.id, peer)
            }.view)
        }
        content.addView(ui.button("留在待发送") { sheet?.dismiss() })
        present("选择接收设备", content)
    }

    private fun summary(m: Message) = when {
        m.count > 1 -> "${m.count} 个附件"
        m.count == 1 -> m.files.firstOrNull()?.name ?: "文件附件"
        else -> m.text
    }
    private fun status(m: Message) = when (m.status) {
        Delivery.DRAFT -> "待发送"
        Delivery.SENDING -> "发送中"
        Delivery.UNKNOWN -> "结果未知"
        Delivery.RECORDED -> if (m.count > 0) "仅确认消息" else if (m.incoming) "已收到" else "已送达"
        Delivery.RECEIVING -> "附件接收中"
        Delivery.SAVED -> if (m.incoming) "已保存" else "对端已保存"
        Delivery.INTERRUPTED -> "附件未完成"
    }
    private fun renderFeed() {
        val box = mailbox ?: return
        caption.text = if (box.unread > 0) "最近收发  ·  ${box.unread} 条未读" else "最近收发"
        filters.removeAllViews()
        listOf("全部", "收到", "发出", "待发送").forEachIndexed { index, label ->
            val active = index == filter
            filters.addView(ui.text(label, 14f, if (active) ui.colors.onAccent else ui.colors.secondary, active).apply {
                gravity = Gravity.CENTER
                minimumHeight = ui.dp(44)
                background = ui.rounded(if (active) ui.colors.accent else ui.colors.background)
                isSelected = active
                isFocusable = true
                setOnClickListener { filter = index; limit = 20; renderFeed() }
            }, weight())
        }
        feed.removeAllViews()
        val items = box.messages.filter { when (filter) {
            1 -> it.incoming
            2 -> !it.incoming && it.status != Delivery.DRAFT
            3 -> it.status == Delivery.DRAFT
            else -> true
        } }
        val panel = ui.card(0)
        feed.addView(panel)
        if (items.isEmpty()) panel.addView(ui.text(listOf("还没有收发记录", "还没有收到内容", "还没有发出内容", "没有待发送内容")[filter],
            14f, ui.colors.secondary).apply { gravity = Gravity.CENTER; minimumHeight = ui.dp(96) })
        items.take(limit).forEachIndexed { i, m ->
            if (i > 0) panel.addView(ui.divider())
            val peer = m.peer?.let { (if (m.incoming) "来自 " else "发往 ") + it.label + " · " }.orEmpty()
            val time = DateUtils.getRelativeTimeSpanString(m.time, System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS)
            val icon = when {
                m.link -> "link"
                m.count == 0 -> "text"
                m.files.firstOrNull()?.type?.startsWith("audio/") == true -> "audio"
                m.files.firstOrNull()?.type?.substringBefore('/') in setOf("image", "video") -> "album"
                else -> "file"
            }
            val row = ui.actionRow(summary(m), peer + time, icon, status(m)) { details(m) }
            row.title.maxLines = 2
            row.title.ellipsize = TextUtils.TruncateAt.END
            if (m.unread) {
                row.title.setTextColor(ui.colors.accent)
                row.title.text = "●  " + row.title.text
            }
            panel.addView(row.view)
        }
        if (items.size > limit) feed.addView(ui.button("查看更多") { limit += 20; renderFeed() })
    }

    private fun details(m: Message) {
        if (m.unread) repository.read(m.id)
        val content = ui.column()
        if (m.text.isNotBlank()) {
            content.addView(ui.text(m.text).apply { setTextIsSelectable(true) })
            content.addView(ui.button("复制") { system.copy(m.text) })
            if (m.link && system.isLink(m.text)) content.addView(ui.button("打开链接") { system.browse(m.text) })
        }
        m.files.forEach { file ->
            val size = if (file.bytes >= 0) Formatter.formatFileSize(this, file.bytes) else null
            content.addView(ui.actionRow(file.name, size, "file", "打开") { system.open(file) }.view)
            val options = ui.row()
            options.addView(ui.button("其他应用") { system.open(file, true) }, weight())
            options.addView(ui.button("另存为") { system.save(file) }, weight())
            content.addView(options)
        }
        if (m.incoming && m.files.size < m.count) {
            content.addView(ui.text("已保存 ${m.files.size} / ${m.count} 个附件", 14f, ui.colors.secondary))
            if (m.status != Delivery.RECEIVING) content.addView(ui.button("接收剩余附件") {
                sheet?.dismiss(); repository.fetch(m.id)
            })
        }
        if (m.status == Delivery.DRAFT) content.addView(ui.button("选择接收设备", true) { choose(m) })
        else if (!m.incoming && (m.status == Delivery.UNKNOWN || m.count > 0 && m.status != Delivery.SAVED))
            content.addView(ui.button("查询原回执") { sheet?.dismiss(); repository.receipt(m.id) })
        present(status(m), content)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        system.shared(intent)?.let(::enqueue)
    }
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        system.result(requestCode, resultCode == RESULT_OK, data)?.let(::enqueue)
    }
    override fun onSaveInstanceState(state: Bundle) {
        state.putInt("filter", filter)
        state.putString("selecting", selecting)
        state.putString("compose", composeChoice?.name)
        state.putString("draft", editing?.text?.toString()?.take(49152))
        system.saveState(state)
        super.onSaveInstanceState(state)
    }
    override fun onStart() { super.onStart(); repository.connect() }
    override fun onStop() { repository.disconnect(); mailbox = null; super.onStop() }
    override fun onDestroy() { sheet?.dismiss(); super.onDestroy() }
}
