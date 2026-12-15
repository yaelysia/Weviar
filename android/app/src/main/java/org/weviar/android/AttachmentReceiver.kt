package org.weviar.android

import android.os.ParcelFileDescriptor
import org.json.JSONObject
import org.weviar.core.NativeCore
import org.weviar.core.NativeFd
import java.io.File
import java.io.FileOutputStream
import java.util.UUID
import java.util.concurrent.Executors

/** A receipt acknowledges the message. Download off the control callback and
 * off the UI/service command queue, one file at a time, without polling. */
internal class AttachmentReceiver(
    private val store: StorageStore,
    private val directory: File,
    private val current: () -> NativeCore?,
) {
    companion object {
        private val queue = Executors.newSingleThreadExecutor { Thread(it, "weviar-inbox") }
    }

    private val borrow = Any()
    fun drain() = synchronized(borrow) { }

    fun start(id: String) {
        val core = current() ?: error("请先启动节点。")
        val row = store.beginAttachments(id)
        queue.execute {
            try {
                val sender = row.getJSONObject("sender")
                val files = row.getJSONObject("content").getJSONArray("files")
                for (i in row.getInt("saved") until files.length()) {
                    val ref = files.getJSONObject(i)
                    val stage = File(directory, "receive-" + token() + ".part")
                    try {
                        val meta = synchronized(borrow) {
                            check(current() === core)
                            download(core, sender, ref, stage)
                        }
                        check(current() === core)
                        store.publishAttachment(id, i, stage, meta.put("inbox_grant", row.getLong("inbox_grant")))
                    } finally { stage.delete() }
                }
            } catch (_: Exception) { store.interruptAttachments(id) }
        }
    }

    private fun token() = UUID.randomUUID().toString().replace("-", "")

    private fun download(core: NativeCore, sender: JSONObject, ref: JSONObject, file: File): JSONObject {
        val operation = JSONObject().put("method", "storage").put("operation",
            JSONObject().put("method", "storage.stat").put("reference", ref))
        val request = JSONObject().put("protocol", 1).put("request_id", token())
            .put("deadline_unix_ms", System.currentTimeMillis() + 30_000).put("operation", operation)
        val target = JSONObject().put("member", sender)
        val reply = JSONObject(core.call(target.toString(), request.toString())).getJSONObject("response")
        check(reply.optString("status") == "ok")
        val meta = reply.getJSONObject("result")
        val size = meta.getLong("size")
        require(!meta.getBoolean("directory") && size >= 0 && size < directory.usableSpace)
        require(meta.getString("name").isNotBlank() && !ref.isNull("version"))
        check(file.createNewFile())
        FileOutputStream(file).use { out ->
            val fd = ParcelFileDescriptor.dup(out.fd).detachFd()
            val count = core.nativeReceiveAttachment(sender.toString(), ref.toString(), token(), NativeFd(fd, 0uL, size.toULong()))
            out.fd.sync()
            check(count.toLong() == size && file.length() == size)
        }
        return meta
    }
}
