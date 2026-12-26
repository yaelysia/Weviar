package org.weviar.android

import android.content.Context
import android.content.pm.PackageManager
import android.os.Handler
import android.os.Looper
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.Executors

internal data class UpdateStatus(val text: String, val busy: Boolean = false, val ready: Boolean = false, val stopping: Boolean = false)

/** A user-initiated update. No periodic network work and no unattended install. */
internal object AndroidUpdater {
    private const val repo = "yaelysia/Weviar"
    private const val maxBytes = 100L * 1024 * 1024
    private val worker = Executors.newSingleThreadExecutor { Thread(it, "weviar-updates") }
    private val main = Handler(Looper.getMainLooper())
    private var state = UpdateStatus("检查正式版，下载完成后由系统确认安装。")
    private var observer: ((UpdateStatus) -> Unit)? = null
    val automatic = UpdateSource("自动选择", auto = true)
    val direct = UpdateSource("手机直连 GitHub")

    fun observe(listener: ((UpdateStatus) -> Unit)?) {
        observer = listener
        listener?.invoke(state)
    }
    fun checkCache(context: Context) {
        if (state.ready && !apk(context).isFile)
            publish(UpdateStatus("安装包缓存已清除，请重新检查版本。"))
    }

    private fun publish(next: UpdateStatus) {
        state = next
        observer?.invoke(next)
    }
    // Exactly one worker and one active operation. Do not close a borrowed native
    // descriptor from another thread. The current bounded call may finish first.
    @Volatile private var cancelled = false

    fun cancel() {
        if (!state.busy || cancelled) return
        cancelled = true
        publish(UpdateStatus("正在取消，等待当前请求结束…", busy = true, stopping = true))
    }

    private fun checkpoint() {
        if (cancelled) throw java.util.concurrent.CancellationException()
    }
    private fun progress(text: String) = main.post {
        if (!cancelled) publish(UpdateStatus(text, busy = true))
    }
    fun sources(service: CoreService?): List<UpdateSource> {
        val snapshot = service?.snapshot() ?: return listOf(automatic, direct)
        val peers = snapshot.optJSONArray("members") ?: return listOf(automatic, direct)
        val self = snapshot.optJSONObject("profile")?.optString("endpoint")
        return listOf(automatic, direct) + (0 until peers.length()).mapNotNull { i ->
            val p = peers.getJSONObject(i)
            if (p.optString("endpoint") == self || p.isNull("native_access") || p.isNull("ssh_access")) null
            else UpdateSource(p.getString("name") + " 代下载", JSONObject()
                .put("endpoint",p.getString("endpoint")).put("member",p.getString("member"))
                .put("incarnation",p.getString("incarnation")).toString())
        }
    }

    private data class Release(val version: String, val size: Long, val sha: String, val ref: JSONObject?)
    private fun parse(meta: JSONObject, alpha: String?): Release {
        val version = meta.getString("version")
        val sha = meta.getString("digest").removePrefix("sha256:")
        val size = meta.getLong("size")
        require(UpdatePolicy.accepts(version, alpha) &&
            sha.matches(Regex("[a-f0-9]{64}")) && size in 1..maxBytes)
        return Release(version, size, sha, meta.optJSONObject("object"))
    }
    private fun <T> get(url: String, consume: (java.io.InputStream) -> T): T {
        val conn = URL(url).openConnection() as HttpURLConnection
        conn.connectTimeout = 5500
        conn.readTimeout = 15000
        conn.setRequestProperty("User-Agent", "Weviar-Android")
        return try {
            check(conn.responseCode == 200 && conn.url.protocol == "https")
            conn.inputStream.use(consume)
        } finally { conn.disconnect() }
    }
    private fun directRelease(alpha: String?): Release {
        val ref = alpha?.let { "tags/v$it" } ?: "latest"
        val release = get("https://api.github.com/repos/$repo/releases/$ref") { input ->
            val bytes = java.io.ByteArrayOutputStream()
            val buf = ByteArray(8192)
            while (true) {
                checkpoint()
                val n = input.read(buf)
                if (n < 0) break
                check(bytes.size() + n <= 2 * 1024 * 1024)
                bytes.write(buf,0,n)
            }
            JSONObject(bytes.toString("UTF-8"))
        }
        check(!release.getBoolean("draft") && release.getBoolean("prerelease") == (alpha != null))
        val ver = release.getString("tag_name").removePrefix("v")
        val files = release.getJSONArray("assets")
        val asset = (0 until files.length()).map { files.getJSONObject(it) }.single {
            it.optString("name") == "weviar-android-$ver-arm64-v8a.apk" && it.optString("state") == "uploaded"
        }
        return parse(asset.put("version",ver), alpha)
    }
    private fun fromMember(service: CoreService, member: String, download: Boolean, alpha: String?): Release {
        val deadline = android.os.SystemClock.elapsedRealtime() + if (download) 240000 else 45000
        var pause = 800L
        while (android.os.SystemClock.elapsedRealtime() < deadline) {
            checkpoint()
            val info = service.androidRelease(JSONObject(member), download, alpha)
            if (!info.optBoolean("pending")) return parse(info, alpha)
            Thread.sleep(pause)
            pause = minOf(5000, pause * 2)
        }
        error("电脑代下载超时")
    }
    private fun fetch(service: CoreService?, source: UpdateSource, release: Release, output: File) {
        FileOutputStream(output).use { stream ->
            if (source.member != null) {
                val node = requireNotNull(service)
                val ready = fromMember(node, source.member, true, release.version.takeIf { '-' in it })
                check(ready.version == release.version && ready.sha == release.sha && ready.size == release.size)
                progress("正在从电脑接收 ${release.version} · " + source.name)
                checkpoint()
                node.receiveUpdate(source.member, requireNotNull(ready.ref), stream, release.size)
            } else {
                val ver = release.version
                get("https://github.com/$repo/releases/download/v$ver/weviar-android-$ver-arm64-v8a.apk") { input ->
                    val bytes = ByteArray(65536)
                    var total = 0L
                    var lastStep = 0
                    while (true) {
                        checkpoint()
                        val n = input.read(bytes)
                        if (n < 0) break
                        total += n
                        check(total <= release.size)
                        stream.write(bytes,0,n)
                        val step = (total * 20 / release.size).toInt()
                        if (step > lastStep) {
                            lastStep = step
                            progress("正在下载 $ver · ${step * 5}% · " + source.name)
                        }
                    }
                }
            }
            stream.fd.sync()
        }
    }
    fun apk(context: Context) = File(context.cacheDir,"official-update.apk")

