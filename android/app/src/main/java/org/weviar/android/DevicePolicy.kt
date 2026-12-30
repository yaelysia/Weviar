package org.weviar.android

/** Pure rules of the device pages. No Android or JSON types, so they run on a plain JVM. */

internal enum class DeviceTab(val id: String, val label: String) {
    Overview("overview", "概览"), Projects("projects", "项目"), Terminal("terminal", "终端"),
    Care("care", "维护"), Logs("logs", "日志"),
}

/** Only what this device publishes gets a tab. Being away for a moment does not remove one. */
internal fun deviceTabs(device: ConsoleDevice?): List<DeviceTab> = when {
    device == null || device.phone -> listOf(DeviceTab.Overview)
    else -> listOfNotNull(
        DeviceTab.Overview,
        DeviceTab.Projects.takeIf { device.member.isNotEmpty() },
        DeviceTab.Terminal.takeIf { device.has("terminal.sessions") || canRunCommand(device) },
        DeviceTab.Care.takeIf { device.has("node.management.v1") },
        DeviceTab.Logs.takeIf { device.has("node.management.v1") },
    )
}

internal fun canRunCommand(device: ConsoleDevice): Boolean =
    device.has("terminal.command.v1") || device.has("terminal.command.v2")

/** Why some tabs are missing. Empty when nothing is missing. */
internal fun deviceLimits(device: ConsoleDevice): String {
    if (device.phone) return ""
    val tabs = deviceTabs(device)
    val missing = listOf(DeviceTab.Terminal, DeviceTab.Care, DeviceTab.Logs).filter { it !in tabs }.map { it.label }
    return when {
        missing.isEmpty() -> ""
        device.capabilities.isEmpty() -> "还没有读到这台设备支持哪些操作。连上以后会显示${missing.joinToString("、")}。"
        else -> "这台设备没有提供${missing.joinToString("、")}。更新它的织域后可能会有。"
    }
}

internal data class DeviceState(val label: String, val tone: String)

internal fun deviceState(device: ConsoleDevice, reachable: Boolean?): DeviceState = when {
    device.local -> DeviceState("在线", "good")
    device.connection.isEmpty() || device.state == "unpaired" -> DeviceState("没有连接", "muted")
    device.state == "offline" || reachable == false -> DeviceState("离线", "muted")
    device.state == "online" || reachable == true -> DeviceState("在线", "good")
    else -> DeviceState("未确认", "muted")
}

internal fun systemName(platform: String): String = when (platform) {
    "windows" -> "Windows"; "linux" -> "Linux"; "macos", "darwin" -> "macOS"; "android" -> "Android"; else -> platform
}

internal fun routeName(route: String): String = when (route) {
    "" -> ""
    "direct" -> "直连"; "relay" -> "公共中继"; "member", "member_relay" -> "成员中继"
    "proxy" -> "代理中继"; "public_proxy" -> "代理直达"; "native" -> "手机接入"; "local" -> "本机"
    else -> route
}

internal fun byteSize(value: Long): String {
    if (value < 0) return "未知"
    if (value < 1024) return "$value B"
    var size = value.toDouble()
    var unit = 0
    while (size >= 1024 && unit < 5) { size /= 1024; unit++ }
    val text = if (size >= 100) "%.0f" else if (size >= 10) "%.1f" else "%.2f"
    return String.format(java.util.Locale.US, text, size).let { if ('.' in it) it.trimEnd('0').trimEnd('.') else it } +
        " " + listOf("B", "KB", "MB", "GB", "TB", "PB")[unit]
}

internal fun percent(used: Long, total: Long): Int =
    if (total <= 0) 0 else (used.coerceIn(0, total) * 100.0 / total + .5).toInt()

/** The same limit as the desktop page. */
internal fun nearlyFull(available: Long, total: Long): Boolean =
    total > 0 && available <= total / 10

/* ---- 版本与更新 ---- */

