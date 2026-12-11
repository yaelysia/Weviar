package org.weviar.android

import android.content.Context
import android.content.ContextWrapper
import android.os.ParcelFileDescriptor
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** Focused provider regression; authenticated network tasks are separate acceptance cases. */
internal object StorageContractProbe {
    fun run(context: Context, testId: String, rootId: String? = null): JSONObject {
        require(testId.matches(Regex("[A-Za-z0-9_-]{1,48}")))
        val store = StorageStore.get(context)
        val bridge = NativeStorageBridge(store)
        val root = store.localStatus().getJSONArray("roots").let { values ->
            (0 until values.length()).map { values.getJSONObject(it) }
                .first { it.getJSONObject("object").getString("root") == (rootId ?: "inbox") }.getJSONObject("object")
        }
        val caller = root.getJSONObject("owner")
        val assertions = JSONArray()
        fun control(method: String, args: JSONObject = JSONObject(), requestId: String = testId + "-" + method.substringAfterLast('.')): JSONObject {
            args.put("method", method)
            return store.control(JSONObject().put("caller", caller).put("request_id", requestId).put("operation", args))
        }
        fun expect(code: String, action: () -> Unit) {
            try { action(); error("Expected failure: $code") }
            catch (error: StorageStore.Failure) { check(error.code == code) { "Expected $code, got " + error.code } }
            assertions.put(code)
        }
        val folderName = "weviar-a3-contract-" + testId
        val realSaf = root.getString("root") !in setOf("inbox", "outbox")
        val ownedDirectory = File(context.noBackupFilesDir, "storage/" + root.getString("root") + "/" + folderName)
        check(control("storage.list", JSONObject().put("reference", root).put("query", folderName)).getJSONArray("entries").length() == 0) {
            "Fixture directory already exists; do not overwrite."
        }
        val parent = control("storage.mkdir", JSONObject().put("parent", root).put("name", folderName)).getJSONObject("object")
        try {
            val sameFolder = control("storage.mkdir", JSONObject().put("parent", root).put("name", folderName), testId + "-merge")
            check(sameFolder.getJSONObject("object").getString("object_id") == parent.getString("object_id"))
            assertions.put("existing_directory_merge")
            val payload = ByteArray(32_768) { ((it * 31 + 17) and 255).toByte() }
            val intent = testId + "-write"
            val beginArgs = JSONObject().put("parent", parent).put("name", "payload.bin").put("size", payload.size).put("intent_id", intent)
            val begun = control("storage.begin_write", beginArgs)
            check(begun.getString("state") == "ready")
            val envelope = JSONObject().put("caller", caller).put("request_id", testId + "-stream").put("operation",
                JSONObject().put("method", "storage.open_write").put("intent_id", intent))
            val descriptor = bridge.openWrite(envelope.toString())
            ParcelFileDescriptor.AutoCloseOutputStream(ParcelFileDescriptor.adoptFd(descriptor.fd)).use {
                it.write(payload); it.flush()
            }
            expect("invalid_state") { store.openWrite(envelope) }
            expect("incomplete") { control("storage.finish", JSONObject().put("intent_id", intent).put("bytes_written", payload.size - 1)) }
            val completed = control("storage.finish", JSONObject().put("intent_id", intent).put("bytes_written", payload.size))
            check(completed.getString("state") == "completed")
            val obj = completed.getJSONObject("object")
            val repeated = control("storage.begin_write", JSONObject(beginArgs.toString()), testId + "-repeat")
            check(repeated.getString("state") == "completed" && repeated.getJSONObject("object").getString("object_id") == obj.getString("object_id"))
            assertions.put("completed_receipt_preserves_object")
            val input = bridge.openRead(JSONObject().put("caller", caller).put("request_id", testId + "-read")
                .put("operation", JSONObject().put("method", "storage.open_read").put("reference", obj)).toString())
            check(input.offset == 0uL && (input.length == null || input.length == payload.size.toULong()))
            val actual = ParcelFileDescriptor.AutoCloseInputStream(ParcelFileDescriptor.adoptFd(input.fd)).use { it.readBytes() }
            check(actual.contentEquals(payload))
            assertions.put("detached_fd_roundtrip")
            expect("conflict") {
                control("storage.begin_write", JSONObject().put("parent", parent).put("name", "payload.bin")
                    .put("intent_id", testId + "-conflict").put("size", 1))
            }
            expect("request_conflict") {
                control("storage.begin_write", JSONObject().put("parent", parent).put("name", "other.bin")
                    .put("intent_id", intent).put("size", 1))
            }
            val stale = JSONObject(obj.toString()).put("grant_version", obj.getLong("grant_version") + 1)
            expect("grant_revoked") { control("storage.stat", JSONObject().put("reference", stale)) }
            val aborted = testId + "-abort"
            control("storage.begin_write", JSONObject().put("parent", parent).put("name", "unfinished.bin").put("intent_id", aborted))
            check(control("storage.abort", JSONObject().put("intent_id", aborted)).getString("state") == "aborted")
            val remaining = control("storage.list", JSONObject().put("reference", parent)).getJSONArray("entries")
            check(remaining.length() == 1 && remaining.getJSONObject(0).getString("name") == "payload.bin")
            assertions.put("abort_only_created_object")
            val filtered = control("storage.list", JSONObject().put("reference", parent).put("query", "PAYLOAD").put("sort", "size").put("order", "desc").put("limit", 1))
            check(filtered.getJSONArray("entries").length() == 1 && filtered.isNull("next"))
            assertions.put("directory_query_and_sort")
            check(filtered.getInt("total") == 1 && filtered.getInt("matched") == 1)
            val unmatched = control("storage.list", JSONObject().put("reference", parent).put("query", "absent-file"))
            check(unmatched.getInt("total") == 1 && unmatched.getInt("matched") == 0 && unmatched.getJSONArray("entries").length() == 0)
            assertions.put("directory_total_and_matched")
            return JSONObject().put("ok", true).put("provider", if (realSaf) "real_saf" else "app_managed").put("not_native_network", true)
                .put("assertions", assertions).put("bytes", payload.size).put("cleanup", "fixture_files_removed")
        } finally {
            // The exact directory was created by this fixture; completed user files are never selected.
            if (realSaf) {
                // Read only the object returned by our mkdir; never infer a document URI from a display name.
                val persisted = JSONObject(File(context.noBackupFilesDir, "storage/state.json").readText())
                val objectRecord = persisted.getJSONObject("objects").getJSONObject(parent.getString("object_id"))
                check(objectRecord.getString("root") == root.getString("root"))
                val uri = android.net.Uri.parse(objectRecord.getString("locator"))
                context.contentResolver.query(uri, arrayOf(android.provider.DocumentsContract.Document.COLUMN_DISPLAY_NAME), null, null, null)?.use {
                    check(it.moveToFirst() && it.getString(0) == folderName) { "Fixture ownership changed; refuse cleanup" }
                } ?: error("Fixture cleanup provider unavailable")
                check(android.provider.DocumentsContract.deleteDocument(context.contentResolver, uri)) { "Fixture cleanup failed" }
            } else {
                check(ownedDirectory.parentFile?.canonicalFile == File(context.noBackupFilesDir, "storage/" + root.getString("root")).canonicalFile)
                check(ownedDirectory.deleteRecursively()) { "Fixture cleanup failed" }
            }
        }
    }

