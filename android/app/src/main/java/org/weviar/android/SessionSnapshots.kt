package org.weviar.android

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.security.KeyStore
import java.security.MessageDigest
import java.util.concurrent.Executors
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** A delta is relative to exactly one immutable page, including order and deletions. */
internal fun expandSessionPage(old: JSONObject?, packet: JSONObject, field: String): JSONObject? {
    val revision = packet.text("revision").ifEmpty { return null }
    val base = packet.text("base")
    if (base.isNotEmpty() && old?.text("revision") != base) return null
    if (base == revision) return old?.optJSONObject("data")
    val data = packet.optJSONObject("data") ?: return null
    val rows = data.optJSONArray(field) ?: return null
    if (base.isEmpty()) return data
    if (packet.text("field") != field) return null
    val previous = old.child("data").optJSONArray(field) ?: return null
    val result = JSONArray()
    for (i in 0 until rows.length()) {
        val row = when (val item = rows.opt(i)) {
            is Int -> previous.optJSONObject(item) ?: return null
            is JSONObject -> item
            else -> return null
        }
        result.put(row)
    }
    return data.put(field, result)
}

/** Only the five display pages, never routes for actions, credentials, prompts awaiting approval or files.
 * Disk operations are ordered, including clear. A missing key or an unreadable file is a cache miss. */
internal object SessionSnapshots {
    private const val ALIAS = "weviar-session-preview-v1"
    private const val LIMIT = 1_048_576
    private const val DAY = 86_400_000L
    private val worker = Executors.newSingleThreadExecutor()
    private val main = Handler(Looper.getMainLooper())
    private lateinit var context: Context
    private val directory get() = File(context.noBackupFilesDir, "session-pages")
    private var secret: SecretKey? = null
    // Accessed only on the worker. A visible page can poll frequently without
    // repeatedly opening the keystore or writing the same body to flash.
    private class Entry(val bytes: ByteArray, val at: Long, val revision: String)
    private val recent = LinkedHashMap<String, Entry>(16, 0.75f, true)
    private fun remember(scope: String, entry: Entry) {
        recent[scope] = entry
        while (recent.size > 32 || recent.values.sumOf { it.bytes.size } > 4 * LIMIT)
            recent.remove(recent.keys.first())
    }
    var generation = 0; private set
    var enabled = false; private set

    fun open(app: Context) {
        context = app.applicationContext
        enabled = context.getSharedPreferences("weviar_console", 0).getBoolean("save_sessions", true)
    }

    fun clear(keep: Boolean = enabled) {
        generation++
        enabled = keep
        if (!::context.isInitialized) return
        context.getSharedPreferences("weviar_console", 0).edit().putBoolean("save_sessions", keep).apply()
        worker.execute {
            secret = null
            recent.clear()
            runCatching { KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.deleteEntry(ALIAS) }
            directory.listFiles()?.forEach { it.delete() }
        }
    }

    private fun key(): SecretKey {
        secret?.let { return it }
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        val found = store.getKey(ALIAS, null) as? SecretKey
        val value = found ?: KeyGenerator.getInstance("AES", "AndroidKeyStore").apply {
            init(KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes("GCM").setEncryptionPaddings("NoPadding").build())
        }.generateKey()
        secret = value
        return value
    }

    private fun file(scope: String) = File(directory, MessageDigest.getInstance("SHA-256")
        .digest(scope.toByteArray()).joinToString("") { "%02x".format(it) })

    fun read(scope: String, done: (JSONObject?) -> Unit) {
        if (!enabled) return done(null)
        val ticket = generation
        worker.execute {
            val page = runCatching {
                val now = System.currentTimeMillis()
                recent[scope]?.takeIf { now - it.at in 0..DAY }?.let {
                    return@runCatching JSONObject(String(it.bytes, Charsets.UTF_8))
                }
                val file = file(scope)
                if (file.length() !in 28L..(LIMIT + 28L)) return@runCatching null
                val bytes = AtomicFile(file).readFully()
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, bytes, 0, 12))
                cipher.updateAAD(scope.toByteArray())
                val decoded = cipher.doFinal(bytes, 12, bytes.size - 12)
                JSONObject(String(decoded, Charsets.UTF_8)).takeIf { now - it.optLong("at") in 0..DAY }
                    ?.also { remember(scope, Entry(decoded, it.optLong("at"), it.text("revision"))) }
            }.getOrNull()
            main.post { done(page.takeIf { generation == ticket }) }
        }
    }

    fun save(scope: String, revision: String, data: JSONObject) {
        if (!enabled) return
        val at = System.currentTimeMillis()
        worker.execute {
            runCatching {
                recent[scope]?.let {
                    if (it.revision == revision && at - it.at in 0..59_999L) return@runCatching
                }
                val bytes = jsonOf("revision" to revision, "at" to at, "data" to data).toString().toByteArray()
                val target = file(scope)
                recent.remove(scope)
                if (bytes.size > LIMIT) { target.delete(); return@runCatching }
                remember(scope, Entry(bytes, at, revision))
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(Cipher.ENCRYPT_MODE, key())
                cipher.updateAAD(scope.toByteArray())
                val encrypted = cipher.iv + cipher.doFinal(bytes)
                directory.mkdirs()
                val atomic = AtomicFile(target)
                val stream = atomic.startWrite()
                try { stream.write(encrypted); atomic.finishWrite(stream) }
                catch (failure: Exception) { atomic.failWrite(stream); throw failure }
                var total = 0L
                directory.listFiles()?.sortedByDescending { it.lastModified() }?.forEachIndexed { i, file ->
                    total += file.length()
                    if (i >= 160 || total > 16L * LIMIT || at - file.lastModified() > DAY) file.delete()
                }
            }
        }
    }
}
