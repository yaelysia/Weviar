package org.weviar.android

import android.Manifest
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.os.Build
import android.os.Bundle
import android.os.PersistableBundle
import android.provider.Settings
import android.text.TextUtils
import android.text.format.Formatter
import android.view.Gravity
import android.view.View
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.text.DateFormat
import java.util.Date
import java.util.Locale

/** This phone first, then every device of the domain. The list comes from the chosen computer. */
class MainActivity : ConsoleActivity() {
    private data class MetricViews(val value: TextView, val detail: TextView)

    private var currentCode = ""
    private var snapshot = JSONObject()
    private var operationError: String? = null
    private lateinit var nodeState: TextView
    private lateinit var memberState: TextView
    private lateinit var networkState: TextView
    private lateinit var joinSection: LinearLayout
    private lateinit var joinTitle: TextView
    private lateinit var joinDescription: TextView
    private lateinit var joinActions: LinearLayout
    private lateinit var code: TextView
    private lateinit var expiry: TextView
    private lateinit var permissions: TextView
    private lateinit var controlStatus: TextView
    private lateinit var entryBox: LinearLayout
    private lateinit var memberList: LinearLayout
    private lateinit var memberCount: TextView
    private lateinit var membersEmpty: TextView
    private lateinit var metrics: TextView
    private lateinit var battery: MetricViews
    private lateinit var memory: MetricViews
    private lateinit var disk: MetricViews
    private lateinit var errors: TextView
    private lateinit var start: Button
    private lateinit var stop: Button
    private lateinit var continuous: Button
    private lateinit var backgroundHelp: Button
    private lateinit var requestJoin: Button
    private lateinit var cancelJoin: Button
    private lateinit var copyJoin: Button
    private lateinit var refresh: Button
    override val ownsBack: Boolean get() = false
    override fun phoneChanged(snapshot: JSONObject) = render(snapshot)
    override fun consoleChanged() = render(snapshot)

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        val screen = ui.screen("织域", "本机和其他设备", onRefresh = { ConsoleHub.refresh(force = true); refreshState() })
        val content = screen.body