private val versionShape = Regex("""(0|[1-9]\d{0,5})\.(0|[1-9]\d{0,5})\.(0|[1-9]\d{0,5})(?:-alpha\.([1-9]\d{0,5}))?""")

internal fun versionKey(value: String): List<Int>? = versionShape.matchEntire(value.trim().removePrefix("v"))
    ?.groupValues?.drop(1)?.mapIndexed { index, part -> if (index == 3 && part.isEmpty()) Int.MAX_VALUE else part.toInt() }

internal fun versionNewer(candidate: String, current: String): Boolean {
    val next = versionKey(candidate) ?: return false
    val now = versionKey(current) ?: return false
    for (i in next.indices) if (next[i] != now[i]) return next[i] > now[i]
    return false
}

internal fun jobName(phase: String): String = when (phase) {
    "", "idle" -> ""
    "queued", "accepted" -> "排队中"; "running" -> "处理中"; "waiting_input" -> "等你确认"
    "unknown" -> "结果待核对"; "cancelled" -> "已停止"; "complete" -> "已完成"; "error", "failed" -> "失败"
    "checking" -> "正在检查"; "downloading" -> "正在下载"; "transferring" -> "正在发送安装包"
    "verifying" -> "正在校验安装包"; "installing" -> "正在安装"; "switching" -> "正在切换到新版本"
    "available" -> "有新版本"; "up_to_date" -> "已是最新版本"; "no_release" -> "还没有正式版本"
    "waiting_event" -> "等待中"; "delivered" -> "已送达"; "expired" -> "已到期"; "timeout", "timed_out" -> "已超时"
    "interrupted" -> "已中断"; "preparing" -> "准备中"; "watching" -> "监听中"
    else -> phase
}

internal fun jobTone(phase: String): String = when (phase) {
    "running", "checking", "downloading", "transferring", "verifying", "installing", "switching", "queued", "accepted", "preparing" -> "accent"
    "waiting_input", "unknown", "interrupted" -> "warning"
    "error", "failed", "timeout", "timed_out" -> "danger"
    "complete", "delivered" -> "good"
    else -> "muted"
}

internal fun jobBusy(phase: String): Boolean = phase in setOf("queued", "accepted", "running", "checking", "downloading",
    "transferring", "verifying", "installing", "switching", "waiting_input", "waiting_event", "preparing", "watching")

/* ---- 终端 ---- */

/** Fit a terminal to the visible area. The node accepts 1-300 rows and 1-500 columns. */
internal fun terminalSize(width: Int, height: Int, cellWidth: Float, cellHeight: Float): Pair<Int, Int> {
    if (width <= 0 || height <= 0 || cellWidth <= 0 || cellHeight <= 0) return 30 to 80
    return (height / cellHeight).toInt().coerceIn(8, 120) to (width / cellWidth).toInt().coerceIn(20, 240)
}

/** One write carries at most 8192 bytes and must not split a character. */
internal fun terminalChunks(text: String, limit: Int = 8192): List<String> {
    val out = ArrayList<String>()
    val part = StringBuilder()
    var bytes = 0
    var i = 0
    while (i < text.length) {
        val point = text.codePointAt(i)
        val size = when { point < 0x80 -> 1; point < 0x800 -> 2; point < 0x10000 -> 3; else -> 4 }
        if (bytes + size > limit) { out += part.toString(); part.setLength(0); bytes = 0 }
        part.appendCodePoint(point)
        bytes += size
        i += Character.charCount(point)
    }
    if (part.isNotEmpty()) out += part.toString()
    return out
}

/** Ctrl with a letter or one of the few symbols a terminal understands. */
internal fun controlKey(value: Char): String? = when (val key = value.uppercaseChar()) {
    in 'A'..'Z' -> (key.code - 64).toChar().toString()
    '[' -> "\u001b"; '\\' -> "\u001c"; ']' -> "\u001d"; '_' -> "\u001f"; ' ', '@' -> "\u0000"
    else -> null
}

