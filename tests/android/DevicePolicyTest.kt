package org.weviar.android

private fun device(vararg caps: String, local: Boolean = false, connection: String = "c", state: String = "online", platform: String = "linux", member: String = "m") =
    ConsoleDevice("id", "id", platform, local, if (local) "" else connection, state, caps.toSet(), member, "i", "me")

fun main() {
    // A tab appears only for what the device publishes.
    val full = device("node.management.v1", "terminal.sessions", "terminal.command.v2")
    check(deviceTabs(full) == DeviceTab.entries.toList())
    check(deviceTabs(full.copy(state = "offline")) == DeviceTab.entries.toList())
    check(deviceTabs(null) == listOf(DeviceTab.Overview))
    check(deviceTabs(device(platform = "android")) == listOf(DeviceTab.Overview))
    check(deviceTabs(device("terminal.command.v1")) == listOf(DeviceTab.Overview, DeviceTab.Projects, DeviceTab.Terminal))
    check(DeviceTab.Projects !in deviceTabs(device("node.management.v1", member = "")))
    check(canRunCommand(device("terminal.command.v1")) && !canRunCommand(device("terminal.sessions")))
    check(deviceLimits(full).isEmpty() && deviceLimits(device(platform = "android")).isEmpty())
    check(deviceLimits(device()).startsWith("还没有读到"))
    check(deviceLimits(device("terminal.sessions")).contains("维护、日志") && !deviceLimits(device("terminal.sessions")).contains("终端"))

    // Unknown is not offline.
    check(deviceState(device(local = true, state = "offline"), false).label == "在线")
    check(deviceState(device(connection = ""), true).label == "没有连接")
    check(deviceState(device(state = "unpaired"), null).label == "没有连接")
    check(deviceState(device(state = "offline"), null).label == "离线")
    check(deviceState(device(state = "unknown"), false).label == "离线")
    check(deviceState(device(state = "unknown"), true).label == "在线")
    check(deviceState(device(state = "unknown"), null).label == "未确认")

    check(systemName("windows") == "Windows" && systemName("plan9") == "plan9")
    check(routeName("relay") == "公共中继" && routeName("") == "" && routeName("x") == "x")
    check(byteSize(-1) == "未知" && byteSize(0) == "0 B" && byteSize(1023) == "1023 B" && byteSize(1024) == "1 KB")
    check(byteSize(1536) == "1.5 KB" && byteSize(15_728_640) == "15 MB" && byteSize(107_374_182_400) == "100 GB")
    check(percent(1, 0) == 0 && percent(1, 3) == 33 && percent(5, 3) == 100 && percent(-1, 3) == 0)
    check(percent(Long.MAX_VALUE, Long.MAX_VALUE) == 100)
    check(nearlyFull(10, 100) && !nearlyFull(11, 100) && !nearlyFull(0, 0))

    // An alpha comes before the version it leads to.
    check(versionKey("v1.2.3") == listOf(1, 2, 3, Int.MAX_VALUE) && versionKey("1.2.3-alpha.4") == listOf(1, 2, 3, 4))
    check(listOf("1.2", "1.2.3-beta.1", "01.2.3", "1.2.3-alpha.0", "1.2.3 ; ls").all { versionKey(it) == null })
    check(versionNewer("1.2.3", "1.2.3-alpha.9") && !versionNewer("1.2.3-alpha.9", "1.2.3"))
    check(versionNewer("1.2.3-alpha.10", "1.2.3-alpha.9") && versionNewer("1.10.0", "1.9.9"))
    check(!versionNewer("1.2.3", "1.2.3") && !versionNewer("", "1.2.3") && !versionNewer("1.2.4", ""))

    // Every state that is still moving has a name and a tone.
    for (phase in listOf("queued", "running", "checking", "downloading", "transferring", "verifying", "installing", "switching"))
        check(jobBusy(phase) && jobTone(phase) == "accent" && jobName(phase) != phase)
    check(!jobBusy("complete") && !jobBusy("unknown") && !jobBusy("available") && !jobBusy(""))
    check(jobTone("unknown") == "warning" && jobTone("timed_out") == "danger" && jobName("idle") == "")

    // Terminal.
    check(terminalSize(0, 0, 10f, 20f) == 30 to 80 && terminalSize(1000, 1000, 10f, 20f) == 50 to 100)
    check(terminalSize(100_000, 100_000, 1f, 1f) == 120 to 240 && terminalSize(10, 10, 10f, 20f) == 8 to 20)
    val mixed = "a".repeat(8191) + "织域😀"
    val parts = terminalChunks(mixed)
    check(parts.joinToString("") == mixed && parts.all { it.toByteArray().size <= 8192 } && parts.size == 2)
    check(terminalChunks("").isEmpty() && terminalChunks("😀", 4) == listOf("😀"))
    check(controlKey('c') == "\u0003" && controlKey('C') == "\u0003" && controlKey('[') == "\u001b" && controlKey('1') == null)
    check(terminalCursor("ab", 0, 2) == "ab " to 2)
    check(terminalCursor("ab", 0, 0) == "ab" to 0)
    check(terminalCursor("ab", 0, 4) == "ab   " to 4)
    check(terminalCursor("ab", 2, 1) == "ab\n\n  " to 5)
    check(terminalCursor("织域x", 0, 4) == "织域x" to 2)
    check(wideCharacter('织'.code) && !wideCharacter('a'.code) && wideCharacter(0x1F600))

    // Folders.
    check(pathRelation("/a/b", "/a/b/", false) == PathRelation.Same && pathRelation("/a/b/c", "/a/b", false) == PathRelation.Inside)
    check(pathRelation("/a", "/a/b", false) == PathRelation.Contains && pathRelation("/a/bc", "/a/b", false) == PathRelation.None)
    check(pathRelation("C:/Code/X", "c:\\code\\x", true) == PathRelation.Same && pathRelation("/A", "/a", false) == PathRelation.None)
    check(absolutePath("C:\\x", true) && absolutePath("\\\\host\\x", true) && !absolutePath("/x", true))
    check(absolutePath("/x", false) && !absolutePath("x", false) && !absolutePath("~/x", false))
    check(directoryProblem(true, true, true, true) == "" && directoryProblem(true, true, true, null) == "")
    check(directoryProblem(true, false, false, false).contains("重新加入") && directoryProblem(true, true, false, false) == "设备离线")
    check(directoryProblem(false, true, true, false).contains("找不到") && directoryProblem(false, true, true, null) == "暂时不可用")

    // A process without an identity could be another one by now.
    check(canEndProcess(20, "x", 10) && !canEndProcess(20, "", 10) && !canEndProcess(10, "x", 10) && !canEndProcess(1, "x", 10))
    check(powerCall("shutdown") == "system.power.shutdown" && powerCall("sleep") == "system.power.suspend" && powerCall("x") == null)
    check(validMac("3C:52:82:00:00:01") && validMac("3c5282000001") && !validMac("3C:52:82:00:00") && !validMac("3C:52:82:00:00:0G"))
    check(logKinds.map { it.first }.toSet().size == logKinds.size)
    println("Device policy: passed")
}
