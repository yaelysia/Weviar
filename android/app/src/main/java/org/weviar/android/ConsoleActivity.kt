package org.weviar.android

import android.app.Activity
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.view.View
import android.widget.LinearLayout
import android.window.OnBackInvokedCallback
import android.window.OnBackInvokedDispatcher
import org.json.JSONObject

/**
 * Pages that work through the chosen computer. This class keeps the phone's node service bound,
 * reads the device list while the page is visible and drops answers that arrive after it is gone.
 */
abstract class ConsoleActivity : Activity() {
    internal lateinit var ui: UiKit
    protected val main = Handler(Looper.getMainLooper())
    protected var visible = false
        private set
    internal val store by lazy(LazyThreadSafetyMode.NONE) { ConsoleStore(this) }
    private var bound = false
    private var dark = false
    private var backCallback: OnBackInvokedCallback? = null
    private val snapshots: (JSONObject) -> Unit = {
        ConsoleHub.roster(it)
        AndroidNavigation.unread(this, ExchangeRepository.unread(it))
        phoneChanged(it)
    }
    private val hub: () -> Unit = { if (!isDestroyed) consoleChanged() }
    private val clock = object : Runnable {
        override fun run() {
            if (!visible) return
            ConsoleHub.refresh()
            tick()
            main.postDelayed(this, 3_000)
        }
    }
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            val service = (binder as CoreService.LocalBinder).service
            node = service
            ConsoleHub.attach(service)
            service.observe(snapshots)
            consoleChanged()
        }

        override fun onServiceDisconnected(name: ComponentName) {
            node = null
            ConsoleHub.attach(null)
            consoleChanged()
        }
    }
    /** The node service of this phone while the page is bound to it. */
    protected var node: CoreService? = null
        private set

    /** The chosen computer, its device list or the permission changed. */
    protected abstract fun consoleChanged()

    /** The phone's own node, its members or its transfers changed. */
    protected open fun phoneChanged(snapshot: JSONObject) {}

    /** The home page leaves going back to the system, so the app stays in the background. */
    protected open val ownsBack: Boolean get() = true

    /** Runs about every three seconds while the page is visible. */
    protected open fun tick() {}

    /** Return true after closing something inside the page. */
    protected open fun back(): Boolean = false

    override fun onCreate(state: Bundle?) {
        UiKit.applyTheme(this)
        super.onCreate(state)
        ConsoleHub.open(this)
        ui = UiKit(this)
        dark = UiKit.isDark(this)
        if (Build.VERSION.SDK_INT >= 33 && ownsBack) {
            backCallback = OnBackInvokedCallback { goBack() }
            onBackInvokedDispatcher.registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, backCallback!!)
        }
    }

    protected fun goBack() { if (!back()) finish() }
    @Deprecated("Used before Android 13")
    override fun onBackPressed() { if (ownsBack) goBack() else super.onBackPressed() }

    override fun onStart() {
        super.onStart()
        ConsoleHub.observe(hub)
        bound = bindService(Intent(this, CoreService::class.java), connection, Context.BIND_AUTO_CREATE)
    }

    override fun onResume() {
        super.onResume()
        if (UiKit.isDark(this) != dark) { recreate(); return }
        visible = true
        consoleChanged()
        main.removeCallbacks(clock)
        main.post(clock)
    }

    override fun onPause() {
        visible = false
        main.removeCallbacks(clock)
        super.onPause()
    }

    override fun onStop() {
        ConsoleHub.removeObserver(hub)
        node?.removeObserver(snapshots)
        node = null
        if (bound) unbindService(connection)
        bound = false
        super.onStop()
    }

    override fun onDestroy() {
        if (Build.VERSION.SDK_INT >= 33) backCallback?.let { onBackInvokedDispatcher.unregisterOnBackInvokedCallback(it) }
        main.removeCallbacksAndMessages(null)
        super.onDestroy()
    }

    /** Run one operation. The answer is dropped once the page no longer exists. */
    internal fun call(id: String, arguments: JSONObject, timeoutMs: Long = 25_000, done: (ConsoleReply) -> Unit) =
        ConsoleHub.call(id, arguments, timeoutMs) { reply -> if (!isDestroyed && !isFinishing) done(reply) }

    /** Which computer carries the requests, and what to do when it cannot. */
    internal fun drawEntry(box: LinearLayout) {
        val entry = ConsoleHub.entry
        val status = ConsoleHub.status
        val stamp = listOf(entry, ConsoleHub.entryName, status, ConsoleHub.computers.size)
        box.redraw(stamp) {
            if (entry == null) {
                addView(ui.card(4).apply {
                    addView(ui.actionRow("选择电脑", if (ConsoleHub.computers.isEmpty()) "加入织域后，可以选择已允许这部手机的电脑"
                        else "手机通过一台电脑查看和操作其他设备", "computer") { chooseEntry() }.view)
                }, fill(ui.dp(4)))
                return@redraw
            }
            if (status.state == ConsoleState.Ready) return@redraw
            addView(ui.card(4).apply {
                addView(ui.actionRow(ConsoleHub.entryName, consoleStateShort(status.state), "computer") { chooseEntry() }.view)
                addView(ui.note(consoleStateText(status.state, ConsoleHub.entryName, status.message),
                    if (status.state == ConsoleState.Unknown) "muted" else "warning").apply {
                    setPadding(ui.dp(14), 0, ui.dp(14), ui.dp(14))
                })
            }, fill(ui.dp(4)))
        }
        box.visibility = if (box.childCount == 0) View.GONE else View.VISIBLE
    }

    protected fun entryLine(): String {
        if (ConsoleHub.entry == null) return "还没有选择电脑"
        val name = ConsoleHub.entryName
        return when (ConsoleHub.status.state) {
            ConsoleState.Ready -> "通过 $name"
            ConsoleState.Offline -> if (ConsoleHub.devices.isEmpty()) "连不上 $name" else "连接中断，正在重试"
            else -> "$name · ${consoleStateShort(ConsoleHub.status.state)}"
        }
    }

    internal fun chooseEntry() {
        val body = ui.column()
        val dialog = ui.sheet("通过哪台电脑", body)
        fun draw() = body.redraw(listOf(ConsoleHub.computers, ConsoleHub.statuses, ConsoleHub.entry, ConsoleHub.entryName)) {
            addView(ui.note("手机把操作交给这台电脑执行，它能连接的其他设备也可以操作。"))
            for (computer in ConsoleHub.computers) {
                val status = if (computer.native) ConsoleHub.statuses[computer.key] ?: ConsoleHub.Status()
                    else ConsoleHub.Status(ConsoleState.Denied)
                val detail = when {
                    !computer.native -> "没有启用手机接入。请在它的织域成员设置中启用。"
                    status.state == ConsoleState.Ready -> "可用"
                    else -> consoleStateText(status.state, computer.name, status.message)
                }
                val current = computer.key == ConsoleHub.entry?.key
                addView(ui.divider())
                addView(ui.actionRow(if (current) ConsoleHub.entryName else computer.name, detail, "computer", if (current) "当前" else null) {
                    if (computer.native) { dialog.dismiss(); ConsoleHub.choose(computer) }
                }.view)
            }
            if (ConsoleHub.computers.isEmpty()) addView(ui.note("织域里还没有电脑。"), fill(ui.dp(10)))
        }
        val redraw = { draw() }
        draw()
        ConsoleHub.observe(redraw)
        dialog.setOnDismissListener { ConsoleHub.removeObserver(redraw) }
        ConsoleHub.probeAll()
    }

    internal fun openPage(page: Class<out Activity>, vararg extras: Pair<String, String>) {
        startActivity(Intent(this, page).apply { extras.forEach { (key, value) -> putExtra(key, value) } })
    }
}
