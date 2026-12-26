package org.weviar.android

import android.content.Context
import android.content.ContextWrapper
import android.database.sqlite.SQLiteDatabase
import android.os.CancellationSignal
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
            fun closeWitness(key: String, stream: String, bytes: ByteArray) {
                val digest = java.security.MessageDigest.getInstance("SHA-256").digest(bytes)
                    .joinToString("") { "%02x".format(it) }
                val operation = JSONObject().put("method", "storage.write_closed").put("intent_id", key)
                    .put("bytes", bytes.size).put("digest", digest)
                val result = bridge.control(JSONObject().put("caller", caller).put("request_id", stream)
                    .put("operation", operation).toString())
                check(JSONObject(result).getBoolean("ok"))
            }
            if (realSaf) closeWitness(intent, testId + "-stream", payload)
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
            if (realSaf) {
                val partial = testId + "-partial"
                val started = control("storage.begin_write", JSONObject().put("parent", parent)
                    .put("name", "partial.bin").put("intent_id", partial).put("size", payload.size + 1))
                val stream = testId + "-part"
                val writer = store.openWrite(JSONObject().put("caller", caller).put("request_id", stream)
                    .put("operation", JSONObject().put("method", "storage.open_write").put("intent_id", partial)))
                ParcelFileDescriptor.AutoCloseOutputStream(writer.fd).use { it.write(payload) }
                closeWitness(partial, stream, payload)
                expect("incomplete") { control("storage.finish", JSONObject().put("intent_id", partial)
                    .put("bytes_written", payload.size + 1)) }
                val persisted = JSONObject(File(context.noBackupFilesDir, "storage/state.json").readText())
                val path = persisted.getJSONObject("objects").getJSONObject(
                    started.getJSONObject("object").getString("object_id")).getString("locator")
                val uri = android.net.Uri.parse(path)
                val replacement = payload.clone().also { it[0] = 1 }
                requireNotNull(context.contentResolver.openOutputStream(uri, "wt")).use { it.write(replacement) }
                expect("conflict") { control("storage.abort", JSONObject().put("intent_id", partial)) }
                requireNotNull(context.contentResolver.openInputStream(uri)).use { check(it.readBytes().contentEquals(replacement)) }
                assertions.put("interrupted_document_preserves_same_size_user_edit")
                // An edit between closing the FD and the platform callback must not
                // acquire a valid finish receipt merely by keeping the same size.
                val late = testId + "-late"
                val lateObject = control("storage.begin_write", JSONObject().put("parent", parent)
                    .put("name", "late.bin").put("intent_id", late).put("size", payload.size))
                val lateWriter = store.openWrite(JSONObject().put("caller", caller).put("request_id", late)
                    .put("operation", JSONObject().put("method", "storage.open_write").put("intent_id", late)))
                ParcelFileDescriptor.AutoCloseOutputStream(lateWriter.fd).use { it.write(payload) }
                val latePath = JSONObject(File(context.noBackupFilesDir, "storage/state.json").readText())
                    .getJSONObject("objects").getJSONObject(lateObject.getJSONObject("object").getString("object_id"))
                    .getString("locator")
                val lateUri = android.net.Uri.parse(latePath)
                requireNotNull(context.contentResolver.openOutputStream(lateUri, "wt")).use { it.write(replacement) }
                closeWitness(late, late, payload)
                expect("conflict") { control("storage.finish", JSONObject().put("intent_id", late)
                    .put("bytes_written", payload.size)) }
                requireNotNull(context.contentResolver.openInputStream(lateUri)).use { check(it.readBytes().contentEquals(replacement)) }
                assertions.put("write_close_callback_cannot_certify_later_edit")
            }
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
            // Migrate a legacy mailbox with actionable items just outside its last 100 rows.
            val legacy = File(directory, "history-fixture").apply { mkdirs() }
            val messages = JSONArray()
            val transfers = JSONArray()
            val sent = JSONArray()
            repeat(102) { index ->
                messages.put(JSONObject().put("sender", caller).put("item_id", "m$index").put("request_id", "r$index")
                    .put("read_at_ms", if (index == 0) JSONObject.NULL else 100L))
                transfers.put(JSONObject().put("request_id", "t$index").put("state", if (index == 0) "accepted" else "complete"))
                sent.put(JSONObject().put("request_id", "s$index").put("state", if (index == 0) "pending" else "received"))
            }
            val old = JSONObject().put("inbox", messages).put("tasks", transfers).put("outbox", sent)
            val history = StorageHistory(legacy, old)
            check(!old.has("inbox") && history.unread() == 1L)
            for ((box, field, prefix) in listOf(Triple("inbox","item_id","m"), Triple("outbox","request_id","s"),
                Triple("tasks","request_id","t"))) {
                val view = JSONObject()
                val latest = history.window(box, view)
                check(latest.length() == 101 && view.getBoolean("more_$box"))
                check(latest.getJSONObject(0).getString(field) == prefix + "0")
                history.older(box)
                val all = history.window(box, view)
                check(all.length() == 102 && !view.getBoolean("more_$box"))
                check(all.getJSONObject(1).getString(field) == prefix + "1")
            }
            history.older("tasks", latest = true)
            repeat(300) { i ->
                history.put("tasks", JSONObject().put("request_id", "t${102 + i}").put("state", "complete"))
            }
            val page = JSONObject()
            check(history.window("tasks", page).length() == 101)
            val seen = mutableSetOf<String>()
            do {
                val rows = history.window("tasks", page)
                check(rows.length() <= 201)
                for (i in 0 until rows.length()) seen.add(rows.getJSONObject(i).getString("request_id"))
                if (!page.getBoolean("more_tasks")) break
                history.older("tasks")
            } while (true)
            check(page.getBoolean("historical_tasks") && seen.size == 402)
            history.older("tasks", latest = true)
            check(history.window("tasks", page).length() == 101 && !page.getBoolean("historical_tasks"))
            assertions.put("legacy_history_page_keeps_pending_and_unread")
            val original = constructor.newInstance(isolated)
            val cold = "b".repeat(32)
            val coldSource = File(directory, "cold.txt").apply { writeText("cold") }
            original.beginShareImport(cold)
            try {
                val part = original.stageShare(cold, android.net.Uri.fromFile(coldSource), "cold.txt",
                    "text/plain", CancellationSignal()) { false }
                original.enqueueShare(JSONObject(), listOf(part), cold)
                expect("unavailable") { original.prepareSend(cold, JSONObject().put("member", caller)) }
            } finally { original.endShareImport(cold) }
            original.setOwner(caller)
            val coldFile = original.prepareSend(cold, JSONObject().put("member", caller))
                .getJSONObject("content").getJSONArray("files").getJSONObject(0)
            check(coldFile.getJSONObject("owner").getString("endpoint") == caller.getString("endpoint"))
            original.control(request("storage.stat", JSONObject().put("reference", coldFile)))
            original.completeSend(cold, null)
            assertions.put("cold_share_binds_owner_before_first_send")
            val root = original.localStatus().getJSONArray("roots").getJSONObject(0).getJSONObject("object")
            val persisted = File(directory, "storage/state.json")
            val managed = File(directory, "storage/" + root.getString("root"))
            repeat(32) { File(managed, "unrelated-$it.txt").writeText("fixture") }
            val knownObjects = JSONObject(persisted.readText()).getJSONObject("objects").length()
            val intent = testId + "-write"
            val payload = byteArrayOf(2, 7, 11, 29)
            val begun = original.control(request("storage.begin_write", JSONObject().put("parent", root)
                .put("name", "recovered.bin").put("intent_id", intent).put("size", payload.size)))
            check(JSONObject(persisted.readText()).getJSONObject("objects").length() == knownObjects + 1) {
                "Creating one file must not issue persistent references for unrelated directory entries."
            }
            assertions.put("creation_does_not_materialize_unrelated_objects")
            original.control(request("storage.list", JSONObject().put("reference", root)))
            val revision = original.revision
            check(persisted.setLastModified(1_000L))
            original.control(request("storage.list", JSONObject().put("reference", root)))
            check(original.revision == revision && persisted.lastModified() == 1_000L) {
                "Reopening an unchanged directory must not rewrite the storage history."
            }
            assertions.put("unchanged_directory_does_not_rewrite_state")

            val shared = File(directory, "shared-source.txt").apply { writeText("unicode share") }
            val displayName = "测".repeat(80) + ".txt"
            val oversized = "f".repeat(32)
            original.beginShareImport(oversized)
            try {
                expect("payload_too_large") {
                    original.enqueueShare(JSONObject().put("kind", "text").put("text", "x\n".repeat(21_800)),
                        emptyList(), oversized)
                }
                expect("not_found") { original.outboxRecord(oversized) }
            } finally { original.endShareImport(oversized) }
            assertions.put("escaped_body_fits_but_full_request_too_large")

            val sendId = java.util.UUID.randomUUID().toString().replace("-", "")
            val beforeBatch = original.revision
            check(original.beginShareImport(sendId) == null)
            val parts = List(2) {
                original.stageShare(sendId, android.net.Uri.fromFile(shared), displayName, "text/plain", CancellationSignal()) { false }
            }
            val draft = try {
                original.enqueueShare(JSONObject().put("kind", "text").put("text", "fixture"), parts, sendId)
            } finally { original.endShareImport(sendId) }
            // One metadata write and one row commit regardless of file count.
            check(original.revision == beforeBatch + 2)
            check(original.beginShareImport(sendId)?.optString("state") == "pending")
            val ref = draft.getJSONObject("content").getJSONArray("files").getJSONObject(0)
            val imported = original.control(request("storage.stat", JSONObject().put("reference", ref)))
            check(imported.getString("name") == displayName)
            val importedBytes = ParcelFileDescriptor.AutoCloseInputStream(original.openRead(request("storage.open_read",
                JSONObject().put("reference", ref))).fd).use { it.readBytes() }
            check(importedBytes.contentEquals(shared.readBytes()))
            original.setEnabled("outbox", false)
            expect("permission_denied") { original.prepareSend(sendId, JSONObject().put("member", caller)) }
            original.setEnabled("outbox", true)
            assertions.put("batched_share_visibility_and_grant_check")
            val db = File(directory, "storage/history.db")
            val copyId = "a".repeat(32)
            SQLiteDatabase.openDatabase(db.path, null, SQLiteDatabase.OPEN_READWRITE).use { connection ->
                // Fail exactly at durable submission. A later unrelated save must
                // not turn an unsubmitted item into a sending or unknown row.
                connection.execSQL("CREATE TRIGGER no_send BEFORE UPDATE ON history BEGIN SELECT RAISE(ABORT, 'fixture'); END")
                connection.execSQL("CREATE TRIGGER no_task BEFORE INSERT ON history BEGIN SELECT RAISE(ABORT, 'fixture'); END")
                try {
                    check(runCatching { original.prepareSend(sendId, JSONObject().put("member", caller)) }.isFailure)
                    check(runCatching { original.prepareCopy(JSONObject(), JSONObject().put("request_id", copyId)) }.isFailure)
                } finally {
                    connection.execSQL("DROP TRIGGER no_send")
                    connection.execSQL("DROP TRIGGER no_task")
                }
            }
            check(original.outboxRecord(sendId).getString("state") == "pending")
            expect("not_found") { original.taskRecord(copyId) }
            assertions.put("failed_durable_submission_does_not_change_live_state")
            original.prepareCopy(JSONObject(), JSONObject().put("request_id", copyId))
            val denied = original.completeCopy(copyId, JSONObject().put("response", JSONObject()
                .put("status", "error").put("error", JSONObject().put("execution", "not_started")
                    .put("message", "destination is read only"))))
            check(transferPhase(denied) == "not_started" && copyRejection(denied) == "destination is read only")
            check(taskEvent("running", "complete") == StorageEvent.COMPLETE && taskEvent("complete", "complete") == null)
            assertions.put("copy_rejection_and_single_terminal_notification")
            val envelope = original.prepareSend(sendId, JSONObject().put("member", caller))
            val refreshed = envelope.getJSONObject("content").getJSONArray("files").getJSONObject(0)
            check(refreshed.getLong("grant_version") == ref.getLong("grant_version") + 2)
            original.control(request("storage.stat", JSONObject().put("reference", refreshed)))
            check(!original.outboxRecord(sendId).has("request"))
            original.completeSend(sendId, null)
            fun reply(row: JSONObject) = JSONObject().put("response", JSONObject().put("status", "ok").put("result", row))
            expect("not_found") { original.completeReceiptQuery(sendId, reply(JSONObject().put("found", false))) }
            check(original.outboxRecord(sendId).getString("state") == "unknown")
            val receive = JSONObject().put("caller", caller).put("request_id", sendId)
                .put("operation", envelope.getJSONObject("request").getJSONObject("operation").getJSONObject("operation"))
            val saved = original.control(receive)
            val itemId = saved.getString("item_id")
            check(original.control(receive).getString("item_id") == itemId)
            check(original.localStatus().getInt("unread") == 1)
            val wrong = JSONObject(saved.toString())
            wrong.getJSONObject("sender").put("incarnation", "other")
            expect("not_found") { original.completeReceiptQuery(sendId, reply(wrong)) }
            check(original.completeReceiptQuery(sendId, reply(saved)).getString("state") == "received")
            for (index in 0..1) {
                val batch = original.beginAttachments(itemId)
                check(batch.getInt("saved") == index)
                val stage = File(directory, "stage").also { shared.copyTo(it) }
                original.publishAttachment(itemId, index, stage, JSONObject().put("name", "hello.txt")
                    .put("mime_type", "text/plain").put("inbox_grant", batch.getLong("inbox_grant")))
                if (index == 0) {
                    original.interruptAttachments(itemId)
                    check(original.localStatus().getJSONArray("inbox").getJSONObject(0).getString("attachment_state") == "interrupted")
                }
            }
            val received = original.control(request("content.receipt", JSONObject().put("item_id", sendId)))
            check(received.getString("attachment_state") == "complete" && !received.has("attachments"))
            val read = original.control(request("content.mark_read", JSONObject().put("item_id", itemId)))
            original.completeReceiptQuery(sendId, reply(read))
            val late = original.completeReceiptQuery(sendId, reply(saved)).getJSONObject("receipt").getJSONObject("result")
            check(late.getString("attachment_state") == "complete" && !late.isNull("read_at_ms"))
            expect("request_conflict") { original.completeReceiptQuery(sendId, reply(JSONObject(read.toString()).put("item_id", "another"))) }
            assertions.put("receipt_sender_item_and_late_reply")
            val mailbox = original.localStatus()
            check(mailbox.getInt("unread") == 0)
            val attachments = mailbox.getJSONArray("inbox").getJSONObject(0).getJSONArray("attachments")
            check(attachments.length() == 2)
            for (index in 0..1) {
                val file = original.attachment(attachments.getJSONObject(index).getString("token")).first
                check(file.readBytes().contentEquals(shared.readBytes()))
            }
            check(ExchangeProvider.mime("test.mp3", "application/octet-stream") == "audio/mpeg")
            assertions.put("exchange_receipt_miss_duplicate_resume_bytes_read_mime")
            assertions.put("long_unicode_share_name_preserves_content")
            val beforeCancelledImport = File(directory, "storage/outbox").list()!!.toSet()
            shared.writeBytes(ByteArray(256 * 1024) { 7 })
            var cancellationChecks = 0
            val cancelled = "c".repeat(32)
            original.beginShareImport(cancelled)
            try {
                expect("cancelled") {
                    original.stageShare(cancelled, android.net.Uri.fromFile(shared), "cancelled.bin",
                        "application/octet-stream", CancellationSignal()) { ++cancellationChecks >= 4 }
                }
            } finally { original.endShareImport(cancelled) }
            check(!File(directory, "storage/share-staging/$cancelled").exists())
            check(File(directory, "storage/outbox").list()!!.toSet() == beforeCancelledImport)
            assertions.put("cancelled_share_import_removes_partial_file")

            val phone = JSONObject().put("member", JSONObject(caller.toString()).put("endpoint", "phone"))
            val desktop = JSONObject().put("member", JSONObject(caller.toString()).put("endpoint", "desktop"))
            val candidates = listOf(phone, desktop)
            var described = 0
            val executor = CoreService.copyExecutor(candidates) { candidate ->
                described++
                val response = if (candidate === phone) JSONObject().put("status", "error")
                    .put("error", JSONObject().put("code", "unsupported_capability"))
                else JSONObject().put("status", "ok").put("result", JSONObject().put("id", "storage.copy"))
                JSONObject().put("response", response)
            }
            check(executor === desktop && described == 2)
            described = 0
            try {
                CoreService.copyExecutor(candidates) {
                    described++
                    JSONObject().put("response", JSONObject().put("status", "error")
                        .put("error", JSONObject().put("code", "connection_closed").put("message", "fixture offline")))
                }
                error("An uncertain capability query must not choose another executor.")
            } catch (error: IllegalStateException) { check(error.message == "fixture offline" && described == 1) }
            assertions.put("copy_executor_uses_declared_capability_before_binding")
            val obj = JSONObject(begun.getJSONObject("object").toString()).apply { remove("version") }
            val stream = request("storage.open_write", JSONObject().put("intent_id", intent))
            ParcelFileDescriptor.AutoCloseOutputStream(original.openWrite(stream).fd).use { it.write(payload) }
            val before = original.control(request("storage.stat", JSONObject().put("reference", obj)))
            // Both the former temporary name pattern and its UUID-shaped variant are legal user names.
            val outboxRoot = original.localStatus().getJSONArray("roots").let { rows ->
                (0 until rows.length()).map { rows.getJSONObject(it).getJSONObject("object") }
                    .first { it.getString("root") == "outbox" }
            }
            val userName = ".weviar-import-report.part"
            val userIntent = testId + "-reserved"
            original.control(request("storage.begin_write", JSONObject().put("parent", outboxRoot)
                .put("name", userName).put("intent_id", userIntent).put("size", payload.size)))
            ParcelFileDescriptor.AutoCloseOutputStream(original.openWrite(request("storage.open_write",
                JSONObject().put("intent_id", userIntent))).fd).use { it.write(payload) }
            original.control(request("storage.finish", JSONObject().put("intent_id", userIntent)
                .put("bytes_written", payload.size)))
            val oldStyle = File(directory, "storage/outbox/.weviar-import-" + "f".repeat(32) + ".part")
            oldStyle.writeBytes(payload)
            val unfinished = File(directory, "storage/share-staging/import-unfinished.part").apply { writeBytes(payload) }
            val interrupted = "d".repeat(32)
            original.beginShareImport(interrupted)
            val partial = original.stageShare(interrupted, android.net.Uri.fromFile(shared), "partial",
                "application/octet-stream", CancellationSignal()) { false }.staged
            val published = File(directory, "storage/outbox/" + partial.name)
            android.system.Os.link(partial.path, published.path)
            val second = File(partial.parentFile, "e".repeat(32)).apply { writeBytes(payload) }
            val unrelated = File(published.parentFile, second.name).apply { writeText("other") }
            val reopened = constructor.newInstance(isolated)
            check(!partial.exists() && !published.exists() && !second.exists() && unrelated.readText() == "other")
            check(reopened.beginShareImport(interrupted) == null)
            reopened.endShareImport(interrupted)
            assertions.put("interrupted_batch_cleans_only_uncommitted_links")
            val listed = reopened.control(request("storage.list", JSONObject().put("reference", outboxRoot)))
                .getJSONArray("entries")
            val names = (0 until listed.length()).map { listed.getJSONObject(it).getString("name") }
            check(userName in names && oldStyle.name in names && !unfinished.exists())
            check(oldStyle.readBytes().contentEquals(payload))
            check(File(directory, "storage/outbox/$userName").readBytes().contentEquals(payload))
            assertions.put("shared_root_name_survives_private_staging_cleanup")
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
