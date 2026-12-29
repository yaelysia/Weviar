package org.weviar.android

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ImageDecoder
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Base64
import java.io.ByteArrayOutputStream

/** A picture or file that goes out with the next message. */
internal class AgentFile(val name: String, val type: String, val data: ByteArray) {
    fun encoded(): String = Base64.encodeToString(data, Base64.NO_WRAP)
    fun url(): String = "data:$type;base64," + encoded()
}

/**
 * Files waiting beside a draft, by the same key as its text. They stay in memory: rotating the
 * screen keeps them, and nothing of them is written to the phone.
 */
internal object SessionFiles {
    private const val EDGE = 1568
    private const val KEEP = 400_000
    private val waiting = HashMap<String, List<AgentFile>>()

    fun of(key: String): List<AgentFile> = waiting[key].orEmpty()
    fun set(key: String, files: List<AgentFile>) { if (files.isEmpty()) waiting.remove(key) else waiting[key] = files }

    /** Runs off the main thread. Photos are scaled to what the models look at, which also keeps the upload short. */
    fun read(context: Context, uri: Uri): AgentFile {
        val resolver = context.contentResolver
        var name = ""
        var size = -1L
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)?.use { row ->
            if (row.moveToFirst()) {
                name = row.getString(0).orEmpty()
                if (!row.isNull(1)) size = row.getLong(1)
            }
        }
        val type = resolver.getType(uri).orEmpty().ifEmpty { "application/octet-stream" }
        name = name.substringAfterLast('/').ifEmpty { if (type.startsWith("image/")) "图片" else "文件" }
        if (type.startsWith("image/") && (type !in agentPictures || size !in 1..KEEP)) return shrink(context, uri, name)
        val data = resolver.openInputStream(uri)?.use { it.readNBytes(AGENT_FILES_LIMIT + 1) } ?: throw IllegalStateException("读不到 $name，请重新选择。")
        if (data.size > AGENT_FILES_LIMIT) throw IllegalStateException("$name 超过 2 MB。先在「存储」里复制到那台设备，再在消息里写明路径。")
        return AgentFile(name, type, data)
    }

    private fun shrink(context: Context, uri: Uri, name: String): AgentFile {
        val picture = try {
            ImageDecoder.decodeBitmap(ImageDecoder.createSource(context.contentResolver, uri)) { decoder, info, _ ->
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                val (width, height) = fitPicture(info.size.width, info.size.height, EDGE)
                decoder.setTargetSize(width, height)
            }
        } catch (_: Exception) { throw IllegalStateException("$name 不是可以识别的图片。") }
        // JPEG has no transparency, and an empty background would turn black.
        val flat = if (!picture.hasAlpha()) picture else Bitmap.createBitmap(picture.width, picture.height, Bitmap.Config.ARGB_8888).also {
            Canvas(it).apply { drawColor(Color.WHITE); drawBitmap(picture, 0f, 0f, null) }
        }
        val out = ByteArrayOutputStream()
        flat.compress(Bitmap.CompressFormat.JPEG, 85, out)
        return AgentFile(name.substringBeforeLast('.') + ".jpg", "image/jpeg", out.toByteArray())
    }
}
