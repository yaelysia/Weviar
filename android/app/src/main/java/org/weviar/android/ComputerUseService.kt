package org.weviar.android

import android.accessibilityservice.AccessibilityButtonController
import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.AccessibilityServiceInfo
import android.accessibilityservice.GestureDescription
import android.content.res.Configuration
import android.graphics.Bitmap
import android.graphics.Path
import android.graphics.Point
import android.graphics.Rect
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Base64
import android.view.Display
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityWindowInfo
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

/** Public Android SDK only; references never retain an AccessibilityNodeInfo. */
class ComputerUseService : AccessibilityService() {
    companion object {
        @Volatile internal var instance: ComputerUseService? = null
            private set
        private const val OBSERVATION_AGE_MS = 30_000L
    }
    private val main = Handler(Looper.getMainLooper())
    private val images = Executors.newSingleThreadExecutor { Thread(it, "weviar-screen") }
    private val imageCallbacks = Executor { callback ->
        try { images.execute(callback) }
        catch (_: RejectedExecutionException) { callback.run() }
    }
    @Volatile private var destroyed = false
    private val screenshotTimeouts = mutableSetOf<Runnable>()
    private val observations = LinkedHashMap<String, Observation>()
    private var events = 0L
    private val eventDemand = ControlEventDemand(::updateEventSubscription)
    @Volatile private var active: Work? = null
    private data class Target(val window: Int, val path: List<Int>, val signature: String)
    private data class BackgroundWindow(val bounds: Rect, val behindActive: Boolean)
    private data class Frame(
        val display: JSONObject, val windows: JSONArray, val activeWindow: Int,
        val content: Rect?, val windowBounds: Rect?, val nodes: JSONArray,
        val background: Map<Int, BackgroundWindow>,
        val targets: Map<String, Target>, val signature: String, val truncated: Boolean,
        val partial: Boolean, val sampledAt: Long, val eventSequence: Long,
    ) {
        fun sameWindow(other: Frame, id: Int): Boolean =
            targets.values.filter { it.window == id } == other.targets.values.filter { it.window == id }
    }
    private data class Observation(
        val id: String, val caller: String, val frame: Frame, val maxNodes: Int, val maxDepth: Int,
        val created: Long = SystemClock.elapsedRealtime(),
    )
    private class Failure(val code: String, message: String) : RuntimeException(message)
    private class Work(
        val request: JSONObject, val valid: () -> Boolean, val finish: (JSONObject) -> Unit,
        val observed: Observation?, val precondition: JSONObject?,
    ) {
        val id = request.getString("request_id")
        val actions = request.getJSONObject("operation").getJSONArray("actions")
        val results = JSONArray()
        val cancelled = AtomicBoolean(false)
        var index = 0
        var submitted = false
        var inputState: String? = null
        var gesture: GestureDescription? = null
        var deadline: Runnable? = null
        var gestureDeadline: Runnable? = null
    }

    private val stopButton = object : AccessibilityButtonController.AccessibilityButtonCallback() {
        override fun onClicked(controller: AccessibilityButtonController) { ComputerUse.stopLocally(this@ComputerUseService) }
    }

    override fun onServiceConnected() {
        super.onServiceConnected()
        instance = this
        eventDemand.stop(reconnected = true)
        accessibilityButtonController.registerAccessibilityButtonCallback(stopButton, main)
        ComputerUse.changed()
    }