        val hero = ui.card(20, ui.colors.hero)
        hero.addView(ui.row().apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(ui.icon("phone", ui.colors.heroText, 20))
            addView(ui.text("本机 · Android", 14f, ui.colors.heroText), LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT,
            ).apply { marginStart = ui.dp(8) })
        })
        hero.addView(ui.spacer(12))
        nodeState = ui.text("正在读取节点状态…", 25f, ui.colors.heroText, true).apply { id = R.id.node_status }
        hero.addView(nodeState)
        memberState = ui.text("正在读取成员身份…", 14f, ui.colors.heroText).apply { id = R.id.member_status }
        hero.addView(memberState, verticalParams(6))
        val heroActions = ui.row()
        start = heroButton("连接节点", true) { send("start") }.apply { id = R.id.node_start }
        continuous = heroButton("开启持续连接", true) { enableContinuous() }.apply { id = R.id.continuous_start }
        stop = heroButton("停止连接", true) {
            ui.confirm("停止连接？", "停止节点连接并结束手机控制，保留成员身份、目录授权和本机记录。", "停止连接", true) { send("stop") }
        }.apply { id = R.id.node_stop }
        backgroundHelp = heroButton("后台设置", false) { showBackgroundHelp() }
        listOf(start, continuous, stop, backgroundHelp).forEach { button ->
            heroActions.addView(button, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
        hero.addView(heroActions, verticalParams(16))
        networkState = ui.text("正在读取网络状态…", 13f, ui.colors.heroText)
        hero.addView(networkState, verticalParams(12))
        content.addView(hero)
        errors = ui.text(size = 14f, color = ui.colors.danger).apply { visibility = View.GONE }
        content.addView(errors, verticalParams(10))

        joinSection = ui.column()
        joinTitle = ui.sectionTitle("加入织域")
        joinSection.addView(joinTitle)
        val joinCard = ui.card()
        joinDescription = ui.text("生成申请码，在已加入织域的设备面板中接纳此手机。申请码有效期为 10 分钟。", 14f, ui.colors.secondary)
        joinCard.addView(joinDescription)
        joinActions = ui.column()
        requestJoin = ui.button("生成申请码", primary = true) { send("request_join") }.apply { id = R.id.join_request }
        joinActions.addView(requestJoin, verticalParams(12))
        code = ui.text(size = 13f, color = ui.colors.secondary).apply {
            id = R.id.join_code
            typeface = Typeface.MONOSPACE
            maxLines = 3
            ellipsize = TextUtils.TruncateAt.END
            setPadding(ui.dp(12), ui.dp(12), ui.dp(12), ui.dp(12))
            background = GradientDrawable().apply { cornerRadius = ui.dp(8).toFloat(); setColor(ui.colors.soft) }
            isFocusable = true
            contentDescription = "申请码预览，点按查看完整申请码"
            setOnClickListener { showFullCode() }
        }
        joinActions.addView(code, verticalParams(12))
        copyJoin = ui.button("复制完整申请码", primary = true) { copyCode() }.apply { id = R.id.join_copy }
        joinActions.addView(copyJoin, verticalParams(8))
        cancelJoin = ui.button("取消申请") { send("cancel_join_request") }.apply { id = R.id.join_cancel }
        joinActions.addView(cancelJoin, verticalParams(6))
        joinCard.addView(joinActions)
        expiry = ui.text(size = 13f, color = ui.colors.secondary)
        joinCard.addView(expiry, verticalParams(8))
        refresh = ui.button("刷新成员状态") { send("refresh_membership") }.apply { id = R.id.member_refresh }
        joinCard.addView(refresh, verticalParams(8))
        joinSection.addView(joinCard)
        content.addView(joinSection)

        val resourceHeading = ui.row().apply { gravity = Gravity.CENTER_VERTICAL }
        resourceHeading.addView(ui.sectionTitle("本机资源"), LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        metrics = ui.text("等待采样", 13f, ui.colors.muted).apply { id = R.id.device_status; maxWidth = ui.dp(156) }
        resourceHeading.addView(metrics, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        resourceHeading.addView(ui.iconButton("refresh", "刷新资源快照") {
            node?.submit(JSONObject().put("op", "status").put("refresh_resources", true)) {}
        })
        content.addView(resourceHeading)
        val resources = ui.card(0)
        val resourceRow = ui.row()
        battery = metric(resourceRow, "电池")
        memory = metric(resourceRow, "可用内存")
        disk = metric(resourceRow, "可用存储")
        resources.addView(resourceRow)
        resources.isFocusable = true
        resources.contentDescription = "查看本机资源详情"
        resources.setOnClickListener { showLocalDetails() }
        resources.foreground = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(ui.colors.accent, 24)), null, ui.rounded(Color.WHITE, 16))
        content.addView(resources)

        val rosterHeading = ui.row().apply { gravity = Gravity.CENTER_VERTICAL }
        rosterHeading.addView(ui.sectionTitle("设备"), LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        memberCount = ui.text(size = 13f, color = ui.colors.muted).apply { maxWidth = ui.dp(140) }
        rosterHeading.addView(memberCount, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT))
        content.addView(rosterHeading)
        membersEmpty = ui.text("加入织域后可以查看其他设备。", 14f, ui.colors.secondary)
        content.addView(membersEmpty)
        entryBox = ui.column()
        content.addView(entryBox)
        memberList = ui.column()
        content.addView(memberList)

        content.addView(ui.sectionTitle("本机能力"))
        val capabilities = ui.card(0)
        val control = ui.actionRow("手机控制", "正在读取开放状态…", "control") {
            startActivity(Intent(this, ComputerUseActivity::class.java))
        }
        controlStatus = control.subtitle
        capabilities.addView(control.view)
        capabilities.addView(ui.divider())
        val permissionRow = ui.actionRow("运行权限", "通知、电池与系统授权", "shield") {
            startActivity(Intent(this, SettingsActivity::class.java))
        }
        permissions = permissionRow.subtitle.apply { id = R.id.permission_status }
        capabilities.addView(permissionRow.view)
        content.addView(capabilities)
        AndroidNavigation.setContent(this, "device", screen.root)
        render(snapshot)
    }

    private fun heroButton(label: String, filled: Boolean, action: () -> Unit) = ui.button(label, action = action).apply {
        setTextColor(if (filled) ui.colors.hero else ui.colors.heroText)
        background = RippleDrawable(ColorStateList.valueOf(0x22ffffff), GradientDrawable().apply {
            cornerRadius = ui.dp(10).toFloat()
            setColor(if (filled) ui.colors.heroText else Color.TRANSPARENT)
            if (!filled) setStroke(ui.dp(1), 0x66ffffff)
        }, null)
    }

    private fun metric(parent: LinearLayout, label: String): MetricViews {
        val column = ui.column(12)
        column.addView(ui.text(label, 13f, ui.colors.secondary))
        val value = ui.text("—", 20f, bold = true)
        column.addView(value, verticalParams(7))
        val detail = ui.text("等待采样", 13f, ui.colors.muted)
        column.addView(detail, verticalParams(5))
        parent.addView(column, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        return MetricViews(value, detail)
    }

    private fun enableContinuous() {
        try {
            operationError = null
            CoreService.enableContinuous(this)
            val prefs = getPreferences(Context.MODE_PRIVATE)
            if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                && !prefs.getBoolean("notification_requested", false)) {
                prefs.edit().putBoolean("notification_requested", true).apply()
                requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 100)
            }
        } catch (error: Exception) {
            showError(error.message ?: "无法开启持续连接。")
        }
    }

    private fun copyCode() {
        if (currentCode.isEmpty()) return
        // Display truncation is only a preview; never copy the TextView's rendered text.
        val clip = ClipData.newPlainText("织域入域申请码", currentCode)
        if (Build.VERSION.SDK_INT >= 33) clip.description.extras = PersistableBundle().apply {
            putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
        }
        getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
        Toast.makeText(this, "完整申请码已复制", Toast.LENGTH_SHORT).show()
    }

    private fun showFullCode() {
        if (currentCode.isEmpty()) return
        val content = ui.column()
        content.addView(ui.text(currentCode, 13f).apply { typeface = Typeface.MONOSPACE; setTextIsSelectable(true) })
        content.addView(ui.button("复制完整申请码", primary = true) { copyCode() }, verticalParams(12))
        ui.sheet("完整申请码", content)
    }

    private fun showBackgroundHelp() {
        val content = ui.column()
        content.addView(ui.text("关闭页面后，只有已开启的持续连接会继续运行。系统仍可能限制后台网络；离线会保留成员身份。", 15f, ui.colors.secondary))
        if (Build.BRAND.equals("HONOR", ignoreCase = true)) {
            content.addView(ui.text("荣耀后台设置", 16f, bold = true), verticalParams(16))
            content.addView(ui.text("在系统设置中搜索「应用启动管理」，找到织域，关闭自动管理，允许后台活动。按需开启自启动。后台运行可能增加耗电。\n\n若清理任务时停止了织域，请重新打开应用。可在最近任务中锁定织域，避免误清理。", 15f, ui.colors.secondary), verticalParams(8))
            content.addView(ui.button("打开系统设置") { startActivity(Intent(Settings.ACTION_SETTINGS)) }, verticalParams(12))
        }
        content.addView(ui.button("电池优化设置") { startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }, verticalParams(12))
        content.addView(ui.button("通知设置") {
            startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, packageName))
        }.apply { id = R.id.notification_settings }, verticalParams(6))
        ui.sheet("后台连接帮助", content)
    }

    private fun refreshState() {
        val runtime = snapshot.optJSONObject("android_runtime")
        if (runtime != null && ((!runtime.isNull("busy") && runtime.optString("busy").isNotBlank())
            || runtime.optString("phase") == "stopping")) {
            Toast.makeText(this, "正在处理，请稍候再刷新", Toast.LENGTH_SHORT).show()
            return
        }
        send(if (snapshot.optBoolean("running")) "refresh_membership" else "status")
    }

    private fun send(op: String) {
        val owner = node ?: return
        operationError = null
        errors.visibility = View.GONE
        owner.submit(JSONObject().put("op", op)) { result ->
            runOnUiThread {
                if (!isFinishing && !isDestroyed && !result.optBoolean("ok")) showError(result.optString("message", "操作失败。"))
            }
        }
    }

    private fun showError(message: String) {
        operationError = message
        errors.text = message
        errors.visibility = if (message.isBlank()) View.GONE else View.VISIBLE
    }

    private fun render(state: JSONObject) {
        if (isFinishing || isDestroyed || !::nodeState.isInitialized) return
        snapshot = state
        val runtime = state.optJSONObject("android_runtime") ?: JSONObject()
        val admission = state.optJSONObject("admission") ?: JSONObject()
        val platform = state.optJSONObject("platform_status") ?: JSONObject()
        val network = platform.optJSONObject("network")
        val running = state.optBoolean("running")
        val working = !runtime.isNull("busy") && runtime.optString("busy").isNotEmpty()
        val member = admission.optString("state")
        val foreground = runtime.optBoolean("foreground")
        val stopping = runtime.optString("phase") == "stopping"
        val connected = node != null
        val networkLabel = when {
            network == null -> "网络状态读取中"
            !network.optBoolean("supported", true) -> "系统网络状态不可用"
            !network.optBoolean("available") -> "等待默认网络"
            network.optBoolean("blocked") -> "系统已限制后台联网"
            network.optBoolean("suspended") -> "网络已暂停，等待恢复"
            network.isNull("validated") -> "网络可用，互联网状态读取中"
            network.optBoolean("validated") -> "网络可用"
            else -> "网络可用，互联网尚未验证"
        }
        setText(nodeState, when {
            !connected -> if (state.length() == 0) "正在读取节点状态…" else "连接服务已断开"
            stopping -> "正在停止连接…"
            running -> "节点运行中"
            runtime.optString("phase") == "starting" -> "节点启动中"
            else -> "连接已停止"
        })
        val membership = when (member) {
            "never_joined" -> "尚未加入织域"
            "pending" -> "等待现有成员接纳"
            "active" -> "已加入织域"
            "conflicted" -> "成员身份冲突"
            "retired" -> "成员已退役"
            else -> "正在读取成员身份…"
        }
        val mode = when {
            state.length() == 0 -> "连接状态读取中"
            !running && !foreground -> "已停止连接"
            foreground -> "持续连接已开启"
            else -> "仅页面打开时连接"
        }
        setText(memberState, "$membership · $mode")
        setText(networkState, "$networkLabel · 成员连通性以实际请求为准")
        start.visibility = if (!running && !stopping) View.VISIBLE else View.GONE
        continuous.visibility = if (running && !foreground && !stopping) View.VISIBLE else View.GONE
        stop.visibility = if (running || foreground || stopping) View.VISIBLE else View.GONE
        backgroundHelp.visibility = if (foreground && !stopping) View.VISIBLE else View.GONE
        listOf(start, continuous, stop, backgroundHelp).filter { it.visibility == View.VISIBLE }.forEachIndexed { index, button ->
            val params = button.layoutParams as LinearLayout.LayoutParams
            val margin = if (index == 0) 0 else ui.dp(8)
            if (params.marginStart != margin) { params.marginStart = margin; button.layoutParams = params }
        }
        enabled(start, connected && !running && !working && !stopping)
        enabled(stop, connected && (running || foreground) && !stopping)
        enabled(continuous, connected && !foreground && !stopping)

        joinSection.visibility = if (member == "active" || member.isBlank()) View.GONE else View.VISIBLE
        val retired = member == "retired"
        val conflicted = member == "conflicted"
        setText(joinTitle, if (retired || conflicted) "成员身份" else "加入织域")
        setText(joinDescription, when {
            conflicted -> "本机身份与其他成员冲突，业务访问已暂停。请在其他成员设备上解决冲突，再刷新成员状态。"
            retired -> "原身份已退役，不再接受业务访问。"
            !running -> "连接节点后可生成申请码，在已加入织域的设备面板中接纳此手机。"
            else -> "在已加入织域的设备面板中接纳这台手机。申请码有效期为 10 分钟。"
        })
        joinActions.visibility = if (retired || conflicted) View.GONE else View.VISIBLE
        enabled(requestJoin, connected && running && !working && !stopping && member in setOf("never_joined", "pending"))
        setText(requestJoin, if (member == "pending") "重新生成申请码" else "生成申请码")
        enabled(cancelJoin, connected && running && !working && !stopping && member == "pending")
        cancelJoin.visibility = if (member == "pending") View.VISIBLE else View.GONE
        enabled(refresh, connected && running && !working && !stopping)
        refresh.visibility = if (retired) View.GONE else View.VISIBLE
        currentCode = if (member == "pending") admission.optString("code") else ""
        setText(code, currentCode)
        code.visibility = if (currentCode.isEmpty()) View.GONE else View.VISIBLE
        copyJoin.visibility = code.visibility
        enabled(copyJoin, currentCode.isNotEmpty())
        val expiryText = when {
            currentCode.isNotEmpty() -> "有效期至 ${time(admission.optLong("expires_at_ms"))} · 重新生成后旧码失效\n点按申请码可查看完整内容。"
            admission.optString("request_state") == "expired" -> "申请码已过期，可以重新生成。"
            retired -> "当前版本不提供原身份重新加入入口。"
            else -> ""
        }
        setText(expiry, expiryText)
        expiry.visibility = if (expiryText.isBlank()) View.GONE else View.VISIBLE

        renderMetrics(platform)
        renderMembers(member)
        val granted = state.optJSONObject("permissions")
        val availability = state.optJSONObject("computer_use")?.optJSONObject("availability")
        val session = state.optJSONObject("computer_use")?.optJSONObject("session")
        setText(controlStatus, when {
            availability == null -> "正在读取开放状态…"
            !availability.optBoolean("enabled") -> "已暂停"
            conflicted -> "已开放 · 身份冲突，当前不可用"
            member == "retired" -> "已开放 · 成员已退役，当前不可用"
            member != "active" -> "已开放 · 尚未加入织域"
            !connected || !running -> "已开放 · 节点未运行"
            availability.optBoolean("available") && session?.optBoolean("active") == true -> "控制会话进行中"
            else -> "已开放 · ${ComputerUse.availabilityLabel(availability)}"
        })
        setText(permissions, if (granted == null) "正在读取系统授权…" else {
            val notification = if (granted.optBoolean("notifications_enabled")) "通知已开启" else "通知未开启"
            val batteryPolicy = if (granted.optBoolean("battery_optimization_exempt")) "已获电池优化豁免" else "遵循系统电池优化"
            val access = availability?.let { if (it.optBoolean("granted")) "无障碍已授权" else "无障碍未授权" }
            listOfNotNull(notification, batteryPolicy, access).joinToString(" · ")
        })
        val errorText = if (!runtime.isNull("last_error")) runtime.optString("last_error") else operationError.orEmpty()
        setText(errors, errorText)
        errors.visibility = if (errorText.isBlank()) View.GONE else View.VISIBLE
    }

    private fun renderMetrics(platform: JSONObject) {
        val batteryStatus = platform.optJSONObject("battery")
        val percent = batteryStatus?.takeUnless { it.isNull("percent") }?.optDouble("percent")
        setText(battery.value, if (percent != null && percent.isFinite() && percent in 0.0..100.0) String.format(Locale.getDefault(), "%.0f%%", percent) else "—")
        setText(battery.detail, flag(batteryStatus, "charging", "充电中", "未充电"))
        val resources = platform.optJSONObject("resources")
        updateSpace(memory, resources?.optJSONObject("memory"))
        updateSpace(disk, internalDisk(platform))
        val sampled = ((resources?.optDouble("sampled_at", 0.0) ?: 0.0) * 1000).toLong()
        setText(metrics, if (sampled > 0) "${time(sampled)} 采样" else "等待采样")
        metrics.contentDescription = describeDevice(platform)
    }

    private fun updateSpace(view: MetricViews, value: JSONObject?) {
        val known = value?.optBoolean("supported") == true && !value.isNull("available") && !value.isNull("total")
            && value.optLong("total") > 0 && value.optLong("available") in 0..value.optLong("total")
        setText(view.value, if (known) Formatter.formatShortFileSize(this, value!!.optLong("available")) else "—")
        setText(view.detail, if (known) "共 ${Formatter.formatShortFileSize(this, value!!.optLong("total"))}" else "暂不可用")
    }

    /** Devices the computer lists, then members only this phone knows about. */
    private fun renderMembers(membership: String) {
        val active = membership == "active"
        membersEmpty.visibility = if (active) View.GONE else View.VISIBLE
        memberList.visibility = if (active) View.VISIBLE else View.GONE
        if (!active) {
            entryBox.visibility = View.GONE
            setText(memberCount, "")
            setText(membersEmpty, when (membership) {
                "conflicted" -> "本机身份冲突，请在其他成员设备解决后刷新。"
                "retired" -> "原身份已退役，不能再访问其他设备。"
                "never_joined", "pending" -> "加入织域后可以查看其他设备。"
                else -> "正在读取设备…"
            })
            return
        }
        drawEntry(entryBox)
        val now = System.currentTimeMillis()
        val listed = ConsoleHub.devices.filter { it.id != ConsoleHub.self }
        val others = ConsoleHub.members.filter { member -> listed.none { it.id == member.endpoint } }
        setText(memberCount, if (ConsoleHub.ready) "${listed.count { stateOf(it).label == "在线" }} 台在线，共 ${listed.size + others.size} 台"
            else "共 ${listed.size + others.size} 台")
        val lines = listed.map { device ->
            val row = ConsoleHub.detail(device.id)
            val state = if (ConsoleHub.ready) stateOf(device) else DeviceState("未确认", "muted")
            DeviceLine(device.id, device.name, state, listOf(systemName(device.platform), when {
                device.local -> "手机通过它操作其他设备"
                state.label == "在线" -> usage(row.optJSONObject("resources"), now)
                state.label == "离线" -> parseTime(row.text("last_seen")).takeIf { it > 0 }?.let { "最后连通 ${consoleWhen(it, now)}" }.orEmpty()
                else -> ""
            }).filter { it.isNotEmpty() }.joinToString(" · "))
        } + others.map { member ->
            DeviceLine(member.endpoint, member.name, DeviceState("未确认", "muted"),
                if (!ConsoleHub.ready) "" else "${ConsoleHub.entryName} 还没有列出它")
        }
        memberList.redraw(lines to entryBox.visibility) {
            addView(ui.card(4).apply {
                addView(ui.actionRow("本机", "这部手机的电量、内存和存储", "phone") { showLocalDetails() }.view)
                lines.forEach { addView(ui.divider()); addView(deviceLine(it)) }
            }, fill(if (entryBox.visibility == View.VISIBLE) ui.dp(12) else 0))
        }
    }

    private data class DeviceLine(val id: String, val name: String, val state: DeviceState, val detail: String)

    private fun stateOf(device: ConsoleDevice) = deviceState(device,
        ConsoleHub.detail(device.id).let { if (it.isNull("reachable")) null else it.optBoolean("reachable") })

    /** A short summary of a recent sample. An old one would look like the present. */
    private fun usage(sample: JSONObject?, now: Long): String {
        val at = ((sample?.optDouble("sampled_at", 0.0) ?: 0.0) * 1000).toLong()
        if (sample == null || now - at > 10 * 60_000) return ""
        val cpu = sample.child("cpu")
        val memory = sample.child("memory")
        val total = memory.optLong("total")
        val full = sample.rows("disks").filter { nearlyFull(it.optLong("available"), it.optLong("total")) }
        return listOf(if (cpu.isNull("percent")) "" else "CPU ${cpu.optDouble("percent").toInt()}%",
            if (total <= 0) "" else "内存 ${percent(total - memory.optLong("available"), total)}%",
            if (full.isEmpty()) "" else "${full.first().text("path")} 快满了").filter { it.isNotEmpty() }.joinToString(" · ")
    }

    private fun deviceLine(line: DeviceLine): View = ui.row().apply {
        minimumHeight = ui.dp(66)
        setPadding(ui.dp(14), ui.dp(12), ui.dp(12), ui.dp(12))
        addView(View(this@MainActivity).apply { background = ui.rounded(ui.threadColor(line.id), 2) },
            LinearLayout.LayoutParams(ui.dp(4), ui.dp(34)).apply { marginEnd = ui.dp(12) })
        addView(ui.column().apply {
            addView(ui.text(line.name, 15f, if (line.state.label == "在线") ui.colors.text else ui.colors.secondary).apply {
                maxLines = 2; ellipsize = TextUtils.TruncateAt.END
            })
            if (line.detail.isNotEmpty()) addView(ui.note(line.detail).apply { maxLines = 2; ellipsize = TextUtils.TruncateAt.END }, fill(ui.dp(5)))
        }, grow())
        addView(ui.badge(line.state.label, line.state.tone), wrap(ui.dp(8)))
        addView(ui.icon("chevron", ui.colors.muted, 18), LinearLayout.LayoutParams(ui.dp(18), ui.dp(18)).apply { marginStart = ui.dp(4) })
        isFocusable = true
        contentDescription = listOf(line.name, line.state.label, line.detail).filter { it.isNotEmpty() }.joinToString("，")
        background = RippleDrawable(ColorStateList.valueOf(UiKit.withAlpha(ui.colors.accent, 24)), null, ui.rounded(Color.WHITE, 12))
        setOnClickListener { startActivity(DeviceActivity.intent(this@MainActivity, line.id, line.name)) }
    }

    private fun showLocalDetails() {
        val content = ui.column()
        content.addView(ui.text(describeDevice(snapshot.optJSONObject("platform_status") ?: JSONObject()), 15f))
        ui.sheet("本机信息", content)
    }

    private fun internalDisk(platform: JSONObject): JSONObject? {
        val disks = platform.optJSONObject("resources")?.optJSONArray("disks") ?: return null
        return (0 until disks.length()).mapNotNull { disks.optJSONObject(it) }
            .firstOrNull { it.optString("scope") == "internal_data" || it.optString("resource_id") == "android/internal-data" }
    }

    private fun flag(section: JSONObject?, key: String, yes: String, no: String): String = when {
        section == null || section.isNull(key) -> "未知"
        section.optBoolean(key) -> yes
        else -> no
    }

    private fun describeDevice(value: JSONObject): String {
        val device = value.optJSONObject("device") ?: return "正在采集本机信息…"
        val resources = value.optJSONObject("resources")
        val battery = value.optJSONObject("battery")
        val screen = value.optJSONObject("screen")
        fun space(section: JSONObject?): String {
            if (section?.optBoolean("supported") != true || section.isNull("available") || section.isNull("total")) return "暂不可用"
            return "${Formatter.formatFileSize(this, section.optLong("available"))} 可用 / ${Formatter.formatFileSize(this, section.optLong("total"))} 总量"
        }
        val percent = battery?.takeUnless { it.isNull("percent") }?.optDouble("percent")
        val percentText = if (percent != null && percent.isFinite() && percent in 0.0..100.0) String.format(Locale.getDefault(), "%.0f%%", percent) else "未知"
        val model = listOf(device.optString("manufacturer"), device.optString("model")).filter { it.isNotBlank() }.joinToString(" ").ifBlank { "设备信息暂不可用" }
        return "$model\n" +
            "Android ${device.optString("os_version", "未知")} · API ${if (device.isNull("api_level")) "未知" else device.optInt("api_level")}\n\n" +
            "电池：$percentText · ${flag(battery, "charging", "充电中", "未充电")}\n" +
            "内存：${space(resources?.optJSONObject("memory"))}\n内部数据分区：${space(internalDisk(value))}\n\n" +
            "屏幕：${flag(screen, "interactive", "亮屏", "未亮屏")} · ${flag(screen, "locked", "已锁定", "未锁定")}\n" +
            "采样时间：${time(((resources?.optDouble("sampled_at", 0.0) ?: 0.0) * 1000).toLong())}"
    }

    private fun enabled(view: View, value: Boolean) {
        view.isEnabled = value
        view.alpha = if (value) 1f else 0.48f
    }

    private fun setText(view: TextView, value: String) {
        if (view.text.toString() != value) view.text = value
    }

    private fun verticalParams(top: Int = 0) = LinearLayout.LayoutParams(
        LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT,
    ).apply { topMargin = ui.dp(top) }

    private fun time(millis: Long): String = if (millis > 0) DateFormat.getTimeInstance().format(Date(millis)) else "未知"

    override fun onResume() {
        super.onResume()
        if (!visible) return
        try { CoreService.restoreContinuous(this) }
        catch (error: Exception) { showError(error.message ?: "无法恢复持续连接。") }
        node?.submit(JSONObject().put("op", "status")) {}
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        node?.submit(JSONObject().put("op", "status")) {}
    }
}
