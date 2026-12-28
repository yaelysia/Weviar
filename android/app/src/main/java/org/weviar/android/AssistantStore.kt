package org.weviar.android

import android.content.Context
import org.json.JSONObject

/** Small durable UI state: selected computer, drafts and the last pending send. */
internal class AssistantStore(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("weviar_assistant", Context.MODE_PRIVATE)

    private fun objectValue(key: String): JSONObject = try {
        JSONObject(prefs.getString(key, "{}") ?: "{}")
    } catch (_: Exception) {
        JSONObject()
    }

    fun selected(): AssistantComputer? {
        val value = objectValue("selected")
        val endpoint = value.optString("endpoint")
        val member = value.optString("member")
        val incarnation = value.optString("incarnation")
        if (endpoint.isEmpty() || member.isEmpty() || incarnation.isEmpty()) return null
        return AssistantComputer(endpoint, member, incarnation, value.optString("name"))
    }

    fun saveSelected(computer: AssistantComputer?) {
        val edit = prefs.edit()
        if (computer == null) edit.remove("selected")
        else edit.putString("selected", JSONObject()
            .put("endpoint", computer.endpoint).put("member", computer.member)
            .put("incarnation", computer.incarnation).put("name", computer.name).toString())
        edit.commit()
    }

    private fun draftKey(target: String, session: String?) = "$target|${session ?: "new"}"

    fun draft(target: String, session: String?): String =
        objectValue("drafts").optString(draftKey(target, session))

    fun saveDraft(target: String, session: String?, text: String, immediate: Boolean = false) {
        val drafts = objectValue("drafts")
        val key = draftKey(target, session)
        if (text.isEmpty()) drafts.remove(key) else drafts.put(key, text)
        val edit = prefs.edit().putString("drafts", drafts.toString())
        if (immediate) edit.commit() else edit.apply()
    }

    fun clearDraft(target: String, session: String?, immediate: Boolean = true) {
        saveDraft(target, session, "", immediate)
    }

    fun pending(target: String): AssistantPending? {
        val value = objectValue("pending").optJSONObject(target) ?: return null
        val text = value.optString("text")
        val requestId = value.optString("request_id")
        if (text.isEmpty() || requestId.isEmpty()) return null
        val session = if (value.isNull("session")) null else value.optString("session").takeIf { it.isNotEmpty() }
        return AssistantPending(target, session, text, requestId, value.optLong("first_sent_at", 0L))
    }

    fun savePending(pending: AssistantPending) {
        val pendingMap = objectValue("pending")
        val value = JSONObject().put("text", pending.text).put("request_id", pending.requestId)
            .put("first_sent_at", pending.firstSentAt)
        if (pending.session != null) value.put("session", pending.session)
        pendingMap.put(pending.target, value)
        prefs.edit().putString("pending", pendingMap.toString()).commit()
    }

    fun acknowledge(sent: AssistantPending): Boolean {
        val current = pending(sent.target)
        if (current != sent) return false
        if (assistantAckClearsDraft(sent, current, draft(sent.target, sent.session))) {
            clearDraft(sent.target, sent.session)
        }
        clearPending(sent.target, sent.requestId)
        return true
    }

    fun clearPending(target: String, requestId: String? = null) {
        val pendingMap = objectValue("pending")
        val existing = pendingMap.optJSONObject(target)
        if (existing != null && requestId != null && existing.optString("request_id") != requestId) return
        pendingMap.remove(target)
        prefs.edit().putString("pending", pendingMap.toString()).commit()
    }
}
