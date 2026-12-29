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
    // A service binding requires the application context, available after Activity.attach.
    private val repository by lazy(LazyThreadSafetyMode.NONE) {
        ExchangeRepository(applicationContext, ::render) { info -> renderFeed(); notice(info) }
    }
    private var mailbox: Mailbox? = null
    private var sheet: Dialog? = null
    private var detail: Message? = null
    private lateinit var conversation: android.widget.Button
    private var conversationId: String? = null
    /** A device page opens the messages with that device. Its member details arrive with the mailbox. */
    private var wantedPeer: String? = null
    private fun conversationKey(peer: Recipient) = listOf(peer.endpoint, peer.member, peer.incarnation).joinToString("/")
    private var filter = 0
    private var limit = 20
    private var pending: ExchangeInput? = null
    private var selecting: String? = null
    private var sharePreview: ExchangeInput? = null
    private var previewDialog: Dialog? = null
    private var composeChoice: Choice? = null
    private var editing: EditText? = null

    override fun onCreate(state: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(state)
        ui = UiKit(this)
        system.restore(state)
        filter = state?.getInt("filter") ?: 0
        conversationId = state?.getString("conversation")
        selecting = state?.getString("selecting")
        if (state == null && intent.action == StorageNotices.OPEN_INBOX) filter = 1
        if (state == null) wantedPeer = intent.getStringExtra(PEER)
        if (state?.getBoolean("preview") == true ||
            (state == null && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0))
            sharePreview = system.shared(intent)
        val screen = ui.screen("消息", onRefresh = repository::refresh)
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
        caption = ui.sectionTitle("最近消息")
        val heading = ui.row()
        heading.addView(caption, weight())
        conversation = ui.button("全部设备 ▾") {
            val peers = mailbox?.peers.orEmpty()
            val labels = listOf("全部设备") + peers.map { it.label + " · " + it.endpoint.take(8) }
            android.app.AlertDialog.Builder(this).setTitle("设备会话")
                .setItems(labels.toTypedArray()) { _, i ->
                    conversationId = peers.getOrNull(i - 1)?.let(::conversationKey)
                    filter = 0
                    limit = 20
                    renderFeed()
                }.show()
        }.apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.END }
        heading.addView(conversation, weight())
        body.addView(heading)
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
        detail = null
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
            val problem = ExchangePolicy.inputError(value, 0, link)
            if (problem != null) input.error = problem
            else if (link && !ExchangePolicy.isWebLink(value)) input.error = "请填写完整的 HTTP 或 HTTPS 链接"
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
        val refreshPreview = mailbox?.peers != value.peers || mailbox?.active != value.active
        mailbox = value
        wantedPeer?.let { wanted ->
            value.peers.find { it.endpoint == wanted }?.let { conversationId = conversationKey(it); wantedPeer = null }
        }
        AndroidNavigation.unread(this, value.unread)
        renderFeed()
        detail?.takeIf { sheet?.isShowing == true }?.let { old ->
            value.messages.find { it.id == old.id && it.incoming == old.incoming }?.let { updated ->
                if (updated.status != old.status || updated.files != old.files || updated.peerRead != old.peerRead)
                    details(updated)
            }
        }
        val draft = value.messages.find { !it.incoming && it.id == selecting && it.status == Delivery.DRAFT }
        if (draft != null) { selecting = null; choose(draft) }
        importPending()
        if (refreshPreview || previewDialog == null) sharePreview?.let { preview(it, value) }
    }

    // External shares remain URI grants until the user picks a peer or explicitly saves a draft.
    private fun preview(input: ExchangeInput, box: Mailbox) {
        val content = ui.column()
        if (input.text.isNotBlank()) content.addView(ui.text(input.text.take(220), 15f, bold = true).apply {
            maxLines = 3
            ellipsize = TextUtils.TruncateAt.END
        })
        if (input.uris.isNotEmpty()) content.addView(ui.text("共 ${input.uris.size} 个附件", 14f))
        content.addView(ui.spacer())
        fun accept(peer: Recipient?) {
            if (sharePreview !== input) return
            sharePreview = null
            previewDialog?.dismiss()
            filter = if (peer == null) 3 else 0
            conversationId = peer?.let(::conversationKey)
            caption.text = "正在导入…"
            repository.prepare(input, UUID.randomUUID().toString().replace("-", ""), peer) {
                notice("已保存到待发送")
            }
        }
        if (box.active && box.peers.isNotEmpty()) {
            box.peers.sortedByDescending { conversationKey(it) == conversationId }.forEach { peer ->
                content.addView(ui.actionRow(peer.label, peer.endpoint.take(10), "device", "发送") { accept(peer) }.view)
            }
        } else content.addView(ui.text("暂无接收设备，可先保存到待发送。", 14f, ui.colors.secondary))
        content.addView(ui.button("保存到待发送") { accept(null) })
        content.addView(ui.button("取消分享") { previewDialog?.dismiss() })
        previewDialog?.setOnDismissListener(null)
        present("分享到设备", content)
        previewDialog = sheet
        sheet?.setOnDismissListener { dialog ->
            if (dialog === previewDialog) { previewDialog = null; sharePreview = null }
        }
    }

    private fun choose(message: Message) {
        val box = mailbox ?: return
        val candidates = box.peers.filter { message.peer == null || message.peer == it }
            .sortedByDescending { conversationKey(it) == conversationId }
        val content = ui.column()
        content.addView(ui.text(summary(message), 15f, bold = true).apply { maxLines = 3; ellipsize = TextUtils.TruncateAt.END })
        message.files.forEach { file ->
            if (message.count > 1) content.addView(ui.text(file.name, 13f, ui.colors.secondary).apply { maxLines = 1; ellipsize = TextUtils.TruncateAt.MIDDLE })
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
        Delivery.RECORDED -> if (m.count > 0) "仅确认消息" else if (m.incoming) "已收到" else if (m.peerRead) "已读" else "已送达"
        Delivery.RECEIVING -> "附件接收中"
        Delivery.SAVED -> if (m.incoming) "已保存" else if (m.peerRead) "已保存 · 已读" else "对端已保存"
        Delivery.INTERRUPTED -> "附件未完成"
    }
    private fun renderFeed() {
        val box = mailbox ?: return
        caption.text = if (box.unread > 0) "最近消息  ·  ${box.unread} 条未读" else "最近消息"
        val peerFilter = box.peers.find { conversationKey(it) == conversationId }
        conversation.text = (peerFilter?.label ?: "全部设备") + " ▾"
        filters.removeAllViews()
        listOf("全部", "收到", "发出", "待发送", "未读").forEachIndexed { index, label ->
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
        val items = box.messages.filter {
            if (peerFilter != null && it.peer != peerFilter && it.status != Delivery.DRAFT) return@filter false
            when (filter) {
                1 -> it.incoming
                2 -> !it.incoming && it.status != Delivery.DRAFT
                3 -> it.status == Delivery.DRAFT
                4 -> it.unread
                else -> true
            }
        }
        if (box.historical) feed.addView(ui.button("当前含一页历史消息 · 返回最新") {
            limit = 20
            repository.older(latest = true)
        })
        val panel = ui.card(0)
        feed.addView(panel)
        if (items.isEmpty()) panel.addView(ui.text(listOf("还没有消息记录", "还没有收到内容", "还没有发出内容", "没有待发送内容", "没有未读消息")[filter],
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
        else if (box.more) feed.addView(ui.button("查看更早一页") { limit += 20; repository.older() })
    }

    private fun details(m: Message) {
        if (m.unread) repository.read(m.id)
        val content = ui.column()
        if (m.text.isNotBlank()) {
            content.addView(ui.text(m.text).apply { setTextIsSelectable(true) })
            content.addView(ui.button("复制") { system.copy(m.text) })
            if (m.link && ExchangePolicy.isWebLink(m.text)) content.addView(ui.button("打开链接") { system.browse(m.text) })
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
        else if (!m.incoming && m.status != Delivery.SENDING && (!m.peerRead || m.status == Delivery.UNKNOWN ||
                m.count > 0 && m.status != Delivery.SAVED))
            content.addView(ui.button("查询原回执") { sheet?.dismiss(); repository.receipt(m.id) })
        present(status(m), content)
        detail = m
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        intent.getStringExtra(PEER)?.let { wanted -> wantedPeer = wanted; mailbox?.let(::render) }
        previewDialog?.setOnDismissListener(null)
        previewDialog?.dismiss()
        previewDialog = null
        sharePreview = system.shared(intent)
        if (intent.action == StorageNotices.OPEN_INBOX) {
            sheet?.dismiss()
            conversationId = null
            filter = 1
            limit = 20
            renderFeed()
        }
        sharePreview?.let { input -> mailbox?.let { preview(input, it) } }
    }
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        system.result(requestCode, resultCode == RESULT_OK, data)?.let(::enqueue)
    }
    override fun onSaveInstanceState(state: Bundle) {
        state.putString("conversation", conversationId)
        state.putInt("filter", filter)
        state.putString("selecting", selecting)
        state.putBoolean("preview", sharePreview != null)
        state.putString("compose", composeChoice?.name)
        state.putString("draft", editing?.text?.toString()?.take(49152))
        system.saveState(state)
        super.onSaveInstanceState(state)
    }
    override fun onStart() { super.onStart(); repository.connect() }
    override fun onStop() { repository.disconnect(); mailbox = null; super.onStop() }
    override fun onDestroy() { sheet?.dismiss(); super.onDestroy() }

    companion object { internal const val PEER = "peer" }
}
