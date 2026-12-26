package org.weviar.android

import android.content.ContentValues
import android.database.sqlite.SQLiteDatabase
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** Insert order stays fixed when a late receipt updates a row. All calls run under the store lock. */
internal class StorageHistory(directory: File, state: JSONObject) {
    private val db = SQLiteDatabase.openOrCreateDatabase(File(directory, "history.db"), null)
    private val floor = mutableMapOf<String, Long>()
    private val pageEnd = mutableMapOf<String, Long>()

    init {
        if (db.version == 0) {
            check(!state.has("history_version")) { "缺少本机收发历史，未创建空记录。" }
            db.beginTransaction()
            try {
                db.execSQL("""CREATE TABLE history(
                    seq INTEGER PRIMARY KEY, box TEXT NOT NULL, id TEXT NOT NULL, request TEXT,
                    unread INTEGER NOT NULL, pending INTEGER NOT NULL, recover INTEGER NOT NULL,
                    body TEXT NOT NULL, UNIQUE(box,id))""")
                db.execSQL("CREATE INDEX recent ON history(box,seq)")
                db.execSQL("CREATE INDEX receipt ON history(box,request)")
                db.execSQL("CREATE INDEX unresolved ON history(box,pending,seq)")
                db.execSQL("CREATE INDEX unread ON history(unread)")
                db.execSQL("CREATE INDEX interrupted ON history(recover)")
                for (box in listOf("inbox", "outbox", "tasks")) {
                    val rows = state.optJSONArray(box) ?: continue
                    for (index in 0 until rows.length()) put(box, rows.getJSONObject(index))
                }
                db.version = 1
                db.setTransactionSuccessful()
            } finally { db.endTransaction() }
        }
        check(db.version == 1)
        // Import and the version stamp commit together. A crash before the old
        // JSON is rewritten must never replace newer receipts with old rows.
        state.put("history_version", db.version)
        listOf("inbox", "outbox", "tasks").forEach { state.remove(it) }
        val interrupted = db.rawQuery("SELECT box, body FROM history WHERE recover=1", null).use { c ->
            buildList { while (c.moveToNext()) add(c.getString(0) to JSONObject(c.getString(1))) }
        }
        for ((box, row) in interrupted) {
            if (box == "inbox") {
                val saved = state.optJSONObject("received_files")?.optJSONArray(row.getString("item_id"))?.length() ?: 0
                val expected = row.getJSONObject("content").getJSONArray("files").length()
                row.put("attachment_state", if (saved == expected) "complete" else "interrupted")
            } else row.put("state", "unknown")
            put(box, row)
        }
    }

    private fun requestKey(sender: JSONObject, id: String): String =
        JSONArray(listOf("endpoint", "member", "incarnation").map { sender.getString(it) } + id).toString()

    fun put(box: String, row: JSONObject) {
        val id = row.getString(if (box == "inbox") "item_id" else "request_id")
        val unread = box == "inbox" && row.isNull("read_at_ms")
        val state = row.optString("state")
        val incoming = row.optString("attachment_state") in setOf("pending", "receiving")
        val recover = when (box) {
            "inbox" -> incoming
            "outbox" -> state == "sending" || state == "received" &&
                row.optJSONObject("receipt")?.optJSONObject("result")?.optBoolean("found", true) == false
            else -> state == "submitting"
        }
        val pending = when (box) {
            "inbox" -> unread || incoming || row.optString("attachment_state") == "interrupted"
            "outbox" -> state != "received" || row.optJSONObject("receipt")?.optJSONObject("result")
                ?.optString("attachment_state") in setOf("pending", "receiving")
            else -> transferPhase(row) in setOf("submitting", "running", "accepted", "cancelling", "unknown")
        }
        if (box == "outbox") {
            // The canonical content is sufficient. A read-only receipt lookup
            // uses the executor and ID, never resubmits the original body.
            row.remove("request")
            row.optJSONObject("receipt")?.optJSONObject("result")?.remove("content")
        }
        val values = ContentValues().apply {
            put("box", box); put("id", id); put("body", row.toString())
            put("unread", unread); put("pending", pending); put("recover", recover)
            if (box == "inbox") put("request", requestKey(row.getJSONObject("sender"), row.optString("request_id", id)))
        }
        if (db.update("history", values, "box=? AND id=?", arrayOf(box, id)) == 0)
            db.insertOrThrow("history", null, values)
    }

    fun get(box: String, id: String): JSONObject? =
        db.rawQuery("SELECT body FROM history WHERE box=? AND id=?", arrayOf(box, id)).use {
            if (it.moveToFirst()) JSONObject(it.getString(0)) else null
        }

    fun received(sender: JSONObject, id: String): JSONObject? =
        db.rawQuery("SELECT body FROM history WHERE box='inbox' AND request=?", arrayOf(requestKey(sender, id))).use {
            if (it.moveToFirst()) JSONObject(it.getString(0)) else null
        }

    fun unread(): Long = db.compileStatement("SELECT COUNT(*) FROM history WHERE unread=1").use { it.simpleQueryForLong() }

    private fun rows(sql: String, vararg args: String): JSONArray =
        db.rawQuery(sql, arrayOf(*args)).use { c -> JSONArray().also { while (c.moveToNext()) it.put(JSONObject(c.getString(0))) } }

    fun latestInbox(limit: Int) = rows("""SELECT body FROM
        (SELECT seq,body FROM history WHERE box='inbox' ORDER BY seq DESC LIMIT ?) ORDER BY seq""",
        limit.coerceIn(1, 200).toString())

    private fun pageStart(box: String, before: Long): Long? =
        db.rawQuery("""SELECT MIN(seq) FROM
            (SELECT seq FROM history WHERE box=? AND seq<? ORDER BY seq DESC LIMIT 100)""",
            arrayOf(box, before.toString())).use { if (it.moveToFirst() && !it.isNull(0)) it.getLong(0) else null }

    fun older(box: String, latest: Boolean = false) {
        if (latest) {
            pageEnd.remove(box)
            return
        }
        val end = floor[box] ?: return
        val next = pageStart(box, end) ?: return
        pageEnd[box] = end
        floor[box] = next
    }

    fun window(box: String, result: JSONObject): JSONArray {
        val recent = pageStart(box, Long.MAX_VALUE) ?: Long.MAX_VALUE
        val end = pageEnd[box]
        val start = if (end != null) floor.getValue(box) else recent
        floor[box] = start
        result.put("more_$box", pageStart(box, start) != null)
        result.put("historical_$box", end != null)
        // Retain only one explicitly requested page. New arrivals and older
        // unresolved records remain visible even while browsing past history.
        return rows("""SELECT body FROM history WHERE seq IN (
            SELECT seq FROM history WHERE box=? AND seq>=?
            UNION ALL SELECT seq FROM history WHERE box=? AND seq>=? AND seq<?
            UNION ALL SELECT seq FROM (SELECT seq FROM history WHERE box=? AND pending=1 AND seq<?
                ORDER BY seq DESC LIMIT 100)) ORDER BY seq""", box, recent.toString(), box, start.toString(),
            (end ?: start).toString(), box, recent.toString())
    }
}
