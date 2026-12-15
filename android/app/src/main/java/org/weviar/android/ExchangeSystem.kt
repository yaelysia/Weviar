package org.weviar.android

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.MediaStore
import java.util.concurrent.Executors

internal enum class Choice(val title: String, val icon: String) {
    ALBUM("相册", "album"), AUDIO("音频", "audio"), FILE("文件", "file"),
    LINK("链接", "link"), TEXT("文本", "text"), CAMERA("拍摄", "camera")
}

/** All OS interaction stays here. No paths or URIs go across the wire. */
internal class ExchangeSystem(private val activity: Activity, private val notify: (String) -> Unit) {
    companion object {
        private const val PICK = 310
        private const val CAPTURE = 311
        private const val SAVE = 312
        private val copies = Executors.newSingleThreadExecutor()
    }
    private var capture: Uri? = null
    private var saving: String? = null
    fun restore(state: Bundle?) {
        capture = state?.getString("capture")?.let(Uri::parse)
        saving = state?.getString("saving")
    }
    fun saveState(state: Bundle) {
        state.putString("capture", capture?.toString())
        state.putString("saving", saving)
    }

    private fun launch(intent: Intent, code: Int = -1) {
        try { activity.startActivityForResult(intent, code) }
        catch (_: ActivityNotFoundException) {
            if (code == CAPTURE) clear()
            notify("没有找到支持此类型的应用")
        } catch (_: SecurityException) {
            if (code == CAPTURE) clear()
            notify("系统未允许此操作")
        }
    }

    fun pick(choice: Choice) {
        if (choice == Choice.CAMERA) {
            val uri = runCatching { ExchangeProvider.capture(activity) }.getOrElse { return notify("无法创建拍摄文件") }
            capture = uri
            launch(Intent(MediaStore.ACTION_IMAGE_CAPTURE).apply {
                putExtra(MediaStore.EXTRA_OUTPUT, uri)
                clipData = ClipData.newRawUri("photo", uri)
                addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }, CAPTURE)
            return
        }
        if (choice == Choice.ALBUM && android.os.Build.VERSION.SDK_INT >= 33) {
            try {
                val picker = Intent(MediaStore.ACTION_PICK_IMAGES).putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX,
                    minOf(128, MediaStore.getPickImagesMaxLimit()))
                activity.startActivityForResult(picker, PICK)
                return
            } catch (_: ActivityNotFoundException) { /* Use the typed document picker below. */ }
        }
        launch(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = if (choice == Choice.AUDIO) "audio/*" else "*/*"
            if (choice == Choice.ALBUM) putExtra(Intent.EXTRA_MIME_TYPES, arrayOf("image/*", "video/*"))
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }, PICK)
    }

    private fun clear() {
        capture?.let { ExchangeProvider.clearCapture(activity, it) }
        capture = null
    }
    fun result(code: Int, ok: Boolean, intent: Intent?): ExchangeInput? {
        if (code == CAPTURE) {
            val uri = capture ?: return null
            if (!ok) { clear(); return null }
            capture = null
            return ExchangeInput(uris = listOf(uri.toString()), mime = "image/jpeg")
        }
        if (code == SAVE) {
            val token = saving ?: return null
            saving = null
            val target = intent?.data ?: return null
            if (ok && target.scheme == "content" && target.authority != activity.packageName + ".exchange") {
                copies.execute {
                    val message = runCatching {
                        val source = ExchangeProvider.uri(activity, "file", token)
                        requireNotNull(activity.contentResolver.openInputStream(source)).use { input ->
                            requireNotNull(activity.contentResolver.openOutputStream(target, "wt")).use { out -> input.copyTo(out) }
                        }
                        "已保存文件"
                    }.getOrDefault("保存失败，请检查所选位置")
                    activity.runOnUiThread { if (!activity.isDestroyed) notify(message) }
                }
            }
            return null
        }
        return if (code == PICK && ok && intent != null) parse(intent, true) else null
    }

    fun shared(intent: Intent): ExchangeInput? {
        if (intent.action !in setOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) return null
        return runCatching { parse(intent, false) }.getOrElse { notify("分享内容格式不受支持"); null }
    }

    @Suppress("DEPRECATION")
    private fun parse(intent: Intent, pick: Boolean): ExchangeInput? {
        val files = linkedSetOf<Uri>()
        if (pick) intent.data?.let(files::add)
        else if (intent.action == Intent.ACTION_SEND_MULTIPLE)
            intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let(files::addAll)
        else intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)?.let(files::add)
        intent.clipData?.let { clip ->
            for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let(files::add)
        }
        val text = if (pick) "" else intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
            ?: intent.clipData?.let { clip ->
                (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).text?.toString() }.joinToString("\n")
            }.orEmpty()
        if (files.size > 128 || files.any { it.scheme != "content" || it.authority == activity.packageName + ".exchange" }) {
            notify("请选择不超过 128 个可读取的系统文件")
            return null
        }
        ExchangePolicy.inputError(text, files.size, files.isEmpty() && ExchangePolicy.isWebLink(text.trim()))?.let {
            notify(it)
            return null
        }
        return ExchangeInput(text, files.map { it.toString() }, intent.type.orEmpty())
    }

    fun browse(text: String) {
        if (ExchangePolicy.isWebLink(text)) launch(Intent(Intent.ACTION_VIEW, Uri.parse(text)).addCategory(Intent.CATEGORY_BROWSABLE))
        else notify("仅支持打开 HTTP 或 HTTPS 链接")
    }
    fun copy(text: String) {
        activity.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("织域", text))
        notify("已复制")
    }
    fun open(file: Attachment, choose: Boolean = false) {
        val view = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(ExchangeProvider.uri(activity, "file", file.token), ExchangeProvider.mime(file.name, file.type))
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        launch(if (choose) Intent.createChooser(view, "选择打开应用") else view)
    }
    fun save(file: Attachment) {
        saving = file.token
        launch(Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = ExchangeProvider.mime(file.name, file.type)
            putExtra(Intent.EXTRA_TITLE, file.name)
        }, SAVE)
    }
}