    @Suppress("DEPRECATION")
    private fun verify(context: Context, file: File, expected: Release) {
        check(file.length() == expected.size)
        val hash = MessageDigest.getInstance("SHA-256")
        file.inputStream().use { input ->
            val buf = ByteArray(65536)
            while (true) {
                checkpoint()
                val n = input.read(buf)
                if (n < 0) break
                hash.update(buf,0,n)
            }
        }
        check(hash.digest().joinToString("") { "%02x".format(it) } == expected.sha)
        val pm = context.packageManager
        val old = pm.getPackageInfo(context.packageName, PackageManager.GET_SIGNING_CERTIFICATES)
        val new = requireNotNull(pm.getPackageArchiveInfo(file.path, PackageManager.GET_SIGNING_CERTIFICATES))
        check(new.packageName == old.packageName && new.versionName == expected.version && new.longVersionCode > old.longVersionCode)
        val current = requireNotNull(old.signingInfo).apkContentsSigners.toSet()
        check(current.isNotEmpty() && current == requireNotNull(new.signingInfo).apkContentsSigners.toSet())
    }

    @Suppress("DEPRECATION")
    fun checkNow(context: Context, service: CoreService?, selected: UpdateSource, alpha: String? = null) {
        if (state.busy) return
        require(alpha == null || UpdatePolicy.accepts(alpha, alpha))
        val app = context.applicationContext
        val prefs = app.getSharedPreferences("update-source", Context.MODE_PRIVATE)
        val options = UpdatePolicy.plan(sources(service), selected, prefs.getString("last_member", null))
        if (options.isEmpty()) {
            publish(UpdateStatus("所选电脑已不可用，请切换到自动选择。"))
            return
        }
        cancelled = false
        publish(UpdateStatus("正在检查 ${alpha ?: "正式版"}…", busy = true))
        worker.execute {
            val stage = File(app.cacheDir, "official-update.part")
            val result = try {
                val current = requireNotNull(app.packageManager.getPackageInfo(app.packageName, 0).versionName)
                var status: UpdateStatus? = null
                var newest: String? = null
                val failures = mutableListOf<String>()
                stage.delete()
                for ((index, source) in options.withIndex()) {
                    checkpoint()
                    var phase = "检查版本"
                    val route = if (options.size == 1) source.name else "${source.name}（${index+1}/${options.size}）"
                    try {
                        progress(if (index == 0) "正在检查 · $route" else "上一来源失败，切换至 $route")
                        val release = source.member?.let { fromMember(requireNotNull(service), it, false, alpha) } ?: directRelease(alpha)
                        checkpoint()
                        // A stale mirror cannot mask a newer version whose download failed.
                        if (!UpdatePolicy.canUse(release.version, newest)) {
                            failures.add("${source.name} 的版本较旧")
                            continue
                        }
                        if (!UpdatePolicy.isNewer(release.version, current)) {
                            status = UpdateStatus("当前版本 $current，无可用更新 · " + source.name)
                        } else {
                            newest = release.version
                            val cached = apk(app)
                            // Reuse only when the current catalogue and the installed signer agree.
                            val reusable = cached.isFile && cached.length() == release.size &&
                                runCatching { verify(app, cached, release) }.isSuccess
                            checkpoint()
                            if (!reusable) {
                                cached.delete()
                                if (app.cacheDir.usableSpace <= release.size) {
                                    status = UpdateStatus("手机存储空间不足，清理后再下载 ${release.version}。")
                                    break
                                }
                                phase = "下载"
                                progress("正在下载 ${release.version} · $route")
                                fetch(service, source, release, stage)
                                checkpoint()
                                phase = "完整性或签名校验"
                                progress("正在校验完整性和签名…")
                                verify(app, stage, release)
                                checkpoint()
                                phase = "保存更新包"
                                check(stage.renameTo(cached))
                            }
                            status = UpdateStatus("已验证 ${release.version} · " + source.name, ready = true)
                        }
                        prefs.edit().putString("last_member", source.member).apply()
                        break
                    } catch (_: Exception) {
                        stage.delete()
                        failures.add("${source.name} $phase 失败")
                    }
                }
                status ?: UpdateStatus(failures.joinToString("；") + if (alpha == null) "。请检查网络或更换下载方式。" else "。请确认 $alpha 已发布安卓包，代下载电脑已更新。")
            } catch (_: Exception) { UpdateStatus("无法确认当前版本，请重新打开织域。") }
            finally { stage.delete() }
            main.post { publish(if (cancelled) UpdateStatus("已取消更新，未启动安装。") else result) }
        }
    }
}
