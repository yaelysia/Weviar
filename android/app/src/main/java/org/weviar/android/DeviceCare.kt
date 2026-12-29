package org.weviar.android

import android.app.Dialog
import android.text.InputType
import android.view.View
import android.widget.LinearLayout
import org.json.JSONObject

/** Version, agents, connection, processes, environment and power of one device. */
internal class CarePanel(page: DeviceActivity) : DevicePanel(page) {
    private val node = ui.column()
    private val agents = ui.column()
    private val more = ui.column()
    private var status: JSONObject? = null
    private var providers: List<JSONObject>? = null
    private var error = ""
    private var agentError = ""
    private var statusAt = 0L
    private var agentsAt = 0L
    private var reading = false
    private var readingAgents = false
    /** A package sent by another computer is tracked there, by the id chosen here. */
    private var delivery: Delivery? = null
    private var deliveryText = ""
    private var catalog = ""
    private var sheet: CareSheet? = null

    private class Delivery(val provider: String, val request: String, val version: String)

    init { listOf(node, agents, more).forEach { view.addView(it) } }

    override fun show() {
        draw()
        if (page.usable && statusAt == 0L) reload()
    }

    override fun tick() {
        val now = System.currentTimeMillis()
        val busy = jobBusy(status.child("update").text("phase")) || status?.optBoolean("updating") == true || delivery != null
        if (now - statusAt > if (busy) 2_500 else 20_000) readStatus()
        if (now - agentsAt > if (providers.orEmpty().any { jobBusy(it.child("job").text("phase")) }) 3_000 else 45_000) readAgents()
        sheet?.tick()
    }

    override fun reload() { readStatus(); readAgents() }

    private fun readStatus() {
        if (reading || !page.usable) return
        reading = true
        followDelivery()
        read("device.lifecycle.status") { reply ->
            reading = false
            statusAt = System.currentTimeMillis()
            error = if (reply.ok) "" else reply.message
            if (reply.ok) {
                status = reply.result
                val update = reply.result.child("update")
                device?.let { TaskFeed.update(it, update.text("phase"), update.text("message")) }
            }
            draw()
        }
    }

    private fun followDelivery() {
        val current = delivery ?: return
        val source = ConsoleHub.device(current.provider) ?: return
        page.call("device.lifecycle.status", source.args("distribution_request_id" to current.request)) { reply ->
            if (delivery !== current) return@call
            val phase = reply.result.text("phase")
            deliveryText = if (!reply.ok) "暂时查不到进度，会继续查询原任务。" else
                listOf(jobName(phase), reply.result.text("message")).filter { it.isNotEmpty() }.joinToString("。")
            if (reply.ok && !jobBusy(phase)) delivery = null
            if (reply.ok && phase == "complete") { catalog = ""; ConsoleHub.refresh(force = true); reload() }
            draw()
        }
    }

    private fun readAgents() {
        if (readingAgents || !page.usable) return
        readingAgents = true
        read("agent.provider.list") { reply ->
            readingAgents = false
            agentsAt = System.currentTimeMillis()
            agentError = if (reply.ok) "" else reply.message
            if (reply.ok) providers = reply.result.rows("agents")
            draw()
        }
    }

    private fun draw() {
        val target = device ?: return
        drawNode(target)
        drawAgents(target)
        more.redraw(listOf(target.capabilities, target.local)) {
            addView(section("更多") {
                val rows = listOf<Pair<View, Boolean>>(
                    ui.actionRow("连接", "接入状态、端口和它看到的其他设备", "link") { open(ConnectionSheet(page)) }.view to true,
                    ui.actionRow("进程", "查看和结束进程", "activity") { open(ProcessSheet(page)) }.view to true,
                    ui.actionRow("开发环境", "常用工具和版本", "tool") { open(EnvironmentSheet(page)) }.view to true,
                    ui.actionRow("外部工具", "登记过的工具和用途", "project") { open(ToolsSheet(page)) }.view to target.has("node.external-tools.v1"),
                    ui.actionRow("电源", "关机、重启、休眠和唤醒", "power") { open(PowerSheet(page)) }.view to true,
                ).filter { it.second }
                rows.forEachIndexed { index, (row, _) -> if (index > 0) addView(ui.divider()); addView(row) }
            })
            if (!target.has("node.external-tools.v1")) addView(ui.note("这台设备的织域版本不支持登记外部工具。"), fill(ui.dp(10)))
        }
    }

