package org.weviar.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.AtomicFile
import android.util.Base64
import org.json.JSONObject
import java.io.File
import java.util.concurrent.ConcurrentHashMap

/** Debug transport only; native calls still validate their signed member proof. */
class ProbeReceiver : BroadcastReceiver() {
    companion object { private val active = ConcurrentHashMap.newKeySet<String>() }

    override fun onReceive(context: Context, intent: Intent) {
        val id = intent.getStringExtra("request_id") ?: return
        if (!id.matches(Regex("[A-Za-z0-9_-]{1,64}"))) return
        val directory = File(context.filesDir, "probe-results")
        val result = File(directory, "$id.json")
        val receipt = File(directory, "$id.request.json")
        if (intent.action == "org.weviar.android.PROBE_STATUS") {
            // No service lookup or disk write. The live receiver is the only
            // process that can still own a registered request without a result.
            resultCode = when {
                result.isFile -> 13
                id in active -> 11
                receipt.isFile -> 12
                else -> 0
            }
            return
        }
        if (intent.action != "org.weviar.android.PROBE" || result.exists() || active.contains(id)) return
        directory.mkdirs()

        fun save(value: JSONObject) {
            value.put("request_id", id).put("completed_at_ms", System.currentTimeMillis())
            val atomic = AtomicFile(result)
            val stream = atomic.startWrite()
            try { stream.write(value.toString().toByteArray(Charsets.UTF_8)); atomic.finishWrite(stream) }
            catch (error: Exception) { atomic.failWrite(stream); throw error }
        }

        if (receipt.exists()) {
            save(JSONObject().put("ok", false).put("state", "unknown").put("message", "Prior request has no result; it was not replayed."))
            return
        }
        try {
            val encoded = intent.getStringExtra("request_b64") ?: error("missing_request")
            require(encoded.length <= 90_000) { "request_too_large" }
            val bytes = Base64.decode(encoded, Base64.DEFAULT)
            require(bytes.size <= 65_536) { "request_too_large" }
            val request = JSONObject(String(bytes, Charsets.UTF_8))
            val owner = CoreService.instance ?: error("Open Weviar or enable its continuous connection before sending a probe.")
            receipt.writeText(request.toString())
            active.add(id)
            if (request.optString("op") in setOf("storage_contract", "storage_recovery_contract")) {
                val pending = goAsync()
                Thread({
                    try {
                        val result = if (request.getString("op") == "storage_recovery_contract")
                            StorageContractProbe.runRecovery(context.applicationContext, request.getString("test_id"))
                        else StorageContractProbe.run(context.applicationContext, request.getString("test_id"), if (request.isNull("root_id")) null else request.getString("root_id"))
                        save(JSONObject().put("ok", true).put("result", result))
                    }
                    catch (error: Exception) { save(JSONObject().put("ok", false).put("error", error.javaClass.simpleName).put("message", error.message ?: "")) }
                    finally { active.remove(id); pending.finish() }
                }, "weviar-storage-contract").start()
                return
            }
            // The bound Service owns this work; the receiver does not retain a long broadcast.
            owner.submit(request) { response ->
                try { save(response) } finally { active.remove(id) }
            }
        } catch (error: Exception) {
            active.remove(id)
            save(JSONObject().put("ok", false).put("error", error.javaClass.simpleName)
                .put("message", error.message ?: ""))
        }
    }
}
