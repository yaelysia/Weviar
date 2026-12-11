package org.weviar.android

import org.json.JSONObject
import org.weviar.core.CoreException
import org.weviar.core.NativeFd
import org.weviar.core.PlatformStorage

/** A detached descriptor has exactly one owner: Rust consumes and closes it. */
internal class NativeStorageBridge(private val store: StorageStore) : PlatformStorage {
    override fun control(requestJson: String): String = try {
        // Rust verifies the caller/intent's durable completed DataReceipt before
        // invoking finish. This internal flag cannot be supplied in request JSON.
        JSONObject().put("ok", true).put("result",
            store.control(JSONObject(requestJson), completedStreamVerified = true)).toString()
    } catch (error: Exception) {
        JSONObject().put("ok", false).put("error", failure(error)).toString()
    }

    override fun openRead(requestJson: String): NativeFd = descriptor { store.openRead(JSONObject(requestJson)) }
    override fun openWrite(requestJson: String): NativeFd = descriptor { store.openWrite(JSONObject(requestJson)) }

    private fun descriptor(open: () -> StorageStore.Descriptor): NativeFd {
        try {
            val value = open()
            value.fd.use {
                require(value.offset >= 0 && (value.length == null || value.length >= 0))
                val fd = it.detachFd()
                return NativeFd(fd, value.offset.toULong(), value.length?.toULong())
            }
        } catch (error: Exception) {
            throw CoreException.Operation(failure(error).toString())
        }
    }

    private fun failure(error: Exception): JSONObject {
        val code = when (error) {
            is StorageStore.Failure -> error.code
            is SecurityException -> "permission_denied"
            is java.io.FileNotFoundException -> "not_found"
            else -> "unavailable"
        }
        // Provider exceptions can include document URIs. Keep those local.
        return JSONObject().put("code", code)
            .put("message", if (error is StorageStore.Failure) error.message else "Android 存储提供方暂时不可用。")
            .put("execution", if (error is StorageStore.Failure) error.execution else "unknown")
    }
}