    private fun open(next: CareSheet) { sheet = next; next.open { if (sheet === next) sheet = null } }

    private fun drawNode(target: ConsoleDevice) {
        val value = status
        val update = value.child("update")
        val phase = update.text("phase")
        val version = value?.text("version").orEmpty().ifEmpty { target.version }
        val offered = listOf(catalog, if (phase == "available") update.text("latest") else "").filter { versionNewer(it, version) }
            .maxWithOrNull { a, b -> if (versionNewer(a, b)) 1 else if (a == b) 0 else -1 }.orEmpty()
        val blocked = when {
            value == null -> "正在读取状态"
            value.optBoolean("copying") -> "正在复制文件，结束后才能更新或重启"
            phase == "checking" -> "正在检查更新"
            value.optBoolean("updating") || jobBusy(phase) || delivery != null -> "正在更新或重启"
            value.optBoolean("busy") -> "正在更新接入"
            else -> ""
        }
        node.redraw(listOf(value?.text("name"), version, update.toString(), blocked, offered, error, page.usable, deliveryText, delivery?.request)) {
            addView(section("织域") {
                val state = when {
                    delivery != null || deliveryText.isNotEmpty() -> deliveryText.ifEmpty { "等待来源设备确认" }
                    else -> listOf(jobName(phase), update.text("message")).filter { it.isNotEmpty() }.joinToString("。")
                }
                addView(ui.actionRow("版本 ${version.ifEmpty { "未知" }}", state.ifEmpty { null }, "download", if (offered.isNotEmpty()) "有新版本" else null).view)
                addView(ui.column().apply {
                    setPadding(ui.dp(12), 0, ui.dp(12), ui.dp(12))
                    addView(ui.row().apply {
                        addView(ui.button("检查更新") { check() }.apply { isEnabled = page.usable && blocked.isEmpty() }, grow())
                        if (offered.isNotEmpty()) addView(ui.button("安装 $offered", primary = true) { install(offered) }
                            .apply { isEnabled = page.usable && blocked.isEmpty() }, grow(ui.dp(8)))
                    })
                })
                addView(ui.divider())
                addView(ui.actionRow("安装指定版本", "试用实验版，或由另一台设备下载后发送", "upload") { pickVersion(version) }.view)
                addView(ui.divider())
                addView(ui.actionRow("重启织域", blocked.ifEmpty { "连接会中断几秒，终端里的程序继续运行" }, "refresh") {
                    if (blocked.isNotEmpty()) return@actionRow ui.toast(blocked)
                    ui.confirm("重启 ${page.deviceName} 的织域？", if (target.local) "手机正通过这台电脑操作，会断开几秒后自动恢复。" else "连接会中断几秒，终端里的程序继续运行。", "重启织域") {
                        write("重启织域", "device.update.restart") { statusAt = 0 }
                    }
                }.view)
                addView(ui.divider())
                addView(ui.actionRow("设备名称", value?.text("name").orEmpty().ifEmpty { target.name }, "edit") {
                    ui.ask("设备名称", "其他设备也会看到这个名称", value?.text("name").orEmpty().ifEmpty { target.name }, "保存") { next ->
                        write("改名", "device.lifecycle.rename", "name" to next) { ConsoleHub.refresh(force = true); readStatus() }
                    }
                }.view)
            })
            if (error.isNotEmpty()) addView(ui.note("没有读到最新状态，下面是上次的结果。$error", "warning"), fill(ui.dp(10)))
        }
    }

    private fun check() {
        catalog = ""
        deliveryText = ""
        write("检查更新", "device.update.check") { statusAt = 0; readStatus() }
    }