    // Neither a grant nor an idle control session needs a stream of UI changes.
    private fun updateEventSubscription(requested: Boolean) {
        if (destroyed || instance !== this) return
        val enabled = requested && ComputerUse.sharing(this)
        val info = serviceInfo ?: return
        val windows = AccessibilityServiceInfo.FLAG_RETRIEVE_INTERACTIVE_WINDOWS
        info.flags = if (enabled) info.flags or windows else info.flags and windows.inv()
        info.eventTypes = if (!enabled) 0 else AccessibilityEvent.TYPE_WINDOW_STATE_CHANGED or
            AccessibilityEvent.TYPE_WINDOWS_CHANGED or AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED or
            AccessibilityEvent.TYPE_VIEW_TEXT_CHANGED or AccessibilityEvent.TYPE_VIEW_SCROLLED
        serviceInfo = info
        if (Build.VERSION.SDK_INT >= 33) setCacheEnabled(enabled)
    }
    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        if (event != null) events++
    }
    override fun onInterrupt() { ComputerUse.changed() }
    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        observations.clear()
    }
    override fun onUnbind(intent: android.content.Intent): Boolean {
        if (instance === this) {
            instance = null
            stopPending()
            observations.clear()
            ComputerUse.changed()
        }
        return super.onUnbind(intent)
    }
    override fun onDestroy() {
        destroyed = true
        stopPending()
        if (instance === this) instance = null
        ComputerUse.changed()
        accessibilityButtonController.unregisterAccessibilityButtonCallback(stopButton)
        observations.clear()
        screenshotTimeouts.toList().forEach { it.run() }
        images.shutdown()
        super.onDestroy()
    }

    internal fun stopPending() {
        active?.cancelled?.set(true)
        main.post {
            eventDemand.stop()
            observations.clear()
            active?.let {
                // Android exposes no cancellation token. Keep the actual callback
                // authoritative for the current bounded gesture; discard the rest now.
                if (it.gesture == null)
                    finish(it, if (it.submitted) "cancelled" else "not_started", "session_ended", "控制会话已停止。")
            }
        }
    }
    internal fun cancelRequest(id: String) {
        val work = active
        if (work?.id == id) {
            work.cancelled.set(true)
            main.post {
                if (active === work) finish(work, if (work.submitted) "unknown" else "not_started",
                    "deadline_exceeded", "请求期限已过，后续动作已丢弃。")
            }
        }
    }

    internal fun handle(request: JSONObject, valid: () -> Boolean, done: (JSONObject) -> Unit) {
        val delivered = AtomicBoolean(false)
        val token = Any()
        val once: (JSONObject) -> Unit = { result ->
            if (delivered.compareAndSet(false, true)) {
                try {
                    eventDemand.finish(token)
                } finally {
                    done(result)
                }
            }
        }
        main.post {
            try {
                checkRequest(request, valid)
                eventDemand.begin(token)
                when (request.getJSONObject("operation").getString("method")) {
                    "inspect" -> inspect(request, request.getJSONObject("operation"), valid, once)
                    "execute" -> execute(request, valid, once)
                    else -> once(ComputerUse.failure("invalid_operation", "未知平台控制操作。"))
                }
            } catch (error: Failure) {
                once(ComputerUse.failure(error.code, error.message ?: error.code))
            } catch (error: Exception) {
                once(ComputerUse.failure("platform_error", error.message ?: error.javaClass.simpleName))
            }
        }
    }

    private fun checkAvailable() {
        if (destroyed || instance !== this) throw Failure("accessibility_not_connected", "无障碍服务连接已结束。")
        val status = ComputerUse.status(this)
        if (!status.getBoolean("available")) throw Failure(status.getString("reason"), "手机控制当前不可用。")
    }
    private fun checkRequest(request: JSONObject, valid: () -> Boolean) {
        if (!valid()) throw Failure("session_ended", "控制会话已结束。")
        if (System.currentTimeMillis() >= request.getLong("deadline_unix_ms")) throw Failure("deadline_exceeded", "请求期限已过。")
        checkAvailable()
    }
    private fun caller(request: JSONObject): String {
        val peer = request.getJSONObject("caller")
        return peer.getString("endpoint") + "/" + peer.getString("member") + "/" + peer.getString("incarnation")
    }
    private fun rect(value: Rect): JSONObject = JSONObject().put("left", value.left).put("top", value.top)
        .put("right", value.right).put("bottom", value.bottom)
    @Suppress("DEPRECATION")
    private fun display(): JSONObject {
        val selected = getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
            ?: throw Failure("display_unavailable", "默认显示器不可用。")
        val size = Point().also { selected.getRealSize(it) }
        return JSONObject().put("id", selected.displayId).put("width", size.x).put("height", size.y)
            .put("rotation", selected.rotation * 90)
    }
    private fun sensitive(node: AccessibilityNodeInfo): Boolean = Build.VERSION.SDK_INT >= 34 && node.isAccessibilityDataSensitive
    private fun describe(node: AccessibilityNodeInfo): JSONObject {
        val bounds = Rect().also { node.getBoundsInScreen(it) }
        val hidden = node.isPassword || sensitive(node)
        val text = if (hidden) "" else node.text?.toString().orEmpty()
        val description = if (hidden) "" else node.contentDescription?.toString().orEmpty()
        return JSONObject().put("view_id", node.viewIdResourceName ?: "")
            .put("class_name", node.className?.toString() ?: "").put("package", node.packageName?.toString() ?: "")
            .put("text", text.take(512)).put("description", description.take(512))
            .put("text_truncated", text.length > 512 || description.length > 512)
            .put("password_redacted", node.isPassword).put("sensitive", sensitive(node))
            .put("bounds", rect(bounds)).put("enabled", node.isEnabled).put("visible", node.isVisibleToUser)
            .put("clickable", node.isClickable).put("editable", node.isEditable).put("scrollable", node.isScrollable)
            .put("focused", node.isFocused).put("actions", JSONArray(node.actionList.map { it.id }.sorted()))
    }

    @Suppress("DEPRECATION")
    private fun capture(id: String, maxNodes: Int, maxDepth: Int, request: JSONObject, valid: () -> Boolean): Frame {
        // The main handler cannot deliver a queued deadline while traversing.
        // Check between binder calls, including sparse trees with null children.
        val deadline = request.getLong("deadline_unix_ms")
        val started = SystemClock.elapsedRealtime()
        fun checkpoint() {
            if (!valid()) throw Failure("session_ended", "控制会话已结束。")
            if (System.currentTimeMillis() >= deadline || SystemClock.elapsedRealtime() - started >= 1500L)
                throw Failure("deadline_exceeded", "读取界面超时，请减少节点数并重新观察。")
        }
        checkpoint()
        checkAvailable()
        val sampledAt = System.currentTimeMillis()
        val sampledEvents = events
        val geometry = display()
        val root = rootInActiveWindow
        val activeWindow = root?.windowId ?: -1
        val content = root?.let { Rect().also(it::getBoundsInScreen) }
        root?.recycle()
        val nodes = JSONArray()
        val windowJson = JSONArray()
        val targets = LinkedHashMap<String, Target>()
        val background = mutableMapOf<Int, BackgroundWindow>()
        val fingerprint = StringBuilder(geometry.toString())
        var truncated = false
        var partial = false
        var windowBounds: Rect? = null
        val inPath = HashSet<String>()
        fun visit(node: AccessibilityNodeInfo, window: Int, path: List<Int>, parent: String?, depth: Int) {
            try {
                checkpoint()
                if (nodes.length() >= maxNodes || depth > maxDepth) { truncated = true; return }
                val cycle = window.toString() + ":" + node.hashCode()
                if (!inPath.add(cycle)) { truncated = true; return }
                try {
                    val value = describe(node)
                    val signature = value.toString()
                    // Background content is checked only when an action can reach it.
                    // Window order, focus and geometry are always part of the frame.
                    if (window !in background) fingerprint.append(window).append(path).append(signature)
                    val ref = id + ":" + nodes.length()
                    targets[ref] = Target(window, path, signature)
                    nodes.put(value.put("node_ref", ref).put("parent_ref", parent ?: JSONObject.NULL)
                        .put("window_id", window).put("depth", depth))
                    val children = node.childCount
                    if (depth >= maxDepth && children > 0) { truncated = true; return }
                    for (index in 0 until children.coerceAtMost(maxNodes)) {
                        if (nodes.length() >= maxNodes) { truncated = true; break }
                        checkpoint()
                        val child = node.getChild(index) ?: continue
                        visit(child, window, path + index, ref, depth + 1)
                    }
                    if (children > maxNodes) truncated = true
                } finally { inPath.remove(cycle) }
            } finally { node.recycle() }
        }
        val available = windows
        try {
            for (window in available.take(16)) {
                checkpoint()
                val bounds = Rect().also(window::getBoundsInScreen)
                val value = JSONObject().put("id", window.id).put("bounds", rect(bounds))
                    .put("type", window.type).put("active", window.isActive).put("focused", window.isFocused)
                windowJson.put(value)
                fingerprint.append(value)
                // AccessibilityService.getWindows() returns the topmost window first.
                val behindActive = windowBounds != null && window.type == AccessibilityWindowInfo.TYPE_APPLICATION
                if (window.id == activeWindow) windowBounds = bounds
                else if (!window.isActive && !window.isFocused &&
                    (behindActive || window.type == AccessibilityWindowInfo.TYPE_SYSTEM)) {
                    background[window.id] = BackgroundWindow(bounds, behindActive)
                }
                val child = window.root
                if (child == null) { partial = true; continue }
                visit(child, window.id, emptyList(), null, 0)
            }
            if (available.size > 16) truncated = true
            if (available.isEmpty()) {
                rootInActiveWindow?.let { visit(it, it.windowId, emptyList(), null, 0) }
                partial = true
            }
        } finally { available.forEach { it.recycle() } }
        checkpoint()
        if (nodes.length() == 0) partial = true
        val digest = MessageDigest.getInstance("SHA-256").digest(fingerprint.toString().toByteArray())
            .joinToString("") { "%02x".format(it) }
        checkpoint()
        return Frame(geometry, windowJson, activeWindow, content, windowBounds, nodes, background, targets,
            digest, truncated, partial, sampledAt, sampledEvents)
    }

    private fun observe(request: JSONObject, options: JSONObject, valid: () -> Boolean): Observation {
        val maxNodes = options.optInt("max_nodes", 300).coerceIn(1, 500)
        val maxDepth = options.optInt("max_depth", 16).coerceIn(1, 24)
        val id = UUID.randomUUID().toString()
        val observation = Observation(id, caller(request), capture(id, maxNodes, maxDepth, request, valid), maxNodes, maxDepth)
        observations.entries.removeAll { SystemClock.elapsedRealtime() - it.value.created > OBSERVATION_AGE_MS }
        while (observations.size >= 4) observations.remove(observations.keys.first())
        observations[id] = observation
        return observation
    }
    private fun observationJson(observation: Observation): JSONObject {
        val frame = observation.frame
        return JSONObject().put("observation_id", observation.id).put("sampled_at_unix_ms", frame.sampledAt)
            .put("display", frame.display).put("windows", frame.windows).put("active_window_id", frame.activeWindow)
            .put("content_bounds", frame.content?.let(::rect) ?: JSONObject.NULL).put("nodes", frame.nodes)
            .put("truncated", frame.truncated).put("partial", frame.partial).put("unstable", false)
            .put("node_limit", observation.maxNodes).put("depth_limit", observation.maxDepth).put("image", JSONObject.NULL)
    }

    private fun inspect(request: JSONObject, options: JSONObject, valid: () -> Boolean, done: (JSONObject) -> Unit) {
        val observation = observe(request, options, valid)
        val value = observationJson(observation)
        if (!options.optBoolean("screenshot", false)) {
            done(JSONObject().put("ok", true).put("result", value)); return
        }
        screenshot(request, observation, value) { result -> done(JSONObject().put("ok", true).put("result", result)) }
    }

    private fun isGesture(kind: String) = kind == "tap" || kind == "long_press" || kind == "swipe"

    private fun checkTargets(saved: Observation, current: Frame, actions: JSONArray) {
        if (current.signature != saved.frame.signature) throw Failure("stale_observation", "界面或方向已变化，请重新观察。")
        for (index in 0 until actions.length()) {
            val ref = actions.getJSONObject(index).optString("node_ref")
            val window = saved.frame.targets[ref]?.window ?: continue
            if (window in saved.frame.background && !saved.frame.sameWindow(current, window))
                throw Failure("stale_observation", "目标窗口内容已变化。")
        }
    }

    private fun execute(request: JSONObject, valid: () -> Boolean, done: (JSONObject) -> Unit) {
        if (active != null) throw Failure("busy", "另一个系统输入仍在等待回调。")
        val op = request.getJSONObject("operation")
        // The Rust bridge serializes an absent observation as JSON null.
        val observed = if (!op.isNull("observation_id")) {
            val id = op.getString("observation_id")
            val saved = observations[id] ?: throw Failure("stale_observation", "请重新观察当前界面。")
            if (saved.caller != caller(request) || SystemClock.elapsedRealtime() - saved.created > OBSERVATION_AGE_MS)
                throw Failure("stale_observation", "观察已过期或属于其他调用成员。")
            val actions = op.getJSONArray("actions")
            // The first gesture performs this same validation immediately
            // before dispatch. Its capture is authoritative and cannot be
            // reused after the asynchronous callback for another gesture.
            if (!isGesture(actions.getJSONObject(0).getString("kind"))) {
                val current = capture("check", saved.maxNodes, saved.maxDepth, request, valid)
                checkTargets(saved, current, actions)
            }
            saved
        } else null
        val work = Work(request, valid, done, observed, op.optJSONObject("precondition"))
        active = work
        val remaining = (request.getLong("deadline_unix_ms") - System.currentTimeMillis()).coerceIn(1, 30_000)
        val deadline = Runnable {
            if (active === work) {
                work.cancelled.set(true)
                finish(work, if (work.submitted) "unknown" else "not_started", "deadline_exceeded", "未在期限内取得系统结果。")
            }
        }
        work.deadline = deadline
        main.postDelayed(deadline, remaining)
        next(work)
    }

    @Suppress("DEPRECATION")
    private fun preconditions(work: Work) {
        checkRequest(work.request, work.valid)
        if (work.cancelled.get()) throw Failure("session_ended", "后续输入已取消。")
        val now = display()
        work.observed?.let {
            if (now.toString() != it.frame.display.toString()) throw Failure("stale_observation", "显示器或方向已改变。")
            val root = rootInActiveWindow
            val activeId = try { root?.windowId } finally { root?.recycle() }
            if (activeId != it.frame.activeWindow) throw Failure("stale_observation", "活动窗口已改变。")
        }
        work.precondition?.let {
            val root = rootInActiveWindow
            val currentPackage = try { root?.packageName?.toString() } finally { root?.recycle() }
            if (currentPackage != it.getString("current_package") || now.getInt("rotation") != it.getInt("rotation"))
                throw Failure("precondition_failed", "当前应用或方向不符合请求前提。")
        }
    }

    @Suppress("DEPRECATION")
    private fun resolve(target: Target): AccessibilityNodeInfo {
        val available = windows
        var node = try { available.firstOrNull { it.id == target.window }?.root }
            finally { available.forEach { it.recycle() } }
        if (node == null) {
            node = rootInActiveWindow
            if (node?.windowId != target.window) { node?.recycle(); throw Failure("stale_observation", "原窗口已消失。") }
        }
        var selected = node ?: throw Failure("stale_observation", "目标窗口不可访问。")
        try {
            for (index in target.path) {
                val child = selected.getChild(index) ?: throw Failure("stale_observation", "目标元素已变化。")
                selected.recycle()
                selected = child
            }
            if (!selected.refresh() || describe(selected).toString() != target.signature)
                throw Failure("stale_observation", "目标元素已变化，请重新观察。")
            if (!selected.isEnabled || !selected.isVisibleToUser || sensitive(selected))
                throw Failure("action_unavailable", "目标元素当前不允许操作。")
            return selected
        } catch (error: Exception) { selected.recycle(); throw error }
    }

    @Suppress("DEPRECATION")
    private fun next(work: Work) {
        if (active !== work) return
        try {
            if (work.index >= work.actions.length()) {
                val allCompleted = (0 until work.results.length()).all {
                    work.results.getJSONObject(it).getString("state") == "system_completed"
                }
                complete(work, if (allCompleted) "system_completed" else "submitted")
                return
            }
            preconditions(work)
            val action = work.actions.getJSONObject(work.index)
            val kind = action.getString("kind")
            if (isGesture(kind)) { gesture(work, action); return }
            val accepted: Boolean
            if (kind == "navigate") {
                val navigation = when (action.getString("action")) {
                    "back" -> GLOBAL_ACTION_BACK
                    "home" -> GLOBAL_ACTION_HOME
                    "recents" -> GLOBAL_ACTION_RECENTS
                    else -> throw Failure("invalid_action", "不支持的系统导航。")
                }
                checkRequest(work.request, work.valid)
                work.submitted = true
                accepted = performGlobalAction(navigation)
            } else {
                val observed = work.observed ?: throw Failure("stale_observation", "元素动作需要观察引用。")
                val target = observed.frame.targets[action.getString("node_ref")]
                    ?: throw Failure("invalid_node_ref", "元素引用不属于这次观察。")
                val node = resolve(target)
                try {
                    val actionId = when (kind) {
                        "click" -> AccessibilityNodeInfo.ACTION_CLICK
                        "long_click" -> AccessibilityNodeInfo.ACTION_LONG_CLICK
                        "scroll" -> if (action.getString("direction") == "forward")
                            AccessibilityNodeInfo.ACTION_SCROLL_FORWARD else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
                        "set_text" -> AccessibilityNodeInfo.ACTION_SET_TEXT
                        else -> throw Failure("invalid_action", "不支持的元素动作。")
                    }
                    if (node.actionList.none { it.id == actionId }) throw Failure("action_unavailable", "元素没有提供此动作。")
                    val arguments = if (kind == "set_text") Bundle().apply {
                        putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, action.getString("text"))
                    } else null
                    checkRequest(work.request, work.valid)
                    work.submitted = true
                    accepted = node.performAction(actionId, arguments)
                } finally { node.recycle() }
            }
            work.results.put(JSONObject().put("index", work.index).put("kind", kind)
                .put("state", if (accepted) "submitted" else "not_started").put("system_accepted", accepted)
                .put("completion", "not_reported_by_android_api"))
            if (!accepted) { finish(work, "failed", "action_rejected", "Android 未接受该动作。"); return }
            work.index++
            main.post { next(work) }
        } catch (error: Failure) {
            finish(work, if (work.submitted) "cancelled" else "not_started", error.code, error.message ?: error.code)
        } catch (error: Exception) {
            finish(work, if (work.submitted) "unknown" else "not_started", "platform_error", error.message ?: error.javaClass.simpleName)
        }
    }

    private fun gesture(work: Work, action: JSONObject) {
        val kind = action.getString("kind")
        val geometry = display()
        val x = action.getDouble(if (kind == "swipe") "from_x" else "x").toFloat()
        val y = action.getDouble(if (kind == "swipe") "from_y" else "y").toFloat()
        val endX = if (kind == "swipe") action.getDouble("to_x").toFloat() else x
        val endY = if (kind == "swipe") action.getDouble("to_y").toFloat() else y
        fun inScreen(a: Float, b: Float) = a.isFinite() && b.isFinite() && a >= 0 && b >= 0 &&
            a < geometry.getInt("width") && b < geometry.getInt("height")
        if (!inScreen(x, y) || !inScreen(endX, endY)) throw Failure("invalid_coordinate", "坐标超出当前显示器。")
        work.observed?.let { observed ->
            val current = capture("check", observed.maxNodes, observed.maxDepth, work.request) {
                !work.cancelled.get() && work.valid()
            }
            val previous = observed.frame
            if (work.index == 0) checkTargets(observed, current, work.actions)
            else if (current.signature != previous.signature) throw Failure("stale_observation", "坐标输入前界面已经变化。")
            // A straight gesture inside the active window cannot reach an app behind it.
            val inside = previous.windowBounds?.let {
                it.contains(x.toInt(), y.toInt()) && it.contains(endX.toInt(), endY.toInt())
            } == true
            for ((id, window) in previous.background) {
                if (window.behindActive && inside) continue
                val area = window.bounds
                if (maxOf(x, endX) < area.left || minOf(x, endX) >= area.right ||
                    maxOf(y, endY) < area.top || minOf(y, endY) >= area.bottom) continue
                if (!previous.sameWindow(current, id))
                    throw Failure("stale_observation", "手势经过的窗口已变化。")
            }
        }
        val duration = if (kind == "tap") 60L else action.optLong("duration_ms", if (kind == "long_press") 600 else 300)
        if (duration !in 50L..2000L || (kind == "long_press" && duration < 200)) throw Failure("invalid_duration", "手势时长超出范围。")
        val path = Path().apply { moveTo(x, y); if (kind == "swipe") lineTo(endX, endY) }
        val description = GestureDescription.Builder()
            .addStroke(GestureDescription.StrokeDescription(path, 0, duration)).build()
        checkRequest(work.request, work.valid)
        work.gesture = description
        work.submitted = true
        val accepted = dispatchGesture(description, object : GestureResultCallback() {
            override fun onCompleted(gestureDescription: GestureDescription) {
                if (active !== work || work.gesture !== description) return
                work.gestureDeadline?.let(main::removeCallbacks)
                work.gestureDeadline = null
                work.gesture = null
                work.results.put(JSONObject().put("index", work.index).put("kind", kind)
                    .put("state", "system_completed").put("system_accepted", true))
                work.index++
                next(work)
            }
            override fun onCancelled(gestureDescription: GestureDescription) {
                if (active !== work || work.gesture !== description) return
                work.gesture = null
                work.results.put(JSONObject().put("index", work.index).put("kind", kind)
                    .put("state", "cancelled").put("system_accepted", true))
                finish(work, "cancelled", "gesture_cancelled", "Android 已取消手势。")
            }
        }, main)
        if (!accepted) {
            work.gesture = null
            work.results.put(JSONObject().put("index", work.index).put("kind", kind)
                .put("state", "not_started").put("system_accepted", false))
            finish(work, "failed", "gesture_rejected", "Android 未接受手势。")
        } else {
            val deadline = Runnable {
                if (active === work && work.gesture === description) {
                    work.cancelled.set(true)
                    finish(work, "unknown", "gesture_callback_missing", "没有收到系统手势回调；请重新观察实际界面。")
                }
            }
            work.gestureDeadline = deadline
            main.postDelayed(deadline, duration + 2000)
        }
    }

    private fun release(work: Work) {
        active = null
        work.deadline?.let(main::removeCallbacks)
        work.gestureDeadline?.let(main::removeCallbacks)
        work.deadline = null
        work.gestureDeadline = null
    }

    private fun result(work: Work, state: String): JSONObject = JSONObject().put("state", state)
        .put("actions", work.results).put("business_result_verified", false)
        .put("remaining_actions_discarded", work.index < work.actions.length())
    private fun finish(work: Work, state: String, code: String, message: String) {
        if (active !== work) return
        release(work)
        observations.remove(work.observed?.id)
        val known = work.inputState ?: if (work.index >= work.actions.length() && work.results.length() == work.actions.length()) {
            if ((0 until work.results.length()).all { work.results.getJSONObject(it).optString("state") == "system_completed" })
                "system_completed" else "submitted"
        } else null
        val value = result(work, known ?: state).put(if (known == null) "error" else "control_notice",
            JSONObject().put("code", code).put("message", message))
        work.finish(JSONObject().put("ok", true).put("result", value))
    }
    private fun complete(work: Work, state: String) {
        if (active !== work) return
        work.inputState = state
        val value = result(work, state)
        val options = work.request.getJSONObject("operation").optJSONObject("observe_after")
        if (work.cancelled.get() || !work.valid()) {
            release(work)
            value.put("control_ended", true)
            if (options != null) value.put("observation_error", "session_ended")
            work.finish(JSONObject().put("ok", true).put("result", value))
            return
        }
        if (options == null) {
            release(work)
            work.finish(JSONObject().put("ok", true).put("result", value))
            return
        }
        try {
            inspect(work.request, options, { !work.cancelled.get() && work.valid() }) { observed ->
                if (active !== work) return@inspect
                release(work)
                if (observed.optBoolean("ok")) value.put("observation", observed.getJSONObject("result"))
                else value.put("observation_error", observed.opt("error"))
                work.finish(JSONObject().put("ok", true).put("result", value))
            }
        } catch (error: Exception) {
            release(work)
            value.put("observation_error", error.message ?: error.javaClass.simpleName)
            work.finish(JSONObject().put("ok", true).put("result", value))
        }
    }

    @Suppress("DEPRECATION")
    private fun windowBounds(id: Int): Rect? {
        val current = windows
        return try {
            current.firstOrNull { it.id == id }?.let { Rect().also(it::getBoundsInScreen) }
        } finally { current.forEach { it.recycle() } }
    }

    private fun screenshot(request: JSONObject, observation: Observation, value: JSONObject, done: (JSONObject) -> Unit) {
        val frame = observation.frame
        val windowOnly = Build.VERSION.SDK_INT >= 34 && frame.activeWindow >= 0 && frame.windowBounds != null
        val area = if (windowOnly) frame.windowBounds!! else Rect(0, 0,
            frame.display.getInt("width"), frame.display.getInt("height"))
        val completed = AtomicBoolean(false)
        var timeout: Runnable? = null
        val finishImage: (JSONObject?, String?) -> Unit = { image, reason ->
            main.post {
                if (completed.compareAndSet(false, true)) {
                    timeout?.let { main.removeCallbacks(it); screenshotTimeouts.remove(it) }
                    val available = !destroyed && instance === this && ComputerUse.status(this).optBoolean("available")
                    if (!available) {
                        value.put("image", JSONObject.NULL).put("partial", true).put("image_error", "control_unavailable")
                    } else {
                        val root = rootInActiveWindow
                        @Suppress("DEPRECATION")
                        val currentWindow = try { root?.windowId } finally { root?.recycle() }
                        val changed = currentWindow != frame.activeWindow || runCatching {
                            display().toString() != frame.display.toString() ||
                                (windowOnly && windowBounds(frame.activeWindow) != area)
                        }.getOrDefault(true)
                        value.put("unstable", changed || events != frame.eventSequence)
                        if (changed || reason != null) {
                            value.put("image", JSONObject.NULL).put("partial", true)
                                .put("image_error", if (changed) "geometry_changed_during_capture" else reason)
                        } else value.put("image", image ?: JSONObject.NULL)
                    }
                    done(value)
                }
            }
        }
        val remaining = (request.getLong("deadline_unix_ms") - System.currentTimeMillis()).coerceIn(1, 30_000)
        val deadline = Runnable { finishImage(null, "screenshot_timeout") }
        timeout = deadline
        screenshotTimeouts.add(deadline)
        main.postDelayed(deadline, remaining)
        val callback = object : TakeScreenshotCallback {
            override fun onSuccess(result: ScreenshotResult) {
                // Android can deliver this after timeout or service destruction.
                // Always close its buffer, without copying/encoding dead results.
                if (completed.get() || destroyed || System.currentTimeMillis() >= request.getLong("deadline_unix_ms")) {
                    result.hardwareBuffer.close()
                    finishImage(null, "screenshot_timeout")
                    return
                }
                var original: Bitmap? = null
                var scaled: Bitmap? = null
                try {
                    val buffer = result.hardwareBuffer
                    original = try {
                        val hardware = Bitmap.wrapHardwareBuffer(buffer, result.colorSpace)
                            ?: error("无法读取截图像素。")
                        try { hardware.copy(Bitmap.Config.ARGB_8888, false) ?: error("无法复制截图像素。") }
                        finally { hardware.recycle() }
                    } finally { buffer.close() }
                    if (completed.get() || destroyed) return
                    // A floating window can be captured at its unscaled surface size.
                    // Allow uniform downscaling with one pixel of rounding on each axis.
                    val w = original.width.toLong()
                    val h = original.height.toLong()
                    val scaledWindow = windowOnly && !area.isEmpty && w >= area.width() && h >= area.height() &&
                        kotlin.math.abs(w * area.height() - h * area.width()) <= w + h
                    if (!scaledWindow && (original.width != area.width() || original.height != area.height())) {
                        finishImage(null, "screenshot_geometry_mismatch"); return
                    }
                    val scale = minOf(1.0, 1280.0 / maxOf(original.width, original.height))
                    scaled = if (scale < 1.0) Bitmap.createScaledBitmap(original,
                        (original.width * scale).toInt().coerceAtLeast(1),
                        (original.height * scale).toInt().coerceAtLeast(1), true) else original
                    val encoded = ByteArrayOutputStream()
                    var mediaType = "image/png"
                    check(scaled.compress(Bitmap.CompressFormat.PNG, 100, encoded))
                    if (encoded.size() > 1024 * 1024) {
                        encoded.reset()
                        check(scaled.compress(Bitmap.CompressFormat.JPEG, 82, encoded))
                        mediaType = "image/jpeg"
                    }
                    if (encoded.size() > 1024 * 1024) { finishImage(null, "screenshot_size_limit"); return }
                    val bytes = encoded.toByteArray()
                    val transform = JSONArray().put(area.width().toDouble() / scaled.width).put(0)
                        .put(0).put(area.height().toDouble() / scaled.height).put(area.left).put(area.top)
                    val image = JSONObject().put("data", Base64.encodeToString(bytes, Base64.NO_WRAP))
                        .put("encoding", "base64").put("media_type", mediaType).put("size", bytes.size)
                        .put("width", scaled.width).put("height", scaled.height)
                        .put("capture_width", original.width).put("capture_height", original.height)
                        .put("capture_kind", if (windowOnly) "window" else "display")
                        .put("screen_rect", rect(area)).put("image_to_screen", transform)
                        .put("captured_at_uptime_ms", result.timestamp)
                    finishImage(image, null)
                } catch (error: Exception) {
                    finishImage(null, "screenshot_conversion_failed")
                } finally {
                    if (scaled !== original) scaled?.recycle()
                    original?.recycle()
                }
            }
            override fun onFailure(errorCode: Int) {
                val reason = when (errorCode) {
                    ERROR_TAKE_SCREENSHOT_NO_ACCESSIBILITY_ACCESS -> "screenshot_not_granted"
                    ERROR_TAKE_SCREENSHOT_INTERVAL_TIME_SHORT -> "screenshot_interval_too_short"
                    ERROR_TAKE_SCREENSHOT_INVALID_DISPLAY -> "screenshot_invalid_display"
                    5 -> "screenshot_invalid_window"
                    6 -> "screenshot_secure_window"
                    else -> "screenshot_failed"
                }
                finishImage(null, reason)
            }
        }
        try {
            checkAvailable()
            if (windowOnly) takeScreenshotOfWindow(frame.activeWindow, imageCallbacks, callback)
            else takeScreenshot(Display.DEFAULT_DISPLAY, imageCallbacks, callback)
        } catch (error: Exception) { finishImage(null, "screenshot_unavailable") }
    }
}
