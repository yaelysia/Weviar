package org.weviar.android

import org.json.JSONObject
import java.text.DateFormat
import java.util.Date

/** A local support summary. Never include raw status, addresses, names, codes or provider errors. */
internal data class ConnectionReport(val hint: String, val summary: String, val canRecheck: Boolean) {
    companion object {
        private fun time(ms: Long): String = if (ms > 0)
            DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.MEDIUM).format(Date(ms)) else "暂无记录"

        // Display only phase names and timing. Never render addresses, request IDs or raw errors.
        private fun lastCall(state: JSONObject): String {
            val records = state.optJSONArray("connection_diagnostics") ?: return "暂无记录"
            val epoch = state.optJSONObject("connectivity")?.optLong("run_epoch") ?: return "暂无记录"
            val row = (0 until records.length()).mapNotNull { records.optJSONObject(it) }
                .filter { it.optLong("run_epoch") == epoch && it.optString("direction") in setOf("outbound", "outbound_data") }
                .maxByOrNull { it.optLong("id") } ?: return "暂无记录"
            val events = row.optJSONArray("steps")
            val phases = (0 until (events?.length() ?: 0)).mapNotNull { events?.optJSONObject(it)?.optString("phase") }
            val path = when {
                "member_relay" in phases -> "成员中转"
                "rpc_reused" in phases -> "复用请求连接"
                "quic_reused" in phases -> "复用 QUIC"
                else -> "目标连接"
            }
            val phase = when (row.optString("phase")) {
                "address_resolve" -> "查找地址"
                "iroh_handshake" -> "网络握手"
                "member_relay" -> "中转验证"
                "tls_connect" -> "身份认证"
                "rpc", "data_transfer" -> "等待响应"
                else -> "连接建立"
            }
            val status = when (row.optString("status")) {
                "ok" -> "已收到响应"
                "running" -> phase
                "timeout" -> "$phase 超时"
                else -> "$phase 未完成"
            }
            return "$path · $status · ${row.optLong("elapsed_ms")} ms"
        }

        // Counts and network kinds only, as above.
        private fun directPaths(state: JSONObject): String {
            val rows = state.optJSONObject("connectivity")?.optJSONArray("direct") ?: return "未启用"
            val peers = (0 until rows.length()).mapNotNull { rows.optJSONObject(it) }
            if (peers.isEmpty()) return "尚未协商"
            val last = peers.minBy { it.optLong("seconds_ago") }
            val result = when {
                last.optBoolean("open") -> "已打通"
                last.isNull("error") -> "已关闭"
                last.isNull("local") -> "未取得本机协商结果"
                last.optJSONObject("remote")?.optInt("addresses") == 0 -> "对方未提供地址"
                else -> "未打通"
            }
            // A peer's previous sample may belong to another network. Describe
            // only the negotiation above, including a missing STUN result.
            val network = when (last.optJSONObject("local")?.opt("port_per_destination")) {
                true -> "本机按目标更换端口"
                false -> "本次未观察到本机端口变化"
                else -> "本机端口变化未知"
            }
            return "${peers.count { it.optBoolean("open") }}/${peers.size} 台 · 最近一次$result · $network"
        }

        fun from(state: JSONObject): ConnectionReport {
            val runtime = state.optJSONObject("android_runtime") ?: JSONObject()
            val network = state.optJSONObject("platform_status")?.optJSONObject("network") ?: JSONObject()
            val running = state.optBoolean("running") && runtime.optString("phase") == "running"
            val member = state.optJSONObject("admission")?.optString("state").orEmpty()
            val active = state.optString("membership") == "active"
            val networkProblem = when {
                !network.optBoolean("supported") -> null
                !network.optBoolean("available") -> "未连接网络，请连接 Wi-Fi 或移动网络"
                network.optBoolean("blocked") -> "系统已限制联网，请检查后台网络权限"
                network.optBoolean("suspended") -> "网络已暂停，请等待系统恢复"
                else -> null
            }
            val sync = state.optJSONObject("sync")
            val syncStatus = when {
                sync == null -> "暂无记录"
                sync.optBoolean("ok") -> "成功"
                else -> "未成功"
            }
            val mode = when {
                !running -> "未运行"
                runtime.optBoolean("foreground") -> "持续连接"
                else -> "仅页面打开时连接"
            }
            val membership = when {
                member == "retired" -> "已退役"
                member == "pending" -> "等待接纳"
                active -> "已加入"
                else -> "未加入"
            }
            val link = when {
                networkProblem != null -> networkProblem
                !network.optBoolean("supported") -> "状态不可用"
                network.optBoolean("validated") -> "可用，互联网已验证"
                else -> "互联网未验证，仍可尝试局域网"
            }
            val hint = when {
                !running -> "节点未运行，请先开启连接"
                networkProblem != null -> networkProblem
                !active -> "请在设备页查看入域状态"
                sync != null && !sync.optBoolean("ok") -> "最近一次成员同步未成功，可重新检查网络"
                !runtime.optBoolean("foreground") -> "需要熄屏收件时，请开启持续连接"
                else -> "节点运行中，设备互通以实际请求为准"
            }
            val report = listOf("节点  $mode · $membership", "网络  $link",
                "最近对外请求  " + lastCall(state),
                "自建直连  " + directPaths(state),
                "上次网络重检  " + time(state.optJSONObject("connectivity")?.optLong("last_network_change_ms") ?: 0),
                "最近一次成员同步  " + if (sync == null) syncStatus else "$syncStatus · " + time(sync.optLong("sampled_at_ms")),
                "本机采样  " + time(state.optLong("sampled_at_ms")))
            return ConnectionReport(hint, report.joinToString("\n"), running && networkProblem == null && runtime.isNull("busy"))
        }
    }
}