    private fun pickVersion(current: String) = ui.ask("要安装的版本", "例如 1.2.3 或 1.2.4-alpha.1", catalog, "继续") { value ->
        val version = value.removePrefix("v")
        when {
            versionKey(version) == null -> ui.toast("版本号不完整，例如 1.2.3 或 1.2.4-alpha.1")
            !versionNewer(version, current) -> ui.toast("只能装比 $current 更新的版本")
            version.contains("-alpha.") && status.strings("capabilities").let { it.isNotEmpty() && "node.update-alpha.v1" !in it } ->
                ui.toast("这台设备要先更新到支持实验版的版本")
            else -> install(version)
        }
    }

    private fun install(version: String) {
        val target = device ?: return
        val staged = target.has("node.update-staged.v1")
        val sources = if (!staged) emptyList() else ConsoleHub.devices.filter { it.id != target.id && it.online && it.has("node.update-provider.v1") }
        fun ask(provider: ConsoleDevice?) = ui.confirm("给 ${target.name} 安装 $version？",
            (if (version.contains("-alpha.")) "这是实验版，可能不稳定。" else "") + "会重启那台设备的织域，连接会中断一会儿。终端里的程序继续运行。" +
                (if (target.local) "手机正通过它操作，更新期间会断开。" else ""), "安装") { send(target, version, provider) }
        if (sources.isEmpty()) return ask(null)
        ui.choose("由谁下载安装包", listOf(UiChoice("${target.name} 自己下载", "它要能访问 GitHub", "download") { ask(null) }) +
            sources.map { UiChoice("由 ${it.name} 下载后发送", "适合目标设备访问不了 GitHub 时", "computer") { ask(it) } })
    }

    private fun send(target: ConsoleDevice, version: String, provider: ConsoleDevice?) {
        if (provider == null) {
            write("安装 $version", "device.update.install", "version" to version) { statusAt = 0; readStatus() }
            return
        }
        val next = Delivery(provider.id, hexId(32), version)
        delivery = next
        deliveryText = "等待 ${provider.name} 确认"
        draw()
        page.call("device.update.install", target.args("version" to version, "provider_device" to provider.id,
            "provider_connection" to provider.connection.ifEmpty { null }, "request_id" to next.request)) { reply ->
            if (!reply.ok && !reply.unknown && delivery === next) {
                delivery = null
                deliveryText = "没有开始：${reply.message}"
            }
            draw()
        }
    }

    private fun drawAgents(target: ConsoleDevice) {
        val rows = providers
        agents.redraw(listOf(rows?.toString(), agentError, page.usable)) {
            addView(section("Agent") {
                if (rows == null) addView(ui.actionRow(if (agentError.isEmpty()) "正在读取…" else "没有读到 Agent 状态", agentError.ifEmpty { null }).view)
                rows?.forEachIndexed { index, row ->
                    if (index > 0) addView(ui.divider())
                    val label = if (row.text("id") == "claude-code") "Claude Code" else "Codex"
                    val job = row.child("job")
                    val version = row.text("version").trim().replace(Regex("""^\D+(?=\d)|\s*\(.*\)$"""), "")
                    val doing = if (jobBusy(job.text("phase"))) "正在" + when (job.text("action")) { "install" -> "安装"; "install-sdk" -> "安装历史组件"; else -> "更新" } else ""
                    val failed = if (job.text("phase") == "error") "上次操作没有成功：${job.text("message")}" else ""
                    addView(ui.actionRow(label, listOf(doing, version, failed, if (row.optBoolean("installed") && !row.optBoolean("skill")) "还没有接入织域" else "")
                        .filter { it.isNotEmpty() }.joinToString(" · ").ifEmpty { null }, "assistant",
                        when { !row.optBoolean("installed") -> "没有安装"; row.optBoolean("ready") -> "可以使用"; else -> "还不能用" }) { agentMenu(target, row, label) }.view)
                }
            })
            if (rows != null && agentError.isNotEmpty()) addView(ui.note("没有读到最新的 Agent 状态。$agentError", "warning"), fill(ui.dp(10)))
        }
    }

