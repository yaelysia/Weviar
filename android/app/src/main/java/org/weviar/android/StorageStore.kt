package org.weviar.android

import android.content.Context
import android.content.Intent
import android.database.Cursor
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.UUID

/** Local provider state. Document URIs and paths never cross the native wire. */
internal class StorageStore private constructor(private val context: Context) {
    companion object {
        private const val MAX_PAGE_ENTRIES = 20_000
        @Volatile private var instance: StorageStore? = null
        @Volatile internal var onEvent: ((StorageEvent, String) -> Unit)? = null
        fun get(context: Context): StorageStore = instance ?: synchronized(this) {
            instance ?: StorageStore(context.applicationContext).also { instance = it }
        }
        private val columns = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_FLAGS, DocumentsContract.Document.COLUMN_LAST_MODIFIED,
        )
        private fun id() = UUID.randomUUID().toString().replace("-", "")
    }

    class Failure(val code: String, message: String, val execution: String = "not_started") : Exception(message)
    data class Descriptor(val fd: ParcelFileDescriptor, val offset: Long, val length: Long?)
    private data class Resolved(val root: JSONObject, val token: String, val locator: String)
    private data class Page(val parent: String, val generation: Long, val parameters: String, val expires: Long, val total: Int, val entries: List<JSONObject>)
    private val directory = File(context.noBackupFilesDir, "storage").apply { mkdirs() }
    private val importsDir = File(directory, "share-staging").apply { mkdirs() }
    private val stateFile = AtomicFile(File(directory, "state.json"))
    private val resolver = context.contentResolver
    private val pages = linkedMapOf<String, Page>()
    private val locatorTokens = mutableMapOf<String, String>()
    @Volatile var revision = 0L
        private set
    private val state = if (stateFile.baseFile.exists()) {
        stateFile.openRead().use { JSONObject(it.bufferedReader(Charsets.UTF_8).readText()) }
    } else JSONObject().put("version", 1).put("roots", JSONObject()).put("objects", JSONObject())
        .put("intents", JSONObject()).put("inbox", JSONArray()).put("outbox", JSONArray())
    private val history = StorageHistory(directory, state.also { require(it.optInt("version") == 1) })
    private val roots get() = state.getJSONObject("roots")
    private val objects get() = state.getJSONObject("objects")
    private val intents get() = state.getJSONObject("intents")

    init {
        require(state.optInt("version") == 1) { "Unsupported storage state" }
        objects.keys().forEach { key -> objects.getJSONObject(key).let {
            locatorTokens[it.getString("root") + ":" + it.getString("locator")] = key
        } }
        ensureManaged("inbox", "收件文件")
        ensureManaged("outbox", "待发送文件")
        directory.listFiles()?.filter { it.name.matches(Regex("receive-[a-f0-9]{32}[.]part")) }?.forEach { it.delete() }
        // Older builds staged in outbox. A name alone cannot prove a file there is ours.
        importsDir.listFiles()?.forEach {
            if (it.isDirectory && it.name.matches(Regex("[a-f0-9]{32}"))) endShareImport(it.name)
            else if (it.isFile) it.delete()
        }
        intents.keys().forEach { key -> intents.getJSONObject(key).let {
            if (it.optString("state") in setOf("streaming", "creating", "created")) it.put("state", "unknown")
        } }
        save()
    }

    @Synchronized fun setOwner(profile: JSONObject) {
        val owner = JSONObject().put("endpoint", profile.getString("endpoint"))
            .put("member", profile.getString("member")).put("incarnation", profile.getString("incarnation"))
        val old = state.optJSONObject("owner")
        if (old != null && sameMember(old, owner)) return
        if (old != null) {
            roots.keys().forEach { key -> roots.getJSONObject(key).apply {
                put("enabled", false); put("grant_version", getLong("grant_version") + 1)
            } }
        }
        state.put("owner", owner)
        save()
    }

    private fun ensureManaged(key: String, name: String) {
        if (roots.has(key)) return
        val folder = File(directory, key).canonicalFile.apply { mkdirs() }
        val token = id()
        roots.put(key, JSONObject().put("id", key).put("name", name).put("kind", "managed")
            .put("locator", folder.absolutePath).put("root_object", token).put("grant_version", 1)
            .put("enabled", true).put("read", true).put("write", true))
        objects.put(token, JSONObject().put("root", key).put("locator", folder.absolutePath))
        locatorTokens[key + ":" + folder.absolutePath] = token
    }

    @Synchronized fun grant(tree: Uri, flags: Int): JSONObject {
        if (!DocumentsContract.isTreeUri(tree)) fail("invalid_request", "请选择一个目录。")
        val granted = flags and (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        if (granted and Intent.FLAG_GRANT_READ_URI_PERMISSION == 0) fail("permission_denied", "目录没有读取授权。")
        // Inspect under the temporary picker grant before persisting anything.
        val document = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
        val metadata = query(document)
        val existing = roots.keys().asSequence().map { roots.getJSONObject(it) }
            .firstOrNull { it.optString("kind") == "saf" && it.optString("locator") == tree.toString() }
        // First save a disabled, manageable entry. Even a process death after
        // takePersistableUriPermission leaves a way to resume or revoke it.
        val baseline = existing ?: JSONObject().put("id", id()).put("root_object", id()).put("grant_version", 0)
            .put("kind", "saf").put("locator", tree.toString()).put("name", metadata.getString("name"))
            .put("read", true).put("write", false).put("enabled", false)
            .put("provider_capabilities", metadata.getJSONObject("capabilities"))
        val key = baseline.getString("id")
        val token = baseline.getString("root_object")
        if (existing == null) {
            roots.put(key, baseline)
            objects.put(token, JSONObject().put("root", key).put("locator", document.toString()))
            locatorTokens["$key:$document"] = token
            try { save() }
            catch (error: Exception) {
                roots.remove(key); objects.remove(token); locatorTokens.remove("$key:$document")
                throw error
            }
        }
        val root = JSONObject(baseline.toString()).put("name", metadata.getString("name"))
            .put("provider_capabilities", metadata.getJSONObject("capabilities"))
            .put("write", granted and Intent.FLAG_GRANT_WRITE_URI_PERMISSION != 0)
            .put("enabled", true).put("grant_version", baseline.getLong("grant_version") + 1)
        resolver.takePersistableUriPermission(tree, granted)
        roots.put(key, root)
        pages.clear()
        try { save() }
        catch (error: Exception) {
            // Keep the prior entry and all pre-existing permissions intact.
            roots.put(key, baseline)
            throw error
        }
        return rootEntry(root)
    }

    @Synchronized fun setEnabled(rootId: String, enabled: Boolean): JSONObject {
        val root = roots.optJSONObject(rootId) ?: fail("not_found", "目录授权不存在。")
        if (root.getBoolean("enabled") != enabled) {
            root.put("enabled", enabled).put("grant_version", root.getLong("grant_version") + 1)
            pages.clear(); save()
        }
        return rootEntry(root)
    }

    @Synchronized fun revokeSystemGrant(rootId: String): JSONObject {
        val root = roots.optJSONObject(rootId) ?: fail("not_found", "目录授权不存在。")
        if (root.getString("kind") != "saf") fail("invalid_request", "此目录不是系统授权目录。")
        val tree = Uri.parse(root.getString("locator"))
        resolver.persistedUriPermissions.firstOrNull { it.uri == tree }?.let { permission ->
            val flags = (if (permission.isReadPermission) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
                (if (permission.isWritePermission) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
            resolver.releasePersistableUriPermission(tree, flags)
        }
        root.put("enabled", false).put("grant_version", root.getLong("grant_version") + 1)
        pages.clear(); save()
        return rootEntry(root)
    }

    @Synchronized fun localStatus(): JSONObject = JSONObject().apply {
        put("roots", JSONArray(roots.keys().asSequence().map { rootEntry(roots.getJSONObject(it)) }.toList()))
        put("inbox", localMessages("inbox", this)).put("outbox", localMessages("outbox", this))
        put("unread", history.unread())
        put("tasks", history.window("tasks", this))
    }

    @Synchronized fun olderHistory(messages: Boolean, latest: Boolean): JSONObject {
        for (box in if (messages) listOf("inbox", "outbox") else listOf("tasks")) history.older(box, latest)
        changed()
        return JSONObject()
    }

    private fun saveRecord(box: String, row: JSONObject) {
        history.put(box, row)
        changed()
    }

    @Synchronized fun control(request: JSONObject, completedStreamVerified: Boolean = false): JSONObject {
        val op = request.getJSONObject("operation")
        val caller = request.getJSONObject("caller")
        return when (op.getString("method")) {
            "storage.roots" -> JSONObject().put("roots", JSONArray(roots.keys().asSequence().map {
                rootEntry(roots.getJSONObject(it))
            }.toList()))
            "storage.list" -> list(op)
            "storage.stat" -> entry(resolve(op.getJSONObject("reference")))
            "storage.begin_write" -> begin(request, directory = false)
            "storage.mkdir" -> begin(request, directory = true)
            "storage.receipt" -> receipt(intent(op.getString("intent_id"), caller))
            "storage.finish" -> finish(op, caller, completedStreamVerified)
            "storage.write_closed" -> {
                if (!completedStreamVerified) fail("invalid_request", "仅接受本机写入流关闭通知。")
                writeClosed(op, caller, request.getString("request_id"))
            }
            "storage.abort" -> abort(op, caller)
            "content.receive" -> receive(request)
            "content.receipt" -> contentReceipt(op.getString("item_id"), caller)
            "content.inbox" -> JSONObject().put("items", history.latestInbox(op.optInt("limit", 100)))
            "content.mark_read" -> markRead(op.getString("item_id"))
            else -> fail("unsupported_capability", "该存储操作未提供。")
        }
    }

    @Synchronized fun openRead(request: JSONObject): Descriptor {
        val op = request.getJSONObject("operation")
        val resolved = resolve(op.getJSONObject("reference"))
        val meta = entry(resolved)
        if (meta.getBoolean("directory")) fail("invalid_request", "不能将目录作为文件读取。")
        if (!meta.getJSONObject("capabilities").optBoolean("read")) fail("unsupported_capability", "该对象未提供原始可读流。")
        val start = op.optLong("offset", 0)
        if (start < 0) fail("invalid_request", "读取偏移量无效。")
        if (start > 0 && (op.getJSONObject("reference").stringOr("version", "").isBlank() ||
                meta.isNull("version") || start > meta.getLong("size"))) {
            fail("conflict", "续读需要可核对的来源版本和长度。")
        }
        val fd: ParcelFileDescriptor
        val offset: Long
        val length: Long?
        if (resolved.root.getString("kind") == "saf") {
            val asset = resolver.openAssetFileDescriptor(Uri.parse(resolved.locator), "r")
                ?: fail("unavailable", "提供方没有返回可读文件。")
            try {
                fd = ParcelFileDescriptor.dup(asset.parcelFileDescriptor.fileDescriptor)
                offset = asset.startOffset
                length = asset.declaredLength.takeIf { it >= 0 }
            } finally { asset.close() }
        } else {
            val file = managedFile(resolved)
            fd = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
            offset = 0
            length = file.length()
        }
        if (start == 0L) return Descriptor(fd, offset, length)
        try {
            if (offset < 0 || start > Long.MAX_VALUE - offset || (length != null && start > length)) {
                fail("conflict", "读取范围超出文件边界。")
            }
            // SAF may return a pipe or a slice of a larger backing file.
            // Never assume random access from the document name or MIME type.
            try {
                Os.lseek(fd.fileDescriptor, offset + start, OsConstants.SEEK_SET)
            } catch (error: android.system.ErrnoException) {
                if (error.errno == OsConstants.ESPIPE || error.errno == OsConstants.EINVAL) {
                    fail("unsupported_capability", "此文件提供方只支持顺序读取。")
                }
                throw error
            }
            return Descriptor(fd, offset + start, length?.minus(start))
        } catch (error: Exception) {
            fd.close()
            throw error
        }
    }

    @Synchronized fun openWrite(request: JSONObject): Descriptor {
        val op = request.getJSONObject("operation")
        val record = intent(op.getString("intent_id"), request.getJSONObject("caller"))
        val reference = record.optJSONObject("object") ?: fail("result_unknown", "文件创建结果未知，不能重放。", "unknown")
        val resolved = resolve(reference, write = true, checkVersion = false)
        val managed = resolved.root.getString("kind") == "managed"
        if (op.getString("method") == "storage.resume_write") {
            val start = op.getLong("offset")
            val length = op.getLong("length")
            val total = record.getJSONObject("request").optLong("size", -1)
            if (!managed || record.getString("state") !in setOf("streaming", "unknown") ||
                record.optString("stream_id") != op.getString("previous") ||
                start <= 0 || length <= 0 || total <= start || total - start != length) {
                fail("conflict", "原文件意图或续写范围不匹配。")
            }
            // The native side checks the prefix digest on this same descriptor
            // before writing. Never create or truncate when resuming.
            val fd = ParcelFileDescriptor.open(managedFile(resolved), ParcelFileDescriptor.MODE_READ_WRITE)
            try {
                if (fd.statSize != start) fail("conflict", "已写入长度发生变化。")
                record.put("state", "streaming").put("stream_id", request.getString("request_id"))
                save()
                return Descriptor(fd, start, length)
            } catch (error: Exception) {
                fd.close()
                throw error
            }
        }
        if (record.getString("state") != "ready") fail("invalid_state", "文件没有处于可开始写入的状态。")
        if (op.optLong("offset", 0) != 0L) fail("unsupported_capability", "未完成的文件需要从头传输。")
        if (managed) record.put("stream_id", request.getString("request_id"))
        else {
            // A previously created URI can now point at a different document.
            verifyEmptyDocument(record, resolved, entry(resolved))
            record.put("saf_stream", request.getString("request_id"))
        }
        record.put("state", "streaming"); save()
        return try {
            val fd = if (resolved.root.getString("kind") == "saf") {
                resolver.openFileDescriptor(Uri.parse(resolved.locator), "wt")
                    ?: fail("unavailable", "提供方没有返回可写文件。")
            } else ParcelFileDescriptor.open(managedFile(resolved),
                ParcelFileDescriptor.MODE_WRITE_ONLY or ParcelFileDescriptor.MODE_TRUNCATE)
            Descriptor(fd, 0, null)
        } catch (error: Exception) {
            record.put("state", "unknown"); save(); throw error
        }
    }

    private fun begin(request: JSONObject, directory: Boolean): JSONObject {
        val op = request.getJSONObject("operation")
        val caller = request.getJSONObject("caller")
        val intentId = if (directory) request.getString("request_id") else op.getString("intent_id")
        if (!intentId.matches(Regex("[A-Za-z0-9_-]{1,128}"))) fail("invalid_request", "文件意图编号无效。")
        val parentRef = op.getJSONObject("parent")
        val parent = resolve(parentRef, write = true)
        val name = op.getString("name")
        validateName(name)
        if (op.has("size") && !op.isNull("size") && op.getLong("size") < 0) fail("invalid_request", "文件大小无效。")
        val descriptor = JSONObject().put("caller", caller).put("parent", parentRef).put("name", name)
            .put("directory", directory).put("size", op.opt("size") ?: JSONObject.NULL)
            .put("mime_type", if (directory) DocumentsContract.Document.MIME_TYPE_DIR else op.stringOr("mime_type", "application/octet-stream"))
        intents.optJSONObject(intentId)?.let {
            if (canonical(it.getJSONObject("request")) != canonical(descriptor)) fail("request_conflict", "此文件意图编号已用于不同参数。")
            if (directory) {
                return it.optJSONObject("entry")?.takeIf { _ -> it.getString("state") == "completed" }
                    ?: fail("result_unknown", "目录创建尚无完成回执。", "unknown")
            }
            return receipt(it)
        }
        if (!entry(parent).getBoolean("directory")) fail("invalid_request", "目标不是目录。")
        children(parent, name).firstOrNull()?.let {
            if (directory && it.getBoolean("directory")) { save(); return it }
            fail("conflict", "目标目录已存在同名对象。")
        }
        val record = JSONObject().put("intent_id", intentId).put("state", "creating")
            .put("request", descriptor).put("created_at_ms", System.currentTimeMillis())
        intents.put(intentId, record)
        save() // Do not recreate after a crash across the provider side effect.
        try {
            val locator = if (parent.root.getString("kind") == "saf") {
                val created = DocumentsContract.createDocument(resolver, Uri.parse(parent.locator),
                    descriptor.getString("mime_type"), name) ?: fail("unavailable", "提供方拒绝创建文件。")
                created.toString()
            } else {
                val created = File(managedFile(parent), name)
                val success = if (directory) created.mkdir() else created.createNewFile()
                if (!success) fail("conflict", "目标目录已经存在同名对象。")
                created.absolutePath
            }
            val created = Resolved(parent.root, token(parent.root, locator), locator)
            record.put("object", reference(created, null)).put("state", "created")
            save()
            val metadata = entry(created)
            if (metadata.getString("name") != name) {
                deleteCreated(created)
                record.put("state", "aborted").put("reason", "provider_renamed")
                save()
                fail("conflict", "提供方修改了目标名称，本次对象已清理。")
            }
            if (!directory && parent.root.getString("kind") == "saf")
                record.put("created_stamp", fileStamp(Uri.parse(locator)))
            record.put("state", if (directory) "completed" else "ready")
                .put("object", metadata.getJSONObject("object")).put("entry", metadata)
            save()
            return if (directory) metadata else receipt(record)
        } catch (error: Exception) {
            if (record.getString("state") == "creating") { record.put("state", "unknown"); save() }
            throw error
        }
    }

    private fun verifyEmptyDocument(record: JSONObject, resolved: Resolved, current: JSONObject) {
        val version = record.optJSONObject("object")?.stringOr("version", "")
        val stamp = record.stringOr("created_stamp", "")
        val uri = Uri.parse(resolved.locator)
        fun changed(): Nothing = fail("conflict", "无法确认空文件仍属于本次创建，已保留原对象。")
        fun checkEntry(item: JSONObject) {
            if (item.getBoolean("directory") || (!item.isNull("size") && item.getLong("size") != 0L) ||
                (!version.isNullOrBlank() && item.stringOr("version", "") != version) ||
                item.getString("name") != record.getJSONObject("request").getString("name")) changed()
        }
        if (record.optString("state") != "ready") changed()
        checkEntry(current)
        if (stamp.isNotEmpty()) {
            if (!stamp.endsWith(":0") || fileStamp(uri) != stamp) changed()
        } else {
            // Virtual providers may report a stale zero size. Never use it alone
            // as authority to truncate or delete a potentially reused document.
            if (resolver.openInputStream(uri)?.use { it.read() == -1 } != true) changed()
            checkEntry(entry(resolved))
        }
    }

    // The core calls this after dropping the stream, including on cancellation.
    // It is never reconstructed from a document that may have changed later.
    private fun writeClosed(op: JSONObject, caller: JSONObject, stream: String): JSONObject {
        val record = intent(op.getString("intent_id"), caller)
        if (record.optString("saf_stream") != stream || record.optString("state") != "streaming" ||
            record.has("closed")) return JSONObject()
        val resolved = resolve(record.getJSONObject("object"), write = true, checkVersion = false)
        val current = entry(resolved)
        val stamp = fileStamp(Uri.parse(resolved.locator))
        record.put("closed", JSONObject().put("stream", stream).put("bytes", op.getLong("bytes"))
            .put("digest", op.getString("digest")).put("version", current.opt("version"))
            .put("stamp", stamp).put("writer_matched", stamp != null && stamp == op.stringOr("writer_stamp", "")))
        save()
        return JSONObject()
    }

    // Filesystem-backed SAF providers expose an inode and nanosecond change
    // time. A pipe/virtual document must be verified by content instead.
    private fun fileStamp(uri: Uri): String? = runCatching {
        resolver.openFileDescriptor(uri, "r")?.use { file ->
            val stat = Os.fstat(file.fileDescriptor)
            if (OsConstants.S_ISREG(stat.st_mode))
                "${stat.st_dev}:${stat.st_ino}:${stat.st_ctim.tv_sec}:${stat.st_ctim.tv_nsec}:${stat.st_size}"
            else null
        }
    }.getOrNull()

    private fun verifyDocument(record: JSONObject, resolved: Resolved, current: JSONObject, deleting: Boolean) {
        val closed = record.optJSONObject("closed")
        val uri = Uri.parse(resolved.locator)
        fun changed(): Nothing = fail("conflict", "未完成文件已变化或无法确认归属，已保留原对象。")
        if (current.getBoolean("directory") || closed == null || closed.getString("stream") != record.optString("saf_stream") ||
            current.getString("name") != record.getJSONObject("request").getString("name") ||
            closed.stringOr("version", "") != current.stringOr("version", "")) changed()
        val stamp = closed.stringOr("stamp", "")
        if (stamp.isNotEmpty() && fileStamp(uri) != stamp) changed()
        if (!deleting && stamp.isNotEmpty() && closed.optBoolean("writer_matched") &&
            record.getString("state") == "streaming") return
        // Recovery, deletion and providers without a stable file identity:
        // metadata alone cannot distinguish a same-size edit under a reused ID.
        val digest = java.security.MessageDigest.getInstance("SHA-256")
        val expected = closed.getLong("bytes")
        var read = 0L
        resolver.openInputStream(uri)?.use { input ->
            val buffer = ByteArray(128 * 1024)
            while (true) {
                val count = input.read(buffer)
                if (count < 0) break
                read += count
                if (read > expected) changed()
                digest.update(buffer, 0, count)
            }
        } ?: changed()
        val actual = digest.digest().joinToString("") { "%02x".format(it) }
        val latest = entry(resolved)
        if (read != expected || actual != closed.getString("digest") || latest.getBoolean("directory") ||
            latest.getString("name") != current.getString("name") ||
            (stamp.isNotEmpty() && fileStamp(uri) != stamp) ||
            latest.stringOr("version", "") != current.stringOr("version", "")) changed()
    }

    private fun finish(op: JSONObject, caller: JSONObject, completedStreamVerified: Boolean): JSONObject {
        val record = intent(op.getString("intent_id"), caller)
        val status = record.getString("state")
        if (status == "completed") return receipt(record)
        if (status != "streaming" && !(status == "unknown" && completedStreamVerified)) {
            fail("invalid_state", "文件未完成写入。")
        }
        val bytes = op.getLong("bytes_written")
        if (bytes < 0) fail("invalid_request", "写入字节数无效。")
        val expected = record.getJSONObject("request").opt("size")
        if (expected is Number && expected.toLong() != bytes) fail("incomplete", "写入长度与请求不一致。")
        val resolved = resolve(record.getJSONObject("object"), write = true, checkVersion = false)
        val metadata = entry(resolved)
        if (resolved.root.getString("kind") == "saf") {
            verifyDocument(record, resolved, metadata, deleting = false)
            if (record.getJSONObject("closed").getLong("bytes") != bytes)
                fail("incomplete", "文件关闭时确认的写入长度与提交的长度不一致。")
        }
        val observed = metadata.opt("size")
        if (observed is Number && observed.toLong() != bytes) fail("incomplete", "提供方报告的文件长度与已写入字节不一致。")
        record.put("state", "completed").put("bytes_written", bytes)
            .put("object", metadata.getJSONObject("object")).put("entry", metadata)
            .put("completed_at_ms", System.currentTimeMillis())
        save()
        onEvent?.invoke(StorageEvent.FILE, record.getString("intent_id"))
        return receipt(record)
    }

    private fun abort(op: JSONObject, caller: JSONObject): JSONObject {
        val record = intent(op.getString("intent_id"), caller)
        if (record.getString("state") in setOf("completed", "aborted")) return receipt(record)
        val obj = record.optJSONObject("object") ?: fail("result_unknown", "创建结果未知，未猜测或删除其他对象。", "unknown")
        val resolved = resolve(obj, write = true, checkVersion = false)
        if (resolved.root.getString("kind") == "saf") {
            val current = entry(resolved)
            if (record.has("saf_stream")) verifyDocument(record, resolved, current, deleting = true)
            else verifyEmptyDocument(record, resolved, current)
        }
        deleteCreated(resolved)
        record.put("state", "aborted").put("completed_at_ms", System.currentTimeMillis())
        pages.clear(); save()
        return receipt(record)
    }

    private fun intent(id: String, caller: JSONObject): JSONObject {
        val value = intents.optJSONObject(id) ?: fail("not_found", "文件意图不存在。")
        if (!sameMember(value.getJSONObject("request").getJSONObject("caller"), caller)) fail("permission_denied", "文件意图属于其他调用成员。")
        return value
    }

    private fun receipt(record: JSONObject): JSONObject = JSONObject().put("intent_id", record.getString("intent_id"))
        .put("state", if (record.getString("state") == "creating") "unknown" else record.getString("state"))
        .put("object", record.optJSONObject("object") ?: JSONObject.NULL).put("entry", record.optJSONObject("entry") ?: JSONObject.NULL)
        .put("resume_request", record.opt("stream_id") ?: JSONObject.NULL)
        .put("bytes_written", record.opt("bytes_written") ?: JSONObject.NULL).put("atomic_publish", false)

    private fun deleteCreated(resolved: Resolved) {
        val success = if (resolved.root.getString("kind") == "saf") DocumentsContract.deleteDocument(resolver, Uri.parse(resolved.locator))
            else managedFile(resolved).delete()
        if (!success) fail("cleanup_failed", "本次创建的对象未能删除。", "unknown")
        objects.remove(resolved.token)
        locatorTokens.remove(resolved.root.getString("id") + ":" + resolved.locator)
    }

    private fun list(op: JSONObject): JSONObject {
        val resolved = resolve(op.getJSONObject("reference"))
        val key = resolved.root.getString("id") + ":" + resolved.token
        val limit = op.optInt("limit", 200).coerceIn(1, 500)
        val query = op.stringOr("query", "").lowercase()
        val sort = op.stringOr("sort", "name")
        val order = op.stringOr("order", "asc")
        if (sort !in setOf("name", "type", "size", "modified") || order !in setOf("asc", "desc") || query.length > 256) {
            fail("invalid_request", "目录排序或筛选参数无效。")
        }
        val parameters = JSONObject().put("query", query).put("sort", sort).put("order", order).toString()
        val now = System.currentTimeMillis()
        pages.entries.removeAll { it.value.expires <= now }
        val after = op.stringOr("after", "")
        val page: Page
        val pageId: String
        val offset: Int
        if (after.isNotEmpty()) {
            val split = after.split(':')
            if (split.size != 2) fail("invalid_request", "分页游标无效。")
            pageId = split[0]; offset = split[1].toIntOrNull() ?: fail("invalid_request", "分页游标无效。")
            page = pages[pageId] ?: fail("snapshot_expired", "目录快照已过期，请重新打开目录。")
            if (page.parent != key || page.generation != resolved.root.getLong("grant_version") || page.parameters != parameters || offset !in 0..page.entries.size) {
                fail("stale_reference", "分页游标不属于当前目录授权。")
            }
        } else {
            pageId = id(); offset = 0
            val comparator = when (sort) {
                "size" -> compareBy<JSONObject> { it.optLong("size", -1) }
                "modified" -> compareBy<JSONObject> { it.optLong("modified_ms", -1) }
                "type" -> compareBy<JSONObject> { !it.getBoolean("directory") }.thenBy { it.optString("mime_type") }
                else -> compareBy<JSONObject> { it.getString("name").lowercase() }
            }.thenBy { it.getString("name") }.thenBy { it.getJSONObject("object").getString("object_id") }
            val knownObjects = objects.length()
            val all = children(resolved)
            val entries = all.filter { it.getString("name").lowercase().contains(query) }
                .sortedWith(if (order == "desc") comparator.reversed() else comparator)
            page = Page(key, resolved.root.getLong("grant_version"), parameters, now + 120_000, all.size, entries)
            var cachedEntries = pages.values.sumOf { it.entries.size }
            while (pages.isNotEmpty() && (pages.size >= 16 || cachedEntries + entries.size > MAX_PAGE_ENTRIES)) {
                cachedEntries -= pages.remove(pages.keys.first())!!.entries.size
            }
            pages[pageId] = page
            // A new in-memory page does not change durable state. Persist only
            // newly issued ObjectRefs; repeated browsing must not rewrite history.
            if (objects.length() != knownObjects) save()
        }
        val end = minOf(offset + limit, page.entries.size)
        return JSONObject().put("entries", JSONArray(page.entries.subList(offset, end)))
            .put("total", page.total).put("matched", page.entries.size)
            .put("next", if (end < page.entries.size) "$pageId:$end" else JSONObject.NULL)
    }

    private fun children(parent: Resolved, name: String? = null): List<JSONObject> {
        if (!entry(parent).getBoolean("directory")) fail("invalid_request", "对象不是目录。")
        val result = mutableListOf<JSONObject>()
        if (parent.root.getString("kind") == "saf") {
            val tree = Uri.parse(parent.root.getString("locator"))
            val childUri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, DocumentsContract.getDocumentId(Uri.parse(parent.locator)))
            resolver.query(childUri, columns, null, null, null)?.use { cursor ->
                while (cursor.moveToNext()) {
                    if (name != null && cursor.getString(cursor.getColumnIndexOrThrow(columns[1])) != name) continue
                    if (result.size >= MAX_PAGE_ENTRIES) fail("payload_too_large", "该目录超过当前单目录快照上限。")
                    val document = DocumentsContract.buildDocumentUriUsingTree(tree, cursor.getString(cursor.getColumnIndexOrThrow(columns[0])))
                    val child = Resolved(parent.root, token(parent.root, document.toString()), document.toString())
                    result.add(withReference(child, metadata(cursor)))
                    if (name != null) break
                }
            } ?: fail("unavailable", "提供方没有返回目录内容。")
        } else {
            val files = managedFile(parent).listFiles() ?: fail("unavailable", "目录暂时不可读。")
            if (name == null && files.size > MAX_PAGE_ENTRIES) fail("payload_too_large", "该目录超过当前单目录快照上限。")
            for (file in files) {
                if (name != null) {
                    val stored = locatorTokens[parent.root.getString("id") + ":" + file.absolutePath]?.let { objects.optJSONObject(it) }
                    if ((stored?.optString("display_name", file.name) ?: file.name) != name) continue
                }
                if (file.canonicalPath == file.absolutePath) {
                    result.add(entry(Resolved(parent.root, token(parent.root, file.absolutePath), file.absolutePath)))
                    if (name != null) break
                }
            }
        }
        return result
    }

    private fun rootEntry(root: JSONObject): JSONObject {
        val granted = granted(root)
        val resolved = Resolved(root, root.getString("root_object"), objects.getJSONObject(root.getString("root_object")).getString("locator"))
        return JSONObject().put("object", reference(resolved, null)).put("name", root.getString("name"))
            .put("directory", true).put("size", JSONObject.NULL).put("version", JSONObject.NULL)
            .put("granted", granted).put("enabled", root.getBoolean("enabled")).put("system_directory", root.getString("kind") == "saf")
            .put("capabilities", scopedCapabilities(
                root.optJSONObject("provider_capabilities") ?: capabilities(true, root.getString("kind") == "managed", root.getString("kind") == "managed"),
                root, granted))
    }

    private fun resolve(reference: JSONObject, write: Boolean = false, checkVersion: Boolean = true): Resolved {
        val owner = state.optJSONObject("owner") ?: fail("unavailable", "节点身份尚未就绪。")
        if (!sameMember(owner, reference.getJSONObject("owner"))) fail("stale_reference", "文件引用属于其他成员身份。")
        val root = roots.optJSONObject(reference.getString("root")) ?: fail("not_found", "授权根不存在。")
        if (reference.getLong("grant_version") != root.getLong("grant_version")) fail("grant_revoked", "目录授权版本已经变化。")
        if (!root.getBoolean("enabled")) fail("permission_denied", "此目录已停止向织域开放。")
        if (!granted(root)) fail("grant_revoked", "系统目录授权已经撤回。")
        if (write && !root.getBoolean("write")) fail("permission_denied", "目录仅获读取授权。")
        val token = reference.getString("object_id")
        val stored = objects.optJSONObject(token) ?: fail("not_found", "对象引用不存在。")
        if (stored.getString("root") != root.getString("id")) fail("invalid_request", "对象不属于所选授权根。")
        val result = Resolved(root, token, stored.getString("locator"))
        if (root.getString("kind") == "saf" && token != root.getString("root_object")) {
            val rootUri = Uri.parse(objects.getJSONObject(root.getString("root_object")).getString("locator"))
            if (!DocumentsContract.isChildDocument(resolver, rootUri, Uri.parse(result.locator))) {
                fail("permission_denied", "对象已不在获授权的目录内。")
            }
        } else if (root.getString("kind") == "managed") managedFile(result)
        if (checkVersion && reference.has("version") && !reference.isNull("version")) {
            val actual = entry(result).stringOr("version", "")
            if (actual != reference.getString("version")) fail("conflict", "文件已改变，请刷新后重试。")
        }
        return result
    }

    private fun granted(root: JSONObject): Boolean = if (root.getString("kind") == "managed") true else {
        resolver.persistedUriPermissions.any {
            it.uri.toString() == root.getString("locator") && it.isReadPermission &&
                (!root.getBoolean("write") || it.isWritePermission)
        }
    }

    private fun entry(resolved: Resolved): JSONObject {
        val value = if (resolved.root.getString("kind") == "saf") query(Uri.parse(resolved.locator))
        else {
            val file = managedFile(resolved)
            if (!file.exists()) fail("not_found", "文件不存在。")
            JSONObject().put("name", file.name).put("directory", file.isDirectory)
                .put("size", if (file.isDirectory) JSONObject.NULL else file.length())
                .put("modified_ms", file.lastModified().takeIf { it > 0 } ?: JSONObject.NULL).put("mime_type", if (file.isDirectory) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream")
                .put("capabilities", capabilities(file.isDirectory, true, true))
                .also { value -> objects.optJSONObject(resolved.token)?.let { stored ->
                    if (stored.has("display_name")) value.put("name", stored.getString("display_name"))
                    if (stored.has("mime_type")) value.put("mime_type", stored.getString("mime_type"))
                } }
        }
        return withReference(resolved, value)
    }

    private fun withReference(resolved: Resolved, value: JSONObject): JSONObject {
        val version = if (!value.getBoolean("directory") && !value.isNull("size") && !value.isNull("modified_ms"))
            "meta:" + value.getLong("modified_ms") + ":" + value.getLong("size") else null
        val caps = scopedCapabilities(value.getJSONObject("capabilities"), resolved.root)
        if (version != null && caps.optBoolean("read")) {
            if (resolved.root.getString("kind") == "managed") caps.put("seek", true)
            else caps.put("range_read", "if_seekable")
        }
        return value.put("version", version ?: JSONObject.NULL).put("object", reference(resolved, version))
            .put("capabilities", caps)
    }

    private fun reference(resolved: Resolved, version: String?): JSONObject = JSONObject()
        .put("owner", state.optJSONObject("owner") ?: JSONObject.NULL).put("root", resolved.root.getString("id"))
        .put("grant_version", resolved.root.getLong("grant_version")).put("object_id", resolved.token)
        .also { if (version != null) it.put("version", version) }

    private fun token(root: JSONObject, locator: String): String {
        val key = root.getString("id") + ":" + locator
        locatorTokens[key]?.let { return it }
        return id().also {
            objects.put(it, JSONObject().put("root", root.getString("id")).put("locator", locator))
            locatorTokens[key] = it
        }
    }

    private fun managedFile(resolved: Resolved): File {
        val declared = File(resolved.root.getString("locator")).absoluteFile
        val root = declared.canonicalFile
        val file = File(resolved.locator).absoluteFile
        fun inside(child: File, parent: File) = child == parent || child.path.startsWith(parent.path + File.separator)
        val base = when {
            inside(file, declared) -> declared
            inside(file, root) -> root
            else -> fail("permission_denied", "对象已离开获授权的目录。")
        }
        // Android may alias the app's own root. Only that prefix is canonicalized;
        // extra symlinks beneath it must not silently change object identity.
        val expected = File(root, file.relativeTo(base).path).absoluteFile
        val canonical = file.canonicalFile
        if (canonical != expected || !inside(canonical, root)) {
            fail("permission_denied", "对象已离开获授权的目录。")
        }
        return canonical
    }

    private fun query(uri: Uri): JSONObject = resolver.query(uri, columns, null, null, null)?.use {
        if (!it.moveToFirst()) fail("not_found", "提供方中的对象不存在。")
        metadata(it)
    } ?: fail("unavailable", "提供方暂时不可用。")

    private fun metadata(cursor: Cursor): JSONObject {
        fun string(column: String): String? = cursor.getColumnIndex(column).let { if (it < 0 || cursor.isNull(it)) null else cursor.getString(it) }
        fun number(column: String): Long? = cursor.getColumnIndex(column).let { if (it < 0 || cursor.isNull(it)) null else cursor.getLong(it).takeIf { n -> n >= 0 } }
        val directory = string(columns[2]) == DocumentsContract.Document.MIME_TYPE_DIR
        val flags = number(columns[4]) ?: 0
        return JSONObject().put("name", string(columns[1]) ?: "").put("directory", directory)
            .put("size", number(columns[3]) ?: JSONObject.NULL).put("modified_ms", number(columns[5])?.takeIf { it > 0 } ?: JSONObject.NULL)
            .put("mime_type", string(columns[2]) ?: "application/octet-stream")
            .put("capabilities", capabilities(directory,
                flags and (if (directory) DocumentsContract.Document.FLAG_DIR_SUPPORTS_CREATE else DocumentsContract.Document.FLAG_SUPPORTS_WRITE).toLong() != 0L,
                flags and DocumentsContract.Document.FLAG_SUPPORTS_DELETE.toLong() != 0L,
                read = !directory && flags and DocumentsContract.Document.FLAG_VIRTUAL_DOCUMENT.toLong() == 0L))
    }

    private fun scopedCapabilities(value: JSONObject, root: JSONObject, available: Boolean = true): JSONObject {
        val enabled = available && root.getBoolean("enabled")
        val read = enabled && root.getBoolean("read")
        val write = enabled && root.getBoolean("write")
        return JSONObject(value.toString()).apply {
            for (name in listOf("read", "list", "copy_source")) put(name, read && value.optBoolean(name))
            for (name in listOf("write", "mkdir", "copy_destination", "delete_created")) put(name, write && value.optBoolean(name))
        }
    }

    private fun capabilities(directory: Boolean, write: Boolean, delete: Boolean, read: Boolean = !directory): JSONObject = JSONObject()
        .put("read", read).put("list", directory).put("mkdir", directory && write).put("write", write)
        .put("copy_source", directory || read).put("copy_destination", directory && write)
        .put("delete_created", delete).put("replace", false).put("rename", false).put("atomic_publish", false).put("seek", false)

    // Display metadata and private file handles never travel in content.receive/receipt.
    private fun localMessages(box: String, result: JSONObject): JSONArray {
        val rows = history.window(box, result)
        for (i in 0 until rows.length()) {
            val row = rows.getJSONObject(i)
            val files = if (box == "inbox") state.optJSONObject("received_files")?.optJSONArray(row.getString("item_id"))
                else row.getJSONObject("content").optJSONArray("files")
            if (files == null) continue
            val attachments = JSONArray()
            for (j in 0 until files.length()) {
                val token = files.getJSONObject(j).getString("object_id")
                val meta = objects.optJSONObject(token) ?: continue
                attachments.put(JSONObject().put("token", token).put("name", meta.optString("display_name", "文件"))
                    .put("mime", meta.optString("mime_type", "application/octet-stream")).put("size", meta.optLong("bytes", -1)))
            }
            row.put("attachments", attachments)
        }
        return rows
    }

    @Synchronized fun attachment(token: String): Pair<File, JSONObject> {
        val meta = objects.getJSONObject(token)
        val root = roots.getJSONObject(meta.getString("root"))
        require(root.getString("id") in setOf("inbox", "outbox") && meta.has("display_name"))
        val file = managedFile(Resolved(root, token, meta.getString("locator")))
        require(file.isFile)
        return file to JSONObject(meta.toString())
    }

    private fun incoming(itemId: String): JSONObject = history.get("inbox", itemId)
        ?: fail("not_found", "收件内容不存在。")

    @Synchronized fun beginAttachments(itemId: String): JSONObject {
        val row = incoming(itemId)
        val files = row.getJSONObject("content").getJSONArray("files")
        val sender = row.getJSONObject("sender")
        require((0 until files.length()).all { sameMember(files.getJSONObject(it).getJSONObject("owner"), sender) })
        check(row.optString("attachment_state") !in setOf("receiving", "complete"))
        check(roots.getJSONObject("inbox").getBoolean("enabled")) { "收件文件目录已关闭。" }
        val saved = state.optJSONObject("received_files")?.optJSONArray(itemId)?.length() ?: 0
        row.put("attachment_state", "receiving")
        saveRecord("inbox", row)
        return JSONObject(row.toString()).put("saved", saved).put("inbox_grant", roots.getJSONObject("inbox").getLong("grant_version"))
    }

    @Synchronized fun publishAttachment(itemId: String, index: Int, file: File, meta: JSONObject) {
        val row = incoming(itemId)
        val root = roots.getJSONObject("inbox")
        check(root.getLong("grant_version") == meta.getLong("inbox_grant"))
        check(root.getBoolean("enabled") && row.optString("attachment_state") == "receiving")
        val map = state.optJSONObject("received_files") ?: JSONObject().also { state.put("received_files", it) }
        val list = map.optJSONArray(itemId) ?: JSONArray().also { map.put(itemId, it) }
        require(list.length() == index)
        val target = File(root.getString("locator"), id())
        check(file.renameTo(target))
        val token = token(root, target.absolutePath)
        objects.getJSONObject(token).put("display_name", meta.getString("name")).put("bytes", target.length())
            .put("mime_type", meta.optString("mime_type", "application/octet-stream"))
        list.put(entry(Resolved(root, token, target.absolutePath)).getJSONObject("object"))
        if (list.length() == row.getJSONObject("content").getJSONArray("files").length()) row.put("attachment_state", "complete")
        try { save() } catch (error: Exception) {
            list.remove(index)
            objects.remove(token)
            locatorTokens.remove("inbox:" + target.absolutePath)
            target.delete()
            row.put("attachment_state", "interrupted")
            throw error
        }
        // The object mapping is durable first. A restart can recover a last
        // attachment even when the process exits before updating the receipt.
        if (row.optString("attachment_state") == "complete") saveRecord("inbox", row)
        if (row.optString("attachment_state") == "complete" && row.isNull("read_at_ms"))
            onEvent?.invoke(StorageEvent.SAVED, itemId)
    }

    @Synchronized fun interruptAttachments(itemId: String) {
        val row = incoming(itemId)
        if (row.optString("attachment_state") in setOf("pending", "receiving")) {
            val saved = state.optJSONObject("received_files")?.optJSONArray(itemId)?.length() ?: 0
            val complete = saved == row.getJSONObject("content").getJSONArray("files").length()
            row.put("attachment_state", if (complete) "complete" else "interrupted")
            saveRecord("inbox", row)
            if (row.isNull("read_at_ms")) onEvent?.invoke(if (complete) StorageEvent.SAVED else StorageEvent.INTERRUPTED, itemId)
        }
    }

    private fun receive(request: JSONObject): JSONObject {
        val item = request.getJSONObject("operation").getJSONObject("item")
        validateContent(item)
        val key = request.getString("request_id")
        val caller = request.getJSONObject("caller")
        history.received(caller, key)?.let { old ->
            if (canonical(old.getJSONObject("content")) != canonical(item)) fail("request_conflict", "此内容编号已用于不同内容。")
            return old
        }
        val saved = JSONObject().put("item_id", id()).put("request_id", key).put("sender", caller).put("content", JSONObject(item.toString()))
            .put("received_at_ms", System.currentTimeMillis()).put("read_at_ms", JSONObject.NULL).put("state", "received")
        if (item.optString("kind") == "files") saved.put("attachment_state", "pending")
        saveRecord("inbox", saved)
        onEvent?.invoke(if (saved.has("attachment_state")) StorageEvent.ATTACHMENTS else StorageEvent.MESSAGE,
            saved.getString("item_id"))
        return JSONObject(saved.toString())
    }

    private fun contentReceipt(requestId: String, caller: JSONObject): JSONObject =
        history.received(caller, requestId) ?: fail("not_found", "尚未找到该内容的持久接收回执。")

    private fun markRead(itemId: String): JSONObject {
        val item = incoming(itemId)
        if (item.isNull("read_at_ms")) {
            item.put("read_at_ms", System.currentTimeMillis())
            saveRecord("inbox", item)
            onEvent?.invoke(StorageEvent.READ, itemId)
        }
        return item
    }

    private fun validateContent(item: JSONObject) {
        if (item.toString().toByteArray(Charsets.UTF_8).size > 64 * 1024) fail("payload_too_large", "消息编码后超过 64 KiB，请缩短文字、减少附件或改发文件。")
        when (item.getString("kind")) {
            "text" -> if (item.stringOr("text", "").isEmpty() || item.stringOr("text", "").toByteArray(Charsets.UTF_8).size > 48 * 1024) fail("invalid_request", "文本不能为空或超过 48 KiB。")
            "link" -> {
                val url = item.stringOr("url", "")
                if (url.isEmpty() || url.toByteArray(Charsets.UTF_8).size > 8192 || url.any { it.code < 32 }) {
                    fail("invalid_request", "链接不能为空或包含控制字符，长度最多 8 KiB。")
                }
            }
            "files" -> if ((item.optJSONArray("files")?.length() ?: 0) !in 1..128 || item.stringOr("text", "").toByteArray(Charsets.UTF_8).size > 8192) fail("invalid_request", "文件引用数量或附带文本长度无效。")
            else -> fail("invalid_request", "内容类型无效。")
        }
    }


    data class SharePart(val staged: File, val name: String, val mime: String)

    @Synchronized fun beginShareImport(requestId: String): JSONObject? {
        require(requestId.matches(Regex("[a-f0-9]{32}"))) { "分享请求编号无效。" }
        history.get("outbox", requestId)?.let { return it }
        // A legacy import had no per-file ownership evidence. Never infer it
        // from the names of files already in the user-visible directory.
        if (state.optJSONObject("imports")?.has(requestId) == true)
            fail("result_unknown", "上次分享导入未确认完成，请重新从来源应用分享。", "unknown")
        if (!File(importsDir, requestId).mkdir()) fail("unavailable", "分享正在导入或暂存目录不可用。")
        return null
    }

    // A batch directory doubles as its recovery record. Keep private hard
    // links until the outbox row commits. Never unlink a replacement file.
    @Synchronized fun endShareImport(requestId: String) {
        val batch = File(importsDir, requestId)
        val committed = history.get("outbox", requestId) != null
        var dirty = false
        for (part in batch.listFiles().orEmpty()) {
            val target = File(roots.getJSONObject("outbox").getString("locator"), part.name)
            if (!committed && target.isFile && java.nio.file.Files.isSameFile(part.toPath(), target.toPath())) {
                if (!target.delete()) continue
                locatorTokens.remove("outbox:" + target.absolutePath)?.let { objects.remove(it); dirty = true }
            }
            part.delete()
        }
        batch.delete()
        if (dirty) save()
    }

    private fun managedIdentity(file: File): String = Os.stat(file.path).let {
        "${it.st_dev}:${it.st_ino}:${it.st_mtim.tv_sec}:${it.st_mtim.tv_nsec}:${it.st_size}"
    }

    @Synchronized fun enqueueShare(item: JSONObject, parts: List<SharePart>, requestId: String,
        cancelled: () -> Boolean = { false }): JSONObject {
        val root = roots.getJSONObject("outbox")
        val references = parts.map { part ->
            if (cancelled()) fail("cancelled", "分享导入已取消。")
            require(part.staged.parentFile == File(importsDir, requestId))
            val target = File(root.getString("locator"), part.staged.name)
            Os.link(part.staged.path, target.path)
            val objectId = token(root, target.absolutePath)
            objects.getJSONObject(objectId).put("display_name", part.name).put("mime_type", part.mime)
                .put("bytes", target.length()).put("imported_identity", managedIdentity(target))
            entry(Resolved(root, objectId, target.absolutePath)).getJSONObject("object")
        }
        if (references.isNotEmpty()) item.put("kind", "files").put("files", JSONArray(references))
        validateContent(item)
        contentRequest(requestId, item)
        val record = JSONObject().put("request_id", requestId).put("content", item).put("created_at_ms", System.currentTimeMillis())
            .put("state", "pending").put("executor", JSONObject.NULL).put("task", JSONObject.NULL)
        if (references.isNotEmpty()) save()
        if (cancelled()) fail("cancelled", "分享导入已取消。")
        saveRecord("outbox", record)
        return record
    }

    fun stageShare(requestId: String, uri: Uri, label: String?, mime: String?, signal: android.os.CancellationSignal,
        cancelled: () -> Boolean): SharePart {
        fun checkCancelled() { if (cancelled() || signal.isCanceled) fail("cancelled", "分享导入已取消。") }
        checkCancelled()
        val name = (label ?: "shared-file").replace(Regex("[\\\\/:\u0000-\u001f]"), "_").take(160).ifEmpty { "shared-file" }
        val actualMime = ExchangeProvider.mime(name, resolver.getType(uri)?.takeUnless { '*' in it } ?: mime.orEmpty())
        val temporary = File(File(importsDir, requestId), id())
        checkCancelled()
        resolver.openAssetFileDescriptor(uri, "r", signal)?.use { asset ->
            asset.createInputStream().use { source ->
                signal.setOnCancelListener { runCatching { source.close() } }
                try {
                    temporary.outputStream().use { output ->
                        val buffer = ByteArray(64 * 1024)
                        while (true) {
                            checkCancelled()
                            val count = source.read(buffer)
                            if (count < 0) break
                            checkCancelled()
                            output.write(buffer, 0, count)
                        }
                        checkCancelled()
                        output.fd.sync()
                    }
                } finally { signal.setOnCancelListener(null) }
            }
        } ?: fail("unavailable", "分享文件暂时不可读取。")
        checkCancelled()
        if (uri.authority == context.packageName + ".exchange" && temporary.length() == 0L)
            fail("unavailable", "相机没有返回照片。")
        return SharePart(temporary, name, actualMime)
    }

    private fun contentRequest(requestId: String, item: JSONObject): JSONObject {
        val request = JSONObject().put("protocol", 1).put("request_id", requestId)
            .put("deadline_unix_ms", System.currentTimeMillis() + 30_000)
            .put("operation", JSONObject().put("method", "content").put("operation",
                JSONObject().put("method", "content.receive").put("item", item)))
        if (request.toString().toByteArray(Charsets.UTF_8).size > 64 * 1024)
            fail("payload_too_large", "消息编码后超过 64 KiB，请缩短文字、减少附件或改发文件。")
        return request
    }

    private fun refreshDraftFiles(item: JSONObject, first: Boolean) {
        val files = item.optJSONArray("files") ?: return
        val root = roots.getJSONObject("outbox")
        for (index in 0 until files.length()) {
            val ref = files.getJSONObject(index)
            if (ref.optString("root") != "outbox" || ref.isNull("version"))
                fail("stale_reference", "附件缺少原始版本，请重新选择。")
            if (first) {
                ref.put("grant_version", root.getLong("grant_version"))
                // A cold share can finish importing before the node first
                // publishes its identity. Bind only our own unsubmitted import.
                if (ref.isNull("owner") && objects.optJSONObject(ref.getString("object_id"))?.has("imported_identity") == true)
                    ref.put("owner", state.optJSONObject("owner") ?: fail("unavailable", "节点身份尚未就绪。"))
            }
            val resolved = resolve(ref)
            val stored = objects.getJSONObject(resolved.token)
            if (stored.has("imported_identity") && stored.getString("imported_identity") != managedIdentity(managedFile(resolved)))
                fail("conflict", "附件已改变，请重新选择。")
        }
    }

    @Synchronized fun authorizationFingerprint(): String = roots.keys().asSequence().sorted().joinToString("|") {
        val root = roots.getJSONObject(it)
        it + ":" + root.getLong("grant_version") + ":" + granted(root)
    }

    @Synchronized fun prepareSend(requestId: String, target: JSONObject): JSONObject {
        val record = outbox(requestId)
        if (record.getString("state") != "pending") fail("result_unknown", "此内容已提交，请查询原接收端回执。", "unknown")
        val selected = record.optJSONObject("executor")
        if (selected != null && canonical(selected) != canonical(target)) fail("request_conflict", "内容已经绑定原接收端。")
        val item = record.getJSONObject("content")
        refreshDraftFiles(item, selected == null)
        val request = contentRequest(requestId, item)
        record.put("executor", target).put("state", "sending")
            .put("sent_at_ms", System.currentTimeMillis())
        saveRecord("outbox", record)
        return record.put("request", request)
    }

    @Synchronized fun completeSend(requestId: String, response: JSONObject?): JSONObject {
        val record = outbox(requestId)
        val wire = response?.optJSONObject("response")
        record.put("state", if (confirmedReceipt(wire, requestId)) "received"
            else if (wire?.optJSONObject("error")?.optString("execution") == "not_started") "pending" else "unknown")
            .put("receipt", wire ?: JSONObject.NULL)
        saveRecord("outbox", record)
        return JSONObject(record.toString())
    }

    @Synchronized fun outboxRecord(requestId: String): JSONObject = JSONObject(outbox(requestId).toString())

    private fun confirmedReceipt(wire: JSONObject?, requestId: String): Boolean {
        if (wire?.optString("status") != "ok") return false
        val result = wire.optJSONObject("result") ?: return false
        val sender = result.optJSONObject("sender") ?: return false
        if (!sameMember(sender, state.getJSONObject("owner"))) return false
        return ExchangePolicy.confirms(requestId, result.optBoolean("found", true), result.optString("request_id"),
            if (result.isNull("item_id")) "" else result.optString("item_id"),
            result.optBoolean("persisted") || result.optString("state") == "received")
    }

    @Synchronized fun completeReceiptQuery(requestId: String, response: JSONObject): JSONObject {
        val record = outbox(requestId)
        val wire = response.optJSONObject("response")
        if (!confirmedReceipt(wire, requestId))
            fail("not_found", "没有查到匹配的原回执，未重新发送。", "unknown")
        val result = requireNotNull(wire).getJSONObject("result")
        result.remove("content")
        val previous = record.optJSONObject("receipt")?.optJSONObject("result")
        if (previous != null && record.optString("state") == "received") {
            if (previous.optString("item_id") != result.getString("item_id"))
                fail("request_conflict", "回执所属消息已变化。", "unknown")
            // A manual check and a scheduled query may return in reverse order.
            if (previous.optBoolean("read")) result.put("read", true)
            if (!previous.isNull("read_at_ms")) result.put("read_at_ms", previous.getLong("read_at_ms"))
            if (previous.optString("attachment_state") == "complete") result.put("attachment_state", "complete")
        }
        if (record.optString("state") != "received" || previous?.toString() != result.toString()) {
            record.put("state", "received").put("receipt", wire)
            saveRecord("outbox", record)
        }
        return JSONObject(record.toString())
    }

    private fun outbox(requestId: String) = history.get("outbox", requestId)
        ?: fail("not_found", "待发送内容不存在。")

    @Synchronized fun prepareCopy(target: JSONObject, request: JSONObject): JSONObject {
        val requestId = request.getString("request_id")
        if (!requestId.matches(Regex("[a-f0-9]{32}"))) fail("invalid_request", "复制请求编号无效。")
        if (history.get("tasks", requestId) != null) {
            fail("request_conflict", "复制已提交，请查询原执行端。")
        }
        val record = JSONObject().put("request_id", requestId).put("executor", target).put("request", request)
            .put("state", "submitting").put("created_at_ms", System.currentTimeMillis()).put("task", JSONObject.NULL)
        saveRecord("tasks", record)
        return JSONObject(record.toString())
    }

    @Synchronized fun taskRecord(requestId: String): JSONObject = JSONObject(localTask(requestId).toString())

    @Synchronized fun completeCopy(requestId: String, response: JSONObject?): JSONObject {
        val record = localTask(requestId)
        val before = transferPhase(record)
        val wire = response?.optJSONObject("response")
        val result = wire?.optJSONObject("result")
        if (wire?.optString("status") == "ok") {
            record.put("state", "accepted").put("task", result?.optJSONObject("task") ?: JSONObject.NULL)
                .put("job", result?.opt("job") ?: JSONObject.NULL)
        } else record.put("state", if (wire?.optJSONObject("error")?.optString("execution") == "not_started") "not_started" else "unknown")
        record.put("receipt", wire ?: JSONObject.NULL); saveRecord("tasks", record)
        taskEvent(before, transferPhase(record))?.let { onEvent?.invoke(it, requestId) }
        return JSONObject(record.toString())
    }

    @Synchronized fun updateTask(requestId: String, response: JSONObject): JSONObject {
        val record = localTask(requestId)
        val before = transferPhase(record)
        val wire = response.optJSONObject("response")
        if (wire?.optString("status") == "ok") {
            val result = wire.optJSONObject("result")
            val actualTask = result?.optJSONObject("task")
            if (actualTask != null && (!result.has("found") || result.optBoolean("found"))) {
                val previous = record.optJSONObject("task")
                if (previous != null && canonical(previous) != canonical(actualTask)) fail("permission_denied", "执行端返回了不同归属的任务，原任务引用已保留。")
                record.put("task", actualTask).put("state", "accepted")
            }
            record.put("latest", result ?: JSONObject.NULL)
            record.remove("query_error")
        }
        else record.put("query_error", wire?.opt("error") ?: JSONObject.NULL)
        saveRecord("tasks", record)
        taskEvent(before, transferPhase(record))?.let { onEvent?.invoke(it, requestId) }
        return JSONObject(record.toString())
    }

    private fun localTask(requestId: String) = history.get("tasks", requestId)
        ?: fail("not_found", "复制记录不存在。")

    private fun JSONObject.stringOr(key: String, fallback: String): String = if (isNull(key)) fallback else optString(key, fallback)
    private fun validateName(name: String) {
        if (name.isBlank() || name.length > 255 || name in setOf(".", "..") || name.any { it == '/' || it == '\\' || it.code < 32 }) {
            fail("invalid_request", "文件名称无效。")
        }
    }
    private fun sameMember(a: JSONObject, b: JSONObject) = listOf("endpoint", "member", "incarnation").all { a.optString(it) == b.optString(it) && a.optString(it).isNotEmpty() }
    private fun canonical(value: Any?): String = when (value) {
        is JSONObject -> value.keys().asSequence().sorted().joinToString(",", "{", "}") { JSONObject.quote(it) + ":" + canonical(value.get(it)) }
        is JSONArray -> (0 until value.length()).joinToString(",", "[", "]") { canonical(value.get(it)) }
        null, JSONObject.NULL -> "null"
        is String -> JSONObject.quote(value)
        is Boolean, is Number -> value.toString()
        else -> JSONObject.quote(value.toString())
    }
    private fun save() {
        val output = stateFile.startWrite()
        try { output.write(state.toString().toByteArray(Charsets.UTF_8)); stateFile.finishWrite(output) }
        catch (error: Exception) { stateFile.failWrite(output); throw error }
        changed()
    }
    private fun changed() {
        revision++
        CoreService.instance?.storageChanged()
    }
    private fun fail(code: String, message: String, execution: String = "not_started"): Nothing = throw Failure(code, message, execution)
}
