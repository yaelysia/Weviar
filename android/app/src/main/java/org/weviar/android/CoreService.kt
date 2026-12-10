package org.weviar.android

import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.IBinder
import org.json.JSONObject
import org.weviar.core.NativeCore
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

/** A1 keeps the node alive only while its test Activity is bound. */
class CoreService : Service() {
    companion object {
        @Volatile internal var instance: CoreService? = null
            private set
    }

    inner class LocalBinder : Binder() { val service get() = this@CoreService }
    private val worker = Executors.newSingleThreadExecutor { Thread(it, "weviar-core") }
    private val closed = AtomicBoolean(false)
    private var core: NativeCore? = null // Accessed only by worker.

    override fun onCreate() { super.onCreate(); instance = this }
    override fun onBind(intent: Intent): IBinder = LocalBinder()

    private fun open(): NativeCore = core ?: NativeCore(
        File(noBackupFilesDir, "native-node").absolutePath,
        "Weviar Android A1",
    ).also { core = it }

    private fun release() {
        val current = core ?: return
        core = null
        try { current.stop() } finally { current.destroy() }
    }

    internal fun submit(request: JSONObject, done: (JSONObject) -> Unit) {
        if (closed.get()) {
            done(JSONObject().put("ok", false).put("error", "service_stopped"))
            return
        }
        try {
            worker.execute {
                val response = try {
                    val result = when (request.getString("op")) {
                        "start" -> open().start((request.optJSONObject("options") ?: JSONObject()).toString())
                        "status" -> core?.status() ?: "{\"state\":\"stopped\"}"
                        "install_roster" -> open().installRoster(request.getJSONObject("proof").toString())
                        "call" -> (core ?: error("node_not_started")).call(
                            request.getJSONObject("target").toString(),
                            request.getJSONObject("request").toString(),
                        )
                        "stop" -> { release(); "{\"state\":\"stopped\"}" }
                        else -> error("unknown_operation")
                    }
                    JSONObject().put("ok", true).put("result", JSONObject(result))
                } catch (error: Exception) {
                    JSONObject().put("ok", false).put("error", error.javaClass.simpleName)
                        .put("message", error.message ?: "")
                }
                done(response)
            }
        } catch (_: RejectedExecutionException) {
            done(JSONObject().put("ok", false).put("error", "service_stopped"))
        }
    }

    override fun onDestroy() {
        instance = null
        closed.set(true)
        worker.execute { try { release() } finally { worker.shutdown() } }
        super.onDestroy()
    }
}