    private fun agentMenu(target: ConsoleDevice, row: JSONObject, label: String) {
        val id = row.text("id")
        val installed = row.optBoolean("installed")
        val busy = jobBusy(row.child("job").text("phase"))
        val reason = if (busy) "正在处理，请等它结束" else ""
        fun job(name: String, mode: String, effect: String) = ui.confirm("$name？", effect, name) {
            write(name, "device.component.agent_cli", "agent" to id, "mode" to mode) { agentsAt = 0; readAgents() }
        }
        val diagnostic = row.child("diagnostic")
        val choices = arrayListOf(
            UiChoice(if (installed) "更新 $label" else "安装 $label", reason, "download", enabled = !busy && page.usable) {
                job(if (installed) "更新 $label" else "安装 $label", if (installed) "update" else "install",
                    "会改动 ${target.name} 上运行账户的 $label，不会自动登录。正在使用的会话在空闲后切换到新版本。")
            },
            UiChoice(if (row.optBoolean("skill")) "重新接入织域" else "接入织域", "让 $label 知道怎样使用织域", "link", enabled = installed && page.usable) {
                write("接入织域", "device.component.install_skill", "agent" to id) { agentsAt = 0; readAgents() }
            },
        )
        val sdk = row.optJSONObject("sdk")
        if (installed && sdk != null && !sdk.optBoolean("ready") && sdk.optBoolean("installable"))
            choices += UiChoice("安装历史组件", "没有它读不到织域以外的历史会话", "clock", enabled = !busy && page.usable) {
                job("安装历史组件", "install-sdk", "从 PyPI 下载 Claude Agent SDK，装到织域专用的目录，不改动已有的 Claude Code 和 Python。")
            }
        choices += UiChoice("重新检测", listOf(diagnostic.text("label"), diagnostic.text("message")).filter { it.isNotEmpty() }.joinToString("："), "refresh", enabled = page.usable) {
            write("检测", "agent.provider.refresh") { agentsAt = 0; readAgents() }
        }
        ui.choose(label, choices)
    }
}

/** A part of the maintenance tab in its own sheet. It reads when opened and again while open. */
internal abstract class CareSheet(protected val page: DeviceActivity, private val title: String) {
    protected val ui = page.ui
    /** Fields live outside the part that is rebuilt, so a refresh does not take away what is being typed. */
    protected val head = ui.column()
    protected val body = ui.column()
    protected val foot = ui.column()
    private var dialog: Dialog? = null
    protected val shown: Boolean get() = dialog?.isShowing == true
    protected var data: JSONObject? = null
    protected var error = ""
    private var reading = false
    private var ticket = 0
    private var at = 0L

    fun open(closed: () -> Unit) {
        val content = ui.column().apply { listOf(head, body, foot).forEach { addView(it) } }
        dialog = ui.sheet(title, content).apply { setOnDismissListener { closed() } }
        draw()
        load()
    }

    protected abstract val operation: String
    protected open fun arguments(): Array<Pair<String, Any?>> = emptyArray()
    protected open val every: Long get() = 0
    protected abstract fun LinearLayout.build(value: JSONObject)

    fun tick() { if (shown && !reading && every > 0 && System.currentTimeMillis() - at > every) load() }

    /** A new request replaces the one under way, for example another search. */
    protected fun load(done: () -> Unit = {}) {
        val target = page.device
        if (target == null || !page.usable) { error = "设备恢复连接后再读取。"; draw(); return }
        reading = true
        val mine = ++ticket
        page.call(operation, target.args(*arguments())) { reply ->
            if (mine != ticket) return@call
            reading = false
            at = System.currentTimeMillis()
            if (!shown) return@call
            error = if (reply.ok) "" else reply.message
            if (reply.ok) data = reply.result
            draw()
            done()
        }
    }

