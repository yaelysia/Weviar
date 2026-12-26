package org.weviar.android

import org.json.JSONObject

internal enum class StorageEvent { MESSAGE, ATTACHMENTS, SAVED, INTERRUPTED, READ, FILE, COMPLETE, FAILED }

internal fun transferPhase(record: JSONObject): String {
    if (record.optString("state") == "not_started") return "not_started"
    val latest = record.optJSONObject("latest")
    return when {
        latest?.optBoolean("found", true) == false -> "missing"
        latest?.optBoolean("accepted") == true -> "cancelling"
        else -> (latest?.optJSONObject("job") ?: latest)?.optString("phase")?.takeIf { it.isNotBlank() }
            ?: record.optJSONObject("job")?.optString("phase")?.takeIf { it.isNotBlank() }
            ?: record.optString("state", "unknown")
    }
}

internal fun taskEvent(before: String, after: String): StorageEvent? = when {
    before == after -> null
    after == "complete" -> StorageEvent.COMPLETE
    after in setOf("error", "failed", "interrupted") -> StorageEvent.FAILED
    else -> null
}

internal fun copyRejection(record: JSONObject): String =
    record.optJSONObject("receipt")?.optJSONObject("error")?.optString("message")?.takeIf { it.isNotBlank() }
        ?: "请检查来源及目标的访问权限。"
