package org.weviar.android

import android.app.Activity
import android.app.Dialog
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import android.widget.Button
import android.widget.TextView
import android.widget.Toast
import java.util.UUID

internal class UpdatePanel(private val activity: Activity, private val ui: UiKit, private val service: () -> CoreService?) {
    private var selected = AndroidUpdater.automatic
    private var status = UpdateStatus("")
    private var dialog: Dialog? = null
    private var info: TextView? = null
    private var action: Button? = null
    private var sourcePicker: Button? = null
    private var cancel: Button? = null
    private val item = ui.actionRow("应用更新", "直连 GitHub 或由电脑代下载", "download") { show() }
    val row get() = item.view

    fun attach() = AndroidUpdater.observe {
        status = it
        item.subtitle.text = it.text
        refresh()
    }
    fun detach() = AndroidUpdater.observe(null)

    private fun refresh() {
        info?.text = status.text
        sourcePicker?.isEnabled = !status.busy && !status.ready
        cancel?.apply {
            visibility = if (status.busy) android.view.View.VISIBLE else android.view.View.GONE
            isEnabled = !status.stopping
        }
        action?.apply {
            isEnabled = !status.busy
            text = when {
                status.busy -> "处理中…"
                status.ready && !activity.packageManager.canRequestPackageInstalls() -> "允许安装此来源的应用"
                status.ready -> "打开系统安装器"
                else -> "检查并下载更新"
            }
        }
    }
    private fun show() {
        val body = ui.column()
        info = ui.text(status.text, 15f)
        body.addView(info)
        body.addView(ui.sectionTitle("下载方式"))
        body.addView(ui.text("首次自动检查优先直连，之后优先使用上次成功的来源。失败时自动切换到其他可用来源。", 13f, ui.colors.secondary))
        val sources = AndroidUpdater.sources(service())
        if (selected !in sources) selected = AndroidUpdater.automatic
        val picker = ui.button(selected.name) {
            val options = AndroidUpdater.sources(service())
            android.app.AlertDialog.Builder(activity).setTitle("下载方式")
                .setItems(options.map { it.name }.toTypedArray()) { _, index ->
                    selected = options[index]
                    dialog?.dismiss()
                    show()
                }.show()
        }
        sourcePicker = picker
        body.addView(picker)
        action = ui.button("检查并下载更新", true) {
            if (status.ready) install() else AndroidUpdater.checkNow(activity, service(), selected)
        }
        // Keep the primary action in place if the user taps twice.
        cancel = ui.button("取消检查或下载") { AndroidUpdater.cancel() }
        body.addView(cancel)
        body.addView(action)
        refresh()
        dialog = ui.sheet("应用更新", body)
    }
    private fun install() {
        try {
            if (!activity.packageManager.canRequestPackageInstalls()) {
                activity.startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + activity.packageName)))
                return
            }
            if (!AndroidUpdater.apk(activity).isFile) {
                AndroidUpdater.checkNow(activity, service(), selected)
                return
            }
            val uri = ExchangeProvider.uri(activity, "update", UUID.randomUUID().toString().replace("-", ""))
            activity.startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        } catch (_: Exception) {
            Toast.makeText(activity, "系统未能打开安装器，请检查安装权限。", Toast.LENGTH_LONG).show()
        }
    }
}