    protected fun draw() = body.redraw(listOf(data?.toString(), error, page.usable, extra())) {
        val value = data
        if (error.isNotEmpty()) addView(ui.note((if (value == null) "没有读到。" else "没有读到最新内容，下面是上次的结果。") + error, "warning"))
        if (value == null) { if (error.isEmpty()) addView(ui.note("正在读取…")) else addView(ui.button("重试") { load() }, fill(ui.dp(12))); return@redraw }
        build(value)
    }
    protected open fun extra(): Any? = null

    protected fun change(label: String, id: String, vararg extra: Pair<String, Any?>, done: () -> Unit = {}) {
        val target = page.device ?: return
        if (!page.usable) return ui.toast("设备恢复连接后再试")
        page.call(id, target.args(*extra), 28_000) { reply ->
            when {
                reply.ok -> ui.toast(reply.result.text("message").ifEmpty { "已请求$label" })
                reply.unknown -> ui.tell("没有收到结果", "${label}可能已经执行。请先看现在的状态，再决定要不要重做。")
                else -> ui.tell("没有完成$label", reply.message)
            }
            done()
        }
    }
}

internal class ConnectionSheet(page: DeviceActivity) : CareSheet(page, "连接") {
    override val operation = "device.connection.network"
    override val every = 6_000L
    private var receiver: JSONObject? = null
    override fun extra() = receiver?.toString()

    init { config() }
    private fun config() {
        val target = page.device ?: return
        page.call("device.connection.get", target.args()) { reply -> if (reply.ok) { receiver = reply.result; if (shown) draw() } }
    }

    override fun LinearLayout.build(value: JSONObject) {
        val own = receiver
        val local = page.device?.local == true
        if (own != null) {
            addView(ui.actionRow("SSH 接入", own.text("message").ifEmpty { if (own.optBoolean("running")) "其他设备可以用 SSH 登录它" else "没有启用" }, "link",
                if (own.isNull("port")) null else "端口 ${own.optInt("port")}").view)
            if (!local) addView(ui.button("更改端口") {
                ui.ask("SSH 端口", "1 到 65535", if (own.isNull("port")) "" else own.optInt("port").toString(), "继续") { text ->
                    val port = text.toIntOrNull()?.takeIf { it in 1..65_535 } ?: return@ask ui.toast("请填写 1 到 65535 之间的端口")
                    ui.confirm("把 SSH 端口改成 $port？", "会核对主机密钥，并短暂断开现在的连接。端口填错会连不上这台设备。", "更改端口", true) {
                        change("更改端口", "device.connection.set_port", "port" to port) { config(); load() }
                    }
                }
            }.apply { isEnabled = page.usable }, fill(ui.dp(4)))
            else addView(ui.note("手机正通过这台电脑操作，停用接入和更改端口请在电脑上做。"), fill(ui.dp(4)))
        }
        addView(ui.sectionTitle("它看到的设备"))
        val peers = value.rows("peers")
        if (peers.isEmpty()) addView(ui.note("它还没有连接过其他设备。"))
        peers.forEachIndexed { index, peer ->
            if (index > 0) addView(ui.divider())
            val online = if (peer.isNull("online")) null else peer.optBoolean("online")
            val detail = listOf(routeName(peer.text("route")), if (peer.optInt("elapsed_ms") > 0) "${peer.optInt("elapsed_ms")} ms" else "",
                consoleWhen(parseTime(peer.text("checked")), System.currentTimeMillis()).takeIf { it.isNotEmpty() }?.let { "${it}检查" } ?: "",
                if (online == true) "" else peer.text("error").ifEmpty { peer.text("message") }).filter { it.isNotEmpty() }.joinToString(" · ")
            val row = ui.actionRow(peer.text("remark").ifEmpty { peer.text("name") }, detail, "device",
                when { peer.optBoolean("checking") -> "检查中"; online == true -> "能连上"; online == false -> "没有连上"; else -> "未确认" }) {
                change("检查连接", "device.connection.probe", "peer" to peer.text("endpoint")) { load() }
            }
            row.view.contentDescription = "${row.title.text}，${row.value.text}，${detail.trimEnd('。')}。点按重新检查连接"
            addView(row.view)
        }
        addView(ui.note("点一台设备会重新检查连接。耗时包含登录和读取状态，不是单纯的网络延迟。"), fill(ui.dp(8)))
        for (item in value.rows("transfers")) addView(ui.note("正在传输 ${item.text("name")}：${byteSize(item.optLong("bytes"))}，共 ${byteSize(item.optLong("total"))}"), fill(ui.dp(8)))
        val interfaces = value.text("interfaces").trim()
        if (interfaces.isNotEmpty()) { addView(ui.sectionTitle("网络接口")); addView(ui.code(interfaces)) }
    }
}

