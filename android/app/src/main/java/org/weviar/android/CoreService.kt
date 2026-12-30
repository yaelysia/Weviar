package org.weviar.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.os.Binder
import android.os.BatteryManager
import android.os.Build
import android.os.CancellationSignal
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import org.json.JSONObject
import org.weviar.core.NativeCore
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/** One node owner: bound while the page is open, started+foreground on explicit opt-in. */
class CoreService : Service() {
    companion object {
        const val CHANNEL = "weviar.connection"
        private const val PREFERENCES = "node-runtime"
        private const val NOTIFICATION = 1001
        private const val ENABLE = "org.weviar.android.ENABLE_CONTINUOUS"
        private const val STOP = "org.weviar.android.STOP_CONNECTION"
        private const val STOP_CONTROL = "org.weviar.android.STOP_CONTROL"
        private const val CONSOLE_THREADS = 3
        // Service generations must finish releasing the prior core before opening another.
        private val coreWorker = Executors.newSingleThreadExecutor { Thread(it, "weviar-core") }
        @Volatile internal var instance: CoreService? = null
            private set

        fun enableContinuous(context: Context) {
            check(instance?.stopRequested?.get() != true) { "连接正在停止，请稍后再开启。" }
            context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).edit().putBoolean("continuous", true).apply()
            context.startForegroundService(Intent(context, CoreService::class.java).setAction(ENABLE))
        }