/** The screen comes without trailing blanks, so the cursor can sit after the last character. */
internal fun terminalCursor(text: String, row: Int, col: Int): Pair<String, Int> {
    val lines = text.split('\n').toMutableList()
    while (lines.size <= row) lines += ""
    val line = lines[row]
    var index = 0
    var cells = 0
    while (index < line.length && cells < col) {
        val point = line.codePointAt(index)
        cells += if (wideCharacter(point)) 2 else 1
        index += Character.charCount(point)
    }
    lines[row] = line + " ".repeat((col - cells).coerceAtLeast(0)) + if (index >= line.length) " " else ""
    val offset = lines.take(row).sumOf { it.length + 1 } + index + (col - cells).coerceAtLeast(0)
    return lines.joinToString("\n") to offset
}

internal fun wideCharacter(point: Int): Boolean = point in 0x1100..0x115F || point in 0x2E80..0x303E || point in 0x3041..0x33FF ||
    point in 0x3400..0x4DBF || point in 0x4E00..0x9FFF || point in 0xA000..0xA4CF || point in 0xAC00..0xD7A3 ||
    point in 0xF900..0xFAFF || point in 0xFE30..0xFE4F || point in 0xFF00..0xFF60 || point in 0xFFE0..0xFFE6 ||
    point in 0x1F300..0x1F64F || point in 0x1F900..0x1F9FF || point in 0x20000..0x3FFFD

/* ---- 项目目录 ---- */

internal enum class PathRelation { None, Same, Inside, Contains }

/** Whether a folder is already covered by a registered one, or would cover it. */
internal fun pathRelation(path: String, registered: String, windows: Boolean): PathRelation {
    fun parts(value: String) = value.trim().let { if (windows) it.replace('/', '\\').lowercase() else it }
        .split(if (windows) '\\' else '/').filter { it.isNotEmpty() }
    val left = parts(path)
    val right = parts(registered)
    return when {
        left == right -> PathRelation.Same
        left.size > right.size && left.subList(0, right.size) == right -> PathRelation.Inside
        right.size > left.size && right.subList(0, left.size) == left -> PathRelation.Contains
        else -> PathRelation.None
    }
}

internal fun directoryProblem(available: Boolean, active: Boolean, online: Boolean, exists: Boolean?): String = when {
    !active -> "设备已重新加入，需要更新登记"
    !online -> "设备离线"
    exists == false -> "找不到这个文件夹"
    !available -> "暂时不可用"
    else -> ""
}

internal fun absolutePath(path: String, windows: Boolean): Boolean =
    if (windows) Regex("""^(?:[A-Za-z]:[\\/]|\\\\).*""").matches(path) else path.startsWith("/")

/* ---- 进程与日志 ---- */

/** The node itself and system roots stay. Without an identity a reused PID could be hit. */
internal fun canEndProcess(pid: Long, identity: String, protectedPid: Long): Boolean =
    identity.isNotEmpty() && pid > 1 && pid != protectedPid

internal val logKinds = listOf("node" to "织域", "update" to "更新", "receiver" to "接入", "connections" to "连接",
    "agent-claude" to "Claude Code", "agent-codex" to "Codex", "power" to "电源")

internal fun powerName(action: String): String = when (action) {
    "shutdown" -> "关机"; "reboot" -> "重启设备"; "sleep", "suspend" -> "休眠"; else -> action
}

internal fun powerCall(action: String): String? = when (action) {
    "shutdown" -> "system.power.shutdown"; "reboot" -> "system.power.reboot"
    "sleep", "suspend" -> "system.power.suspend"; else -> null
}

internal fun validMac(value: String): Boolean = Regex("""^[0-9A-Fa-f]{2}([:-]?[0-9A-Fa-f]{2}){5}$""").matches(value.trim())