internal class ProcessSheet(page: DeviceActivity) : CareSheet(page, "进程") {
    override val operation = "system.process.list"
    /** The first answer only starts a sample. */
    private val sampling: Boolean get() = data?.optBoolean("refreshing") == true && data.rows("processes").isEmpty()
    override val every: Long get() = if (sampling) 1_000 else 6_000
    private var query = ""
    private var asked = ""
    override fun arguments() = arrayOf<Pair<String, Any?>>("query" to asked, "refresh" to true)

    init {
        head.addView(ui.row().apply {
            addView(ui.field("名称或编号", "") { query = it.trim() }, grow())
            addView(ui.button("搜索") { asked = query; load() }, wrap(ui.dp(8)))
        })
    }

    override fun LinearLayout.build(value: JSONObject) {
        if (sampling && asked.isEmpty()) { addView(ui.note("正在读取进程…"), fill(ui.dp(10))); return }
        val rows = value.rows("processes")
        val total = value.optInt("total", rows.size)
        addView(ui.note(when {
            rows.isEmpty() && asked.isNotEmpty() -> "没有匹配「$asked」的进程。"
            rows.size < total -> "共 $total 个，显示前 ${rows.size} 个。可以搜索名称缩小范围。"
            else -> "共 $total 个"
        }), fill(ui.dp(10)))
        for (row in rows) {
            addView(ui.divider())
            val cpu = if (row.isNull("cpu")) "" else "CPU ${"%.1f".format(row.optDouble("cpu"))}%"
            val able = canEndProcess(row.optLong("pid"), row.text("identity"), value.optLong("protected_pid", -1))
            addView(ui.actionRow(row.text("name"), listOf("编号 ${row.optLong("pid")}", cpu, "内存 ${byteSize(row.optLong("memory", -1))}")
                .filter { it.isNotEmpty() }.joinToString(" · "), null, null, if (!able) null else ({
                ui.confirm("结束进程 ${row.text("name")}？", "编号 ${row.optLong("pid")}，在 ${page.deviceName} 上。没保存的数据可能丢失。", "结束进程", true) {
                    change("结束进程", "system.process.terminate", "pid" to row.optLong("pid"), "identity" to row.text("identity")) { load() }
                }
            })).view)
        }
        if (page.device?.platform != "windows") addView(ui.note("CPU 按单个核心计算，用到多个核心的程序会超过 100%。"), fill(ui.dp(10)))
    }
}

internal class EnvironmentSheet(page: DeviceActivity) : CareSheet(page, "开发环境") {
    override val operation = "system.environment.get"
    private var refresh = false
    override fun arguments() = arrayOf<Pair<String, Any?>>("refresh" to refresh)
    override val every: Long get() = if (data?.optBoolean("refreshing") == true) 1_500 else 0

    override fun LinearLayout.build(value: JSONObject) {
        refresh = false
        addView(ui.note(if (value.optBoolean("refreshing")) "正在检测版本…"
            else consoleWhen((value.optDouble("sampled_at", 0.0) * 1000).toLong(), System.currentTimeMillis()).ifEmpty { "时间未知" } + "检测"))
        for (tool in value.rows("tools")) {
            addView(ui.divider(), fill(ui.dp(4)).apply { height = ui.dp(1) })
            addView(ui.actionRow(tool.text("name"), if (tool.optBoolean("installed")) tool.text("version").ifEmpty { "已安装，版本未知" } else "没有安装").view)
        }
        addView(ui.button("重新检测") { refresh = true; load() }.apply { isEnabled = page.usable && !value.optBoolean("refreshing") }, fill(ui.dp(12)))
    }
}

