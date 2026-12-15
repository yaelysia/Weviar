package org.weviar.android

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.MatrixCursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import java.io.File
import java.util.UUID

/** Non-exported. Only a single URI receives a temporary grant. Stored
 * attachments are read-only. Only an existing capture slot accepts writes. */
class ExchangeProvider : ContentProvider() {
    companion object {
        fun uri(context: Context, kind: String, token: String): Uri = Uri.Builder().scheme("content")
            .authority(context.packageName + ".exchange").appendPath(kind).appendPath(token).build()

        fun capture(context: Context): Uri {
            val dir = File(context.cacheDir, "captures").apply { mkdirs() }
            dir.listFiles()?.filter { System.currentTimeMillis() - it.lastModified() > 86400000L }?.forEach { it.delete() }
            val token = UUID.randomUUID().toString().replace("-", "")
            check(File(dir, token).createNewFile())
            return uri(context, "camera", token)
        }

        fun clearCapture(context: Context, uri: Uri) {
            if (uri.authority == context.packageName + ".exchange" && uri.pathSegments.firstOrNull() == "camera") {
                val token = uri.lastPathSegment ?: return
                if (token.matches(Regex("[a-f0-9]{32}"))) File(context.cacheDir, "captures/$token").delete()
            }
        }

        fun mime(name: String, declared: String): String {
            val value = declared.substringBefore(';').trim().lowercase()
            if (value != "application/octet-stream" && value.matches(Regex("[a-z0-9.+_-]+/[a-z0-9.+_-]+"))) return value
            return MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase())
                ?: "application/octet-stream"
        }
    }

    private data class Source(val file: File, val name: String, val mime: String, val capture: Boolean)
    private fun source(uri: Uri): Source {
        val ctx = requireNotNull(context)
        val path = uri.pathSegments
        require(uri.authority == ctx.packageName + ".exchange" && path.size == 2 && path[1].matches(Regex("[a-f0-9]{32}")))
        if (path[0] == "camera") {
            val file = File(ctx.cacheDir, "captures/" + path[1])
            require(file.isFile)
            return Source(file, "IMG_" + path[1].take(8) + ".jpg", "image/jpeg", true)
        }
        if (path[0] == "update") {
            val file = AndroidUpdater.apk(ctx)
            require(file.isFile)
            return Source(file, "Weviar.apk", "application/vnd.android.package-archive", false)
        }
        require(path[0] == "file")
        val (file, meta) = StorageStore.get(ctx).attachment(path[1])
        val name = meta.getString("display_name")
        return Source(file, name, mime(name, meta.optString("mime_type")), false)
    }

    override fun onCreate() = true
    override fun getType(uri: Uri) = source(uri).mime
    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val item = source(uri)
        require(mode == "r" || item.capture && mode in setOf("w", "wt", "rw", "rwt"))
        return ParcelFileDescriptor.open(item.file, ParcelFileDescriptor.parseMode(mode) and ParcelFileDescriptor.MODE_CREATE.inv())
    }
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, args: Array<out String>?, order: String?): MatrixCursor {
        val item = source(uri)
        val cols = projection ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        return MatrixCursor(cols).apply {
            addRow(cols.map { when (it) {
                OpenableColumns.DISPLAY_NAME -> item.name
                OpenableColumns.SIZE -> item.file.length()
                else -> null
            } })
        }
    }
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun update(uri: Uri, values: ContentValues?, selection: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, selection: String?, args: Array<out String>?) = 0
}