    /** Reopen an isolated persisted provider after its stream FD was closed. */
    fun runRecovery(context: Context, testId: String): JSONObject {
        require(testId.matches(Regex("[A-Za-z0-9_-]{1,48}")))
        val directory = File(context.noBackupFilesDir, "storage-recovery-" + testId)
        check(!directory.exists() && directory.mkdirs()) { "Recovery fixture already exists." }
        val isolated = object : ContextWrapper(context) {
            override fun getNoBackupFilesDir(): File = directory
        }
        // Debug-only construction keeps the live provider and singleton untouched.
        val constructor = StorageStore::class.java.getDeclaredConstructor(Context::class.java).apply { isAccessible = true }
        val caller = StorageStore.get(context).localStatus().getJSONArray("roots")
            .getJSONObject(0).getJSONObject("object").getJSONObject("owner")
        fun request(method: String, args: JSONObject = JSONObject()): JSONObject =
            JSONObject().put("caller", caller).put("request_id", testId + "-" + method.substringAfterLast('.'))
                .put("operation", args.put("method", method))
        val assertions = JSONArray()
        fun expect(code: String, action: () -> Unit) {
            try { action(); error("Expected failure: $code") }
            catch (error: StorageStore.Failure) { check(error.code == code) }
        }
        try {
            val original = constructor.newInstance(isolated).also { it.setOwner(caller) }
            val root = original.localStatus().getJSONArray("roots").getJSONObject(0).getJSONObject("object")
            val intent = testId + "-write"
            val payload = byteArrayOf(2, 7, 11, 29)
            val begun = original.control(request("storage.begin_write", JSONObject().put("parent", root)
                .put("name", "recovered.bin").put("intent_id", intent).put("size", payload.size)))
            val obj = JSONObject(begun.getJSONObject("object").toString()).apply { remove("version") }
            val stream = request("storage.open_write", JSONObject().put("intent_id", intent))
            ParcelFileDescriptor.AutoCloseOutputStream(original.openWrite(stream).fd).use { it.write(payload) }
            val before = original.control(request("storage.stat", JSONObject().put("reference", obj)))
            val reopened = constructor.newInstance(isolated)
            val receipt = reopened.control(request("storage.receipt", JSONObject().put("intent_id", intent)))
            check(receipt.getString("state") == "unknown")
            assertions.put("restart_preserves_unknown")
            val finish = request("storage.finish", JSONObject().put("intent_id", intent).put("bytes_written", payload.size))
            expect("invalid_state") { reopened.control(finish) }
            expect("invalid_state") { reopened.openWrite(stream) }
            assertions.put("unverified_finish_and_reopen_rejected")
            val bridge = NativeStorageBridge(reopened)
            val short = request("storage.finish", JSONObject().put("intent_id", intent).put("bytes_written", payload.size - 1))
            val rejected = JSONObject(bridge.control(short.toString()))
            check(!rejected.getBoolean("ok") && rejected.getJSONObject("error").getString("code") == "incomplete")
            assertions.put("verified_finish_keeps_length_check")
            val completed = JSONObject(bridge.control(finish.toString()))
            check(completed.getBoolean("ok"))
            val result = completed.getJSONObject("result")
            check(result.getString("state") == "completed" && result.getLong("bytes_written") == payload.size.toLong())
            check(result.getJSONObject("object").getString("object_id") == obj.getString("object_id"))
            val after = reopened.control(request("storage.stat", JSONObject().put("reference", obj)))
            check(before.getString("version") == after.getString("version"))
            val actual = ParcelFileDescriptor.AutoCloseInputStream(
                reopened.openRead(request("storage.open_read", JSONObject().put("reference", obj))).fd).use { it.readBytes() }
            check(actual.contentEquals(payload))
            assertions.put("verified_recovery_preserves_object_metadata_and_bytes")
            return JSONObject().put("ok", true).put("not_native_network", true).put("assertions", assertions)
                .put("bytes", payload.size).put("cleanup", "isolated_fixture_removed")
        } finally { check(directory.deleteRecursively()) { "Recovery fixture cleanup failed." } }
    }
}