internal class ToolsSheet(page: DeviceActivity) : CareSheet(page, "外部工具") {
    override val operation = "device.external_tools.list"
    override fun arguments() = arrayOf<Pair<String, Any?>>("limit" to 64)

    override fun LinearLayout.build(value: JSONObject) {
        val rows = value.rows("tools")
        addView(ui.note(if (rows.isEmpty()) "还没有登记外部工具。" else "只列出已经登记的工具，不会安装或执行。"))
        for (row in rows) {
            val tool = row.child("tool").takeIf { it.length() > 0 } ?: row
            addView(ui.divider())
            val state = when (tool.text("availability")) { "available" -> "可用"; "unavailable" -> "不可用"; else -> "未确认" }
            addView(ui.actionRow(tool.text("name"), tool.text("description"), "tool", state).view)
            if (tool.text("invocation").isNotEmpty()) addView(ui.code(tool.text("invocation")))
        }
        addView(ui.note("登记和修改在电脑的「设置 → 外部工具」里做。"), fill(ui.dp(12)))
    }
}

internal class PowerSheet(page: DeviceActivity) : CareSheet(page, "电源") {
    override val operation = "system.power.get"

    override fun LinearLayout.build(value: JSONObject) {
        val supported = value.strings("supported")
        if (supported.isEmpty()) addView(ui.note("这台设备上的运行账户不能关机或重启。"))
        val job = value.child("job")
        if (jobName(job.text("phase")).isNotEmpty()) addView(ui.note("上次操作：${jobName(job.text("phase"))}。${job.text("message")}"), fill(ui.dp(4)))
        supported.forEachIndexed { index, action ->
            val call = powerCall(action) ?: return@forEachIndexed
            if (index > 0) addView(ui.divider())
            val detail = when (action) {
                "shutdown" -> "关机后要到现场开机，或者用网络唤醒"
                "reboot" -> "重启期间连不上这台设备"
                else -> "休眠后连不上它，要到现场或用网络唤醒"
            }
            val row = ui.actionRow(powerName(action), detail, "power") {
                ui.confirm("让 ${page.deviceName} ${powerName(action)}？", "正在运行的程序和连接会中断，没保存的内容可能丢失。" +
                    (if (page.device?.local == true) "手机正通过它操作，之后会连不上。" else ""), powerName(action), true) {
                    change(powerName(action), call) { load() }
                }
            }
            row.title.setTextColor(ui.colors.danger)
            addView(row.view)
        }
    }

    init {
        foot.addView(ui.sectionTitle("唤醒另一台设备"))
        foot.addView(ui.note("从 ${page.deviceName} 向同一网络发送唤醒包。对方要支持并开启这项功能。"))
        val saved = page.store.json("wake")
        val mac = ui.field("MAC 地址，例如 3C:52:82:00:00:00", saved.text("mac"))
        val broadcast = ui.field("广播地址", saved.text("broadcast").ifEmpty { "255.255.255.255" }).apply { inputType = InputType.TYPE_CLASS_PHONE }
        foot.addView(mac, fill(ui.dp(8)))
        foot.addView(broadcast, fill(ui.dp(8)))
        foot.addView(ui.button("发送唤醒包") {
            if (!validMac(mac.text.toString())) return@button ui.toast("MAC 地址应该是 12 位十六进制")
            page.store.save("wake", jsonOf("mac" to mac.text.toString().trim(), "broadcast" to broadcast.text.toString().trim()))
            change("发送唤醒包", "system.power.wake", "mac" to mac.text.toString().trim(), "broadcast" to broadcast.text.toString().trim())
        }, fill(ui.dp(10)))
    }
}