        /** Only restore the explicitly opted-in foreground connection. */
        fun restoreContinuous(context: Context) {
            if (instance?.foreground != true && instance?.stopRequested?.get() != true &&
                context.getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE).getBoolean("continuous", false)) {
                enableContinuous(context)
            }
        }

        internal fun copyExecutor(candidates: List<JSONObject>, describe: (JSONObject) -> JSONObject): JSONObject {
            for (candidate in candidates) {
                val response = describe(candidate).optJSONObject("response") ?: error("执行端能力响应不完整。")
                if (response.optString("status") == "ok") {
                    check(response.optJSONObject("result")?.optString("id") == "storage.copy") { "执行端返回了不同能力。" }
                    return candidate
                }
                val failure = response.optJSONObject("error")
                if (failure?.optString("code") != "unsupported_capability") {
                    error(failure?.optString("message") ?: "无法确认所选执行端的复制能力。")
                }
            }
            error("来源和目标都未提供复制执行能力，请选择一个桌面成员作为来源或目标。")
        }
    }

    inner class LocalBinder : Binder() { val service get() = this@CoreService }
    private val main = Handler(Looper.getMainLooper())
    private val worker = coreWorker
    private val networkWorker = Executors.newSingleThreadExecutor { Thread(it, "weviar-network") }
    private val assistantWorker = Executors.newSingleThreadExecutor { Thread(it, "weviar-assistant") }
    private val consoleWorkers = Executors.newFixedThreadPool(CONSOLE_THREADS) { Thread(it, "weviar-console") }
    private val closed = AtomicBoolean(false)
    private var sampling = false
    private var samplePending = false
    private val stopRequested = AtomicBoolean(false)
    private val preferences by lazy { getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE) }
    private lateinit var network: NetworkMonitor
    private val listeners = mutableSetOf<(JSONObject) -> Unit>()
    @Volatile private var core: NativeCore? = null // Owned by worker; network notifications only borrow it.
    private val controlBorrow = Any()
    @Volatile private var lastComputerUse = JSONObject()
    @Volatile private var visible = false
    private val controlListeners = mutableSetOf<(JSONObject) -> Unit>()
    @Volatile private var foreground = false
    @Volatile private var continuous = false
    @Volatile private var phase = "starting"
    @Volatile private var busy: String? = null
    @Volatile private var lastError: String? = null
    @Volatile private var lastCore = JSONObject()
    @Volatile private var lastPlatform = JSONObject()
    @Volatile private var lastNetworkCheck = JSONObject()
    private var lastNotificationText = ""
    private val store by lazy { StorageStore.get(this) }
    private val receiver by lazy {
        AttachmentReceiver(store, java.io.File(noBackupFilesDir, "storage")) {
            if (closed.get() || stopRequested.get()) null else core
        }
    }
    @Volatile private var lastStorage = JSONObject()
    private var lastAuthorization = ""
    @Volatile private var lastStorageRevision = -1L

    // Timed checks only while the user can see admission or control progress.
    private val liveCheck = Runnable {
        if (visible && !closed.get() && !stopRequested.get() && phase == "running") {
            worker.execute {
                try {
                    val current = core ?: return@execute
                    if (!visible || closed.get() || stopRequested.get()) return@execute
                    if (lastCore.optJSONObject("admission")?.optString("state") == "pending") {
                        lastCore = JSONObject(current.status())
                    }
                    if (lastComputerUse.optJSONObject("availability")?.optBoolean("available") == true) {
                        lastComputerUse = JSONObject().put("availability", ComputerUse.status(this))
                            .put("session", JSONObject(current.nativeAndroidControlStatus()))
                    }
                } catch (error: Exception) {
                    lastError = error.message ?: error.javaClass.simpleName
                } finally { main.post { publish() } }
            }
        }
    }
    private fun scheduleLiveCheck() {
        main.removeCallbacks(liveCheck)
        if (!visible || closed.get() || phase != "running" || stopRequested.get()) return
        val waiting = lastCore.optJSONObject("admission")?.optString("state") == "pending"
        val sharing = controlListeners.isNotEmpty() &&
            lastComputerUse.optJSONObject("availability")?.optBoolean("available") == true
        if ((waiting || sharing) && getSystemService(PowerManager::class.java).isInteractive) {
            main.postDelayed(liveCheck, 5_000L)
        }
    }

    private val storageUpdate = Runnable {
        if (visible && !closed.get() && store.revision != lastStorageRevision) sample()
    }
    internal fun storageChanged() {
        if (visible && !closed.get() && !main.hasCallbacks(storageUpdate)) main.postDelayed(storageUpdate, 250)
    }

    // Some OEMs freeze networking in standby without switching the default
    // network. Re-evaluate routes once on return, even if the IP is unchanged.
    private var screenOffSince: Long? = null
    private var lastRouteCheck = -60000L
    private val systemState = object : BroadcastReceiver() {
        private var battery: List<Any>? = null
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_BATTERY_CHANGED -> {
                    // Ignore temperature, voltage and current fluctuations not published by Weviar.
                    val next = listOf(intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1),
                        intent.getIntExtra(BatteryManager.EXTRA_SCALE, -1),
                        intent.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN),
                        intent.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true))
                    if (next == battery) return
                    battery = next
                }
                Intent.ACTION_SCREEN_ON, Intent.ACTION_USER_PRESENT, PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED -> {
                    val now = android.os.SystemClock.elapsedRealtime()
                    val power = getSystemService(PowerManager::class.java)
                    val woke = power.isInteractive && screenOffSince?.let { now - it >= 60000 } == true
                    val idleExit = intent.action == PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED && !power.isDeviceIdleMode
                    if (power.isInteractive) screenOffSince = null
                    if ((woke || idleExit) && now - lastRouteCheck >= 30000 && phase == "running")
                        notifyNetworkChange()
                }
                Intent.ACTION_SCREEN_OFF -> {
                    screenOffSince = android.os.SystemClock.elapsedRealtime()
                    main.removeCallbacks(liveCheck)
                    ComputerUse.changed() // Invalidates input and requests the screen update.
                    return
                }
            }
            sample()
        }
    }

    override fun onCreate() {
        super.onCreate()
        instance = this
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "织域持续连接", NotificationManager.IMPORTANCE_LOW)
                .apply { description = "显示节点连接状态，并提供停止连接入口。" },
        )
        network = NetworkMonitor(this, main) { routeChanged ->
            if (routeChanged) notifyNetworkChange()
            sample()
        }
        try { network.start() } catch (error: Exception) { lastError = error.message }
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_BATTERY_CHANGED)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED)
            addAction(Intent.ACTION_USER_PRESENT)
        }
        if (Build.VERSION.SDK_INT >= 33) registerReceiver(systemState, filter, Context.RECEIVER_NOT_EXPORTED)
        else registerReceiver(systemState, filter)
    }

    override fun onBind(intent: Intent): IBinder {
        visible = true
        // A share intent or a restored secondary page can bypass MainActivity.
        runCatching { restoreContinuous(this) }.onFailure { lastError = "持续连接暂未恢复，请在设备页重试。" }
        submit(JSONObject().put("op", "start")) {}
        return LocalBinder()
    }
    override fun onRebind(intent: Intent) { visible = true; scheduleLiveCheck(); sample(); super.onRebind(intent) }
    override fun onUnbind(intent: Intent): Boolean { visible = false; scheduleLiveCheck(); return true }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP_CONTROL) {
            ComputerUse.stopLocally(this)
            if (!foreground) stopSelf(startId)
            return if (foreground) START_STICKY else START_NOT_STICKY
        }
        if (intent?.action == STOP) {
            submit(JSONObject().put("op", "stop")) {}
            return START_NOT_STICKY
        }
        if ((intent?.action == ENABLE || intent == null) && preferences.getBoolean("continuous", false) && !stopRequested.get()) {
            try {
                // Promote before doing any potentially blocking Rust work.
                lastNotificationText = ""
                startForeground(NOTIFICATION, notification("正在连接设备…"), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
                foreground = true
                continuous = true
                preferences.edit().putBoolean("continuous", true).apply()
                submit(JSONObject().put("op", "start")) {}
                publish()
                return START_STICKY
            } catch (error: Exception) {
                continuous = false
                // A transient foreground-start restriction must not erase consent.
                lastError = error.message ?: error.javaClass.simpleName
                phase = "error"
                publish()
            }
        }
        stopSelf(startId)
        return START_NOT_STICKY
    }

    private fun open(): NativeCore = core ?: run {
        val name = preferences.getString("name", null) ?: "织域 · ${Build.MODEL}".also {
            preferences.edit().putString("name", it).apply()
        }
        val created = NativeCore(File(noBackupFilesDir, "native-node").absolutePath, name)
        try {
            store.setOwner(JSONObject(created.status()).getJSONObject("profile"))
            created.nativeSetStorage(NativeStorageBridge(store, receiver))
            created.nativeSetAndroidControl(NativeAndroidControlBridge(this))
            created.nativeSetAssistant(NativeAssistantBridge(this))
            lastAuthorization = store.authorizationFingerprint()
            lastStorageRevision = store.revision
            lastStorage = store.localStatus()
            core = created
            created
        } catch (error: Exception) { created.destroy(); throw error }
    }

    private fun start(options: JSONObject?): JSONObject {
        val selected = options ?: JSONObject(preferences.getString("connection_options", "{}") ?: "{}")
        val result = JSONObject(open().start(selected.toString()))
        preferences.edit().putString("connection_options", selected.toString()).apply()
        if (!stopRequested.get()) phase = "running"
        return result
    }

    /** Returns after every call already queued on this executor has let go of the core. */
    private fun drain(executor: ExecutorService, threads: Int = 1) {
        // Holding all threads at once proves that none is still in an earlier call.
        val gate = CountDownLatch(threads)
        val pending = try {
            List(threads) { executor.submit { gate.countDown(); gate.await() } }
        } catch (_: RejectedExecutionException) { null }
        var interrupted = false
        try {
            while (true) {
                try {
                    if (pending != null) pending.forEach { it.get() }
                    else if (!executor.awaitTermination(Long.MAX_VALUE, TimeUnit.NANOSECONDS)) continue
                    return
                } catch (_: InterruptedException) { interrupted = true }
            }
        } finally {
            if (interrupted) Thread.currentThread().interrupt()
        }
    }

    /** Assistant UI borrows the core on its own lane, never the shared storage worker. */
    internal fun assistantCall(
        target: JSONObject, operation: JSONObject, requestId: String, timeoutMs: Long,
        done: (JSONObject) -> Unit,
    ) = borrowCall(assistantWorker, target, JSONObject().put("method", "assistant").put("operation", operation),
        requestId, timeoutMs, done)

    /** Console pages run catalogue operations on the chosen computer. Slow reads do not hold up a click. */
    internal fun consoleCall(target: JSONObject, id: String, arguments: JSONObject, timeoutMs: Long, done: (JSONObject) -> Unit) =
        borrowCall(consoleWorkers, target, JSONObject().put("method", "capabilities.call").put("id", id).put("arguments", arguments),
            java.util.UUID.randomUUID().toString().replace("-", ""), timeoutMs, done)

    val nodeReady: Boolean get() = core != null && !closed.get() && !stopRequested.get()

    private fun borrowCall(
        executor: ExecutorService, target: JSONObject, operation: JSONObject, requestId: String, timeoutMs: Long,
        done: (JSONObject) -> Unit,
    ) {
        val current = core
        if (closed.get() || stopRequested.get() || current == null) {
            val reply = callFailure("connection_closed", "节点尚未启动或正在停止。")
            main.post { done(reply) }
            return
        }
        try {
            executor.execute {
                if (closed.get() || stopRequested.get() || core !== current) {
                    val reply = callFailure("connection_closed", "连接已变化，请重试。")
                    main.post { if (executor === consoleWorkers || !closed.get()) done(reply) }
                    return@execute
                }
                val reply = try {
                    // Waiting for a free thread is not part of the time given to the computer.
                    val request = JSONObject().put("protocol", 1).put("request_id", requestId)
                        .put("deadline_unix_ms", System.currentTimeMillis() + timeoutMs.coerceIn(1000L, 30_000L))
                        .put("operation", operation)
                    JSONObject(current.call(target.toString(), request.toString()))
                } catch (error: Exception) {
                    callFailure("internal", error.message ?: error.javaClass.simpleName, "unknown")
                }
                main.post { if (executor === consoleWorkers || !closed.get()) done(reply) }
            }
        } catch (_: RejectedExecutionException) {
            val reply = callFailure("connection_closed", "连接正在停止。")
            main.post { done(reply) }
        }
    }

    private fun callFailure(code: String, message: String, execution: String = "not_started"): JSONObject =
        JSONObject().put("response", JSONObject().put("status", "error")
            .put("error", JSONObject().put("code", code).put("message", message).put("execution", execution)))

    private fun release(): JSONObject {
        val current = core ?: return JSONObject(lastCore.toString()).put("running", false)
        // Stop/closed already refuse new borrowers. Detach the borrowed handle
        // first, then stop the node so in-flight calls fail instead of waiting
        // out their full deadline while the service sits in "stopping".
        synchronized(controlBorrow) { if (core === current) core = null }
        var stopError: Exception? = null
        var stopped: JSONObject? = null
        try {
            current.stop()
            stopped = JSONObject(current.status())
        } catch (error: Exception) {
            stopError = error
        }
        try {
            drain(assistantWorker)
            drain(consoleWorkers, CONSOLE_THREADS)
        } finally {
            try {
                drain(networkWorker)
            } finally {
                try {
                    receiver.drain()
                } finally {
                    try {
                        synchronized(updateBorrow) { current.destroy() }
                    } finally {
                        stopError?.let { throw it }
                    }
                }
            }
        }
        return stopped ?: JSONObject(lastCore.toString()).put("running", false)
    }

    private fun updateSample(networkSnapshot: JSONObject, refreshResources: Boolean = false) {
        val resources = lastPlatform.optJSONObject("resources")?.takeUnless { refreshResources }
            ?: PlatformStatus.resources(this)
        lastPlatform = PlatformStatus.sample(this, networkSnapshot, resources)
        val authorization = store.authorizationFingerprint()
        val authorizationChanged = authorization != lastAuthorization
        if (authorizationChanged) {
            core?.nativeStorageChanged()
            lastAuthorization = authorization
        }
        // A network or screen change does not invalidate the storage snapshot.
        // Read the revision first so a concurrent save cannot be missed.
        val storageRevision = store.revision
        if (authorizationChanged || storageRevision != lastStorageRevision) {
            lastStorage = store.localStatus()
            lastStorageRevision = storageRevision
        }
        val computerUse = JSONObject().put("availability", ComputerUse.status(this))
        core?.let {
            computerUse.put("session", JSONObject(it.nativeAndroidControlStatus()))
            it.nativeUpdatePlatformStatus(lastPlatform.toString())
            lastCore = JSONObject(it.status())
        }
        lastComputerUse = computerUse
    }

    private fun notifyNetworkChange() {
        if (!network.canCheckRoute()) return
        val current = core ?: return
        lastRouteCheck = android.os.SystemClock.elapsedRealtime()
        if (closed.get() || stopRequested.get()) return
        try {
            networkWorker.execute {
                if (closed.get() || stopRequested.get() || core !== current) return@execute
                try {
                    // Generated UniFFI callWithHandle keeps the Rust object alive for
                    // this call, including a concurrent destroy(). No second core exists.
                    val result = JSONObject(current.nativeNetworkChanged())
                    if (core === current && !closed.get()) lastNetworkCheck = result
                } catch (error: Exception) {
                    if (core === current && !closed.get() && !stopRequested.get()) {
                        lastError = error.message ?: error.javaClass.simpleName
                    }
                } finally { main.post { publish() } }
            }
        } catch (_: RejectedExecutionException) { /* Service is already closing. */ }
    }

    private fun sample() {
        if (closed.get()) return
        if (Looper.myLooper() != main.looper) { main.post { sample() }; return }
        if (sampling) { samplePending = true; return }
        sampling = true
        val observed = network.snapshot()
        try {
            worker.execute {
                try {
                    if (!closed.get()) {
                        updateSample(observed)
                    }
                } catch (error: Exception) { lastError = error.message ?: error.javaClass.simpleName }
                finally {
                    main.post {
                        sampling = false
                        publish()
                        if (samplePending) { samplePending = false; sample() }
                    }
                }
            }
        } catch (_: RejectedExecutionException) { sampling = false }
    }


    private fun member(): JSONObject {
        val profile = JSONObject(open().status()).getJSONObject("profile")
        return JSONObject().put("endpoint", profile.getString("endpoint")).put("member", profile.getString("member"))
            .put("incarnation", profile.getString("incarnation"))
    }

    private fun rpc(target: JSONObject, operation: JSONObject, requestId: String = java.util.UUID.randomUUID().toString().replace("-", "")): JSONObject {
        val request = JSONObject().put("protocol", 1).put("request_id", requestId)
            .put("deadline_unix_ms", System.currentTimeMillis() + 30_000).put("operation", operation)
        return JSONObject((core ?: error("node_not_started")).call(target.toString(), request.toString()))
    }

    internal fun androidRelease(member: JSONObject, download: Boolean, alpha: String?): JSONObject {
        val op = JSONObject().put("method", "storage.android_release").put("download", download)
        if (alpha != null) op.put("alpha", alpha)
        val reply = rpc(JSONObject().put("member", member), JSONObject().put("method","storage")
            .put("operation",op)).getJSONObject("response")
        check(reply.getString("status") == "ok")
        return reply.getJSONObject("result")
    }

    private val updateBorrow = Any()
    internal fun receiveUpdate(sender: String, ref: JSONObject, stream: java.io.FileOutputStream, size: Long) {
        synchronized(updateBorrow) {
            val node = requireNotNull(core)
            check(!closed.get() && !stopRequested.get())
            val id = java.util.UUID.randomUUID().toString().replace("-", "")
            val fd = android.os.ParcelFileDescriptor.dup(stream.fd).detachFd()
            val count = node.nativeReceiveAttachment(sender, ref.toString(), id,
                org.weviar.core.NativeFd(fd, 0uL, size.toULong()))
            check(count.toLong() == size)
        }
    }

    private fun storageQuery(request: JSONObject): JSONObject {
        val operation = request.getJSONObject("operation")
        val target = request.optJSONObject("target")
        return if (target == null) store.control(JSONObject().put("caller", member())
            .put("request_id", java.util.UUID.randomUUID().toString().replace("-", "")).put("operation", operation))
        else rpc(target, JSONObject().put("method", if (operation.getString("method").startsWith("content.")) "content" else "storage").put("operation", operation))
    }

    // A cloud provider can block even while being cancelled. Give each
    // connection generation its own queue, separate from core lifecycle work.
    private class ImportQueue {
        val worker = Executors.newSingleThreadExecutor { Thread(it, "weviar-share") }
        @Volatile var active: CancellationSignal? = null
        fun cancel() {
            worker.shutdown()
            active?.let { signal ->
                Thread({ signal.cancel() }, "weviar-share-cancel").start()
            }
        }
    }

    @Volatile private var imports = ImportQueue()

    private fun submitImport(request: JSONObject, done: (JSONObject) -> Unit) {
        val queue = imports
        val signal = CancellationSignal()
        fun cancelled() = closed.get() || stopRequested.get() || imports !== queue || instance !== this
        try {
            queue.worker.execute {
                queue.active = signal
                try {
                    check(!cancelled()) { "分享导入已取消。" }
                    val (row, fresh) = importShare(request, signal, ::cancelled)
                    val target = request.optJSONObject("target")
                    if (fresh && target != null && !cancelled()) {
                        // Queue only the RPC on the service worker. An older
                        // generation may retain a draft, but can never send it.
                        enqueue(JSONObject().put("op", "content_send").put("target", target)
                            .put("request_id", row.getString("request_id")), done, queue)
                    } else main.post { done(JSONObject().put("ok", true).put("result", row)) }
                } catch (error: Exception) {
                    main.post { done(failure(if (cancelled()) "分享导入已取消。" else error.message ?: "分享导入失败。")) }
                } finally { queue.active = null }
            }
        } catch (_: RejectedExecutionException) { done(failure("分享导入已取消。")) }
    }

    private fun importShare(request: JSONObject, signal: CancellationSignal,
        cancelled: () -> Boolean): Pair<JSONObject, Boolean> {
        val importId = request.optString("request_id", java.util.UUID.randomUUID().toString().replace("-", ""))
        val text = request.optString("text")
        val uris = request.optJSONArray("uris") ?: org.json.JSONArray()
        val link = uris.length() == 0 && !request.optBoolean("plain_text") && ExchangePolicy.isWebLink(text.trim())
        ExchangePolicy.inputError(text, uris.length(), link)?.let { error(it) }
        store.beginShareImport(importId)?.let { return it to false }
        try {
            val parts = (0 until uris.length()).map { index ->
                check(!cancelled()) { "分享导入已取消。" }
                val uri = android.net.Uri.parse(uris.getString(index))
                require(uri.scheme == "content") { "只接受系统分享的内容 URI。" }
                val name = contentResolver.query(uri, arrayOf(android.provider.OpenableColumns.DISPLAY_NAME),
                    null, null, null, signal)?.use {
                    if (it.moveToFirst() && !it.isNull(0)) it.getString(0) else null
                }
                store.stageShare(importId, uri, name, request.optString("mime_type", "").ifEmpty { null }, signal, cancelled)
            }
            val item = if (link) JSONObject().put("kind", "link").put("url", text.trim())
                else JSONObject().put("kind", "text").put("text", text)
            return store.enqueueShare(item, parts, importId, cancelled) to true
        } finally {
            store.endShareImport(importId)
            for (index in 0 until uris.length()) ExchangeProvider.clearCapture(this, android.net.Uri.parse(uris.optString(index)))
        }
    }

    private fun sendContent(id: String, target: JSONObject): JSONObject {
        if (closed.get() || stopRequested.get() || core == null) return store.outboxRecord(id)
        val record = store.prepareSend(id, target)
        val response = try {
            JSONObject(requireNotNull(core).call(record.getJSONObject("executor").toString(), record.getJSONObject("request").toString()))
        } catch (_: Exception) { null }
        return store.completeSend(id, response)
    }

    // A slow receipt should not block user input, stop, or other service commands.
    private val receipts = Executors.newSingleThreadExecutor { Thread(it, "weviar-receipts") }
    internal fun refreshMessageReceipt(id: String, done: () -> Unit) {
        try {
            receipts.execute {
                try {
                    if (visible && !closed.get() && !stopRequested.get()) {
                        contentReceipt(JSONObject().put("request_id", id))
                    }
                } catch (_: Exception) {
                    // Keep the original ID and state. A failed read is not a resend.
                } finally { main.post { done() } }
            }
        } catch (_: RejectedExecutionException) { done() }
    }

    private fun contentReceipt(request: JSONObject): JSONObject {
        val id = request.getString("request_id")
        val record = store.outboxRecord(id)
        val target = record.optJSONObject("executor") ?: error("该内容尚未提交。")
        val response = rpc(target, JSONObject().put("method", "content").put("operation",
            JSONObject().put("method", "content.receipt").put("item_id", id)))
        return store.completeReceiptQuery(id, response)
    }

    private fun submitCopy(request: JSONObject): JSONObject {
        val body = JSONObject(request.getJSONObject("request").toString())
        val candidates = request.optJSONArray("execution_candidates")
        val target = if (candidates == null) request.getJSONObject("target") else copyExecutor(
            (0 until candidates.length()).map { candidates.getJSONObject(it) },
        ) { candidate -> rpc(candidate, JSONObject().put("method", "capabilities.describe").put("id", "storage.copy")) }
        if (candidates != null) {
            val endpoint = target.getJSONObject("member").getString("endpoint")
            for (side in listOf("source", "destination")) {
                val location = body.getJSONObject(side)
                val owner = location.getJSONObject("object").getJSONObject("owner").getString("endpoint")
                location.put("source", if (owner == endpoint) "local" else "peer/$owner")
            }
        }
        check(!closed.get() && !stopRequested.get()) { "连接正在停止，复制尚未提交。" }
        val record = store.prepareCopy(target, body)
        val id = record.getString("request_id")
        return try {
            val response = rpc(record.getJSONObject("executor"), JSONObject().put("method", "storage").put("operation",
                JSONObject().put("method", "storage.copy").put("request", body)), id)
            store.completeCopy(id, response)
        } catch (error: Exception) { store.completeCopy(id, null); throw error }
    }

    private fun taskAction(request: JSONObject, action: String): JSONObject {
        val id = request.getString("request_id")
        val record = store.taskRecord(id)
        // Native copy IDs are the original 32-hex request IDs, including a lost acceptance response.
        val response = rpc(record.getJSONObject("executor"), JSONObject().put("method", "storage").put("operation",
            JSONObject().put("method", "storage.task.$action").put("id", id)))
        return store.updateTask(id, response)
    }


    /** Local takeover must not wait behind a network request on the service worker. */
    internal fun computerUseChanged() {
        if (closed.get()) return
        synchronized(controlBorrow) {
            if (!closed.get()) core?.nativeAndroidControlChanged()
        }
        sample()
    }

    internal fun submit(request: JSONObject, done: (JSONObject) -> Unit) = enqueue(request, done, null)

    private fun enqueue(request: JSONObject, done: (JSONObject) -> Unit, source: ImportQueue?) {
        if (closed.get()) { done(failure("service_stopped")); return }
        val operation = request.optString("op")
        if (operation == "stop") {
            if (!stopRequested.compareAndSet(false, true)) {
                done(JSONObject().put("ok", true).put("result", JSONObject().put("accepted", true).put("phase", "stopping")))
                return
            }
            ComputerUse.changed()
            imports.cancel()
            // Persist the user's stop before waiting for an already running bounded call.
            continuous = false
            preferences.edit().putBoolean("continuous", false).apply()
            phase = "stopping"
            main.post { publish() }
        } else if (stopRequested.get() && operation != "status") {
            done(failure("连接正在停止，请完成后再操作。"))
            return
        }
        if (operation == "content_import") return submitImport(request, done)
        if (request.optString("op") == "persistent") {
            main.post {
                try {
                    if (request.optBoolean("enabled", true)) {
                        enableContinuous(this)
                        done(JSONObject().put("ok", true).put("result", JSONObject().put("accepted", true)))
                    } else submit(JSONObject().put("op", "stop"), done)
                } catch (error: Exception) { done(failure(error.message ?: error.javaClass.simpleName)) }
            }
            return
        }
        // NetworkCallback and UI state are main-thread confined; copy before queueing.
        main.post {
            if (closed.get()) { done(failure("service_stopped")); return@post }
            if (operation == "network_changed" && !network.canCheckRoute()) {
                done(failure("网络暂不可用，恢复后会自动重检。"))
                return@post
            }
            val observed = network.snapshot()
            try {
                worker.execute {
                    if (closed.get()) { done(failure("service_stopped")); return@execute }
                    if (source != null && imports !== source) {
                        main.post { done(failure("连接已停止，消息已保留在待发送中。")) }
                        return@execute
                    }
                    if (stopRequested.get() && operation != "stop" && operation != "status") {
                        done(failure("连接正在停止，请完成后再操作。")); return@execute
                    }
                    busy = request.optString("op")
                    main.post { publish() }
                    val response = try {
                        val result = when (request.getString("op")) {

                            "computer_status" -> JSONObject().put("availability", ComputerUse.status(this))
                                .put("session", core?.let { JSONObject(it.nativeAndroidControlStatus()) } ?: JSONObject().put("active", false))
                            "computer_enabled" -> ComputerUse.setEnabled(this, request.getBoolean("enabled")).let { ComputerUse.status(this) }
                            "computer_stop" -> ComputerUse.stopLocally(this).let { ComputerUse.status(this) }
                            "storage_status" -> store.localStatus()
                            "history_older" -> store.olderHistory(request.optBoolean("messages"), request.optBoolean("latest"))
                            "storage_query" -> storageQuery(request)
                            "storage_grant" -> store.grant(android.net.Uri.parse(request.getString("uri")), request.getInt("flags"))
                                .also { open().nativeStorageChanged() }
                            "storage_revoke" -> store.revokeSystemGrant(request.getString("root"))
                                .also { open().nativeStorageChanged() }
                            "storage_enabled" -> store.setEnabled(request.getString("root"), request.getBoolean("enabled"))
                                .also { open().nativeStorageChanged() }
                            "content_fetch" -> {
                                receiver.start(request.getString("item_id"))
                                JSONObject()
                            }
                            "content_send" -> sendContent(request.getString("request_id"), request.getJSONObject("target"))
                            "content_receipt" -> contentReceipt(request)
                            "copy_submit" -> submitCopy(request)
                            "copy_query" -> taskAction(request, "get")
                            "copy_cancel" -> taskAction(request, "cancel")
                            "copy_resume" -> taskAction(request, "resume")
                            "start" -> start(request.optJSONObject("options"))
                            "status" -> lastCore // updateSample refreshes it before the reply snapshot.
                            "request_join" -> JSONObject(open().nativeRequestJoin())
                            "cancel_join_request" -> JSONObject(open().nativeCancelJoinRequest())
                            "refresh_membership" -> JSONObject(open().nativeRefreshMembership())
                            "install_roster" -> JSONObject(open().installRoster(request.getJSONObject("proof").toString()))
                            "call" -> JSONObject((core ?: error("node_not_started")).call(
                                request.getJSONObject("target").toString(), request.getJSONObject("request").toString(),
                            ))
                            "network_changed" -> JSONObject(open().nativeNetworkChanged()).also { lastNetworkCheck = it }
                            "stop" -> {
                                phase = "stopping"
                                try { release().also { lastCore = it } }
                                finally {
                                    lastCore = JSONObject(lastCore.toString()).put("running", false)
                                    main.post {
                                        if (closed.get()) return@post
                                        foreground = false
                                        stopForeground(STOP_FOREGROUND_REMOVE)
                                        stopSelf()
                                        phase = "stopped"
                                        imports = ImportQueue()
                                        stopRequested.set(false)
                                        publish()
                                    }
                                }
                            }
                            else -> error("unknown_operation")
                        }
                        updateSample(observed, operation == "status" && request.optBoolean("refresh_resources"))
                        lastError = null
                        JSONObject().put("ok", true).put("result", result)
                    } catch (error: Exception) {
                        lastError = error.message ?: error.javaClass.simpleName
                        if (request.optString("op") == "start" && !stopRequested.get()) phase = "error"
                        failure(lastError ?: "operation_failed")
                    }
                    busy = null
                    main.post {
                        publish()
                        if (response.optBoolean("ok") && request.optString("op") in setOf("start", "status", "stop")) {
                            response.put("result", snapshot())
                        }
                        done(response)
                    }
                }
            } catch (_: RejectedExecutionException) { done(failure("service_stopped")) }
        }
    }

    internal fun snapshot(): JSONObject = JSONObject(lastCore.toString())
        .put("android_runtime", JSONObject().put("phase", if (stopRequested.get()) "stopping" else phase).put("continuous_requested", continuous)
            .put("foreground", foreground).put("busy", busy ?: JSONObject.NULL)
            .put("last_error", lastError ?: JSONObject.NULL).put("network_check", lastNetworkCheck))
        .put("permissions", PlatformStatus.permissions(this)).put("platform_status", lastPlatform).put("storage", lastStorage)
        .put("computer_use", lastComputerUse)

    // Read-only UI snapshots. Nested storage objects are replaced on revision changes.
    internal fun observe(listener: (JSONObject) -> Unit, watchControl: Boolean = false) {
        listeners.add(listener)
        if (watchControl) controlListeners.add(listener)
        listener(snapshot())
        scheduleLiveCheck()
    }
    internal fun removeObserver(listener: (JSONObject) -> Unit) {
        listeners.remove(listener)
        if (controlListeners.remove(listener)) scheduleLiveCheck()
    }

    private fun publish() {
        if (closed.get()) return
        scheduleLiveCheck()
        if (listeners.isNotEmpty()) {
            val state = snapshot()
            listeners.toList().forEach { it(state) }
        }
        if (foreground) {
            val networkState = lastPlatform.optJSONObject("network")
            val text = when {
                phase == "error" -> "连接需要处理，打开织域查看。"
                networkState?.optBoolean("blocked") == true -> "系统已限制联网，请检查后台网络权限。"
                networkState?.optBoolean("suspended") == true -> "网络已暂停，恢复后自动重新连接。"
                networkState?.optBoolean("available") == false -> "等待网络，成员身份已保留。"
                lastCore.optJSONObject("admission")?.optString("state") == "conflicted" -> "本机身份冲突，请在其他成员设备解决后刷新。"
                lastCore.optJSONObject("admission")?.optString("state") == "retired" -> "本机已退役，业务访问已停止。"
                lastCore.optString("membership") == "active" -> "节点运行中，可接收已授权成员的请求。"
                lastCore.optJSONObject("admission")?.optString("state") == "pending" -> "等待现有成员接纳入域。"
                else -> "节点运行中，尚未加入织域。"
            }
            if (text != lastNotificationText) {
                val manager = getSystemService(NotificationManager::class.java)
                if (manager.areNotificationsEnabled()) {
                    manager.notify(NOTIFICATION, notification(text))
                    lastNotificationText = text
                }
            }
        }
    }

    private fun notification(text: String): Notification {
        val content = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val stop = PendingIntent.getService(this, 1, Intent(this, CoreService::class.java).setAction(STOP), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val stopControl = PendingIntent.getService(this, 2, Intent(this, CoreService::class.java).setAction(STOP_CONTROL), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL).setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("织域持续连接").setContentText(text).setContentIntent(content).setOngoing(true)
            .addAction(Notification.Action.Builder(null, "停止手机控制", stopControl).build())
            .addAction(Notification.Action.Builder(null, "停止连接", stop).build()).build()
    }

    private fun failure(message: String) = JSONObject().put("ok", false).put("error", "operation_failed").put("message", message)

    override fun onDestroy() {
        ComputerUse.changed()
        if (instance === this) instance = null
        closed.set(true)
        imports.cancel()
        receipts.shutdown()
        main.removeCallbacks(liveCheck)
        main.removeCallbacks(storageUpdate)
        runCatching { network.close() }
        runCatching { unregisterReceiver(systemState) }
        listeners.clear()
        controlListeners.clear()
        worker.execute { try { release() } finally { networkWorker.shutdown(); assistantWorker.shutdown(); consoleWorkers.shutdown() } }
        super.onDestroy()
    }
}
