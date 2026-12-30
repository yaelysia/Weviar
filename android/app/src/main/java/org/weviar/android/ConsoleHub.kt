package org.weviar.android

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject

internal class ConsoleReply(val result: JSONObject, val code: String, val message: String, execution: String) {
    val ok: Boolean = code.isEmpty()
    /** The computer may have acted on it. Look at the current state instead of sending it again. */
    val unknown: Boolean = consoleWriteUnknown(code, execution)
}

internal fun JSONObject.text(key: String): String = if (isNull(key)) "" else optString(key)
internal fun JSONObject?.child(key: String): JSONObject = this?.optJSONObject(key) ?: JSONObject()
internal fun JSONObject?.rows(key: String): List<JSONObject> = this?.optJSONArray(key).objects()
internal fun JSONArray?.objects(): List<JSONObject> =
    if (this == null) emptyList() else (0 until length()).mapNotNull { optJSONObject(it) }
internal fun JSONObject?.strings(key: String): List<String> =
    this?.optJSONArray(key)?.let { list -> (0 until list.length()).mapNotNull { i -> list.optString(i).takeIf { it.isNotEmpty() } } }.orEmpty()
internal fun jsonOf(vararg pairs: Pair<String, Any?>): JSONObject =
    JSONObject().apply { for ((key, value) in pairs) if (value != null) put(key, value) }
internal fun hexId(length: Int): String = java.util.UUID.randomUUID().toString().replace("-", "").take(length)

/** Small durable choices of the console pages. Encrypted session previews are separate from these settings. */
internal class ConsoleStore(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("weviar_console", Context.MODE_PRIVATE)

    fun json(key: String): JSONObject = runCatching { JSONObject(prefs.getString(key, "{}") ?: "{}") }.getOrDefault(JSONObject())
    fun save(key: String, value: JSONObject?) {
        prefs.edit().apply { if (value == null) remove(key) else putString(key, value.toString()) }.apply()
    }

    fun draft(key: String): String = json("drafts").optJSONObject(key)?.text("text").orEmpty()
    fun saveDraft(key: String, text: String) {
        val drafts = json("drafts")
        if (text.isBlank()) drafts.remove(key)
        else drafts.put(key, jsonOf("text" to text, "at" to System.currentTimeMillis()))
        val old = drafts.keys().asSequence().toList().sortedByDescending { drafts.child(it).optLong("at") }.drop(40)
        old.forEach { drafts.remove(it) }
        save("drafts", drafts)
    }
}

/**
 * The phone runs no console itself. One approved computer lists the devices and carries out
 * every operation, on itself or on a device it can reach. All state lives on the main thread.
 */
internal object ConsoleHub {
    data class Status(val state: ConsoleState = ConsoleState.Unknown, val message: String = "")
    /** A device in this phone's own member roster. It is known even when no computer answers. */
    data class Member(val endpoint: String, val name: String, val computer: Boolean, val native: Boolean)

    private var service: CoreService? = null
    private var store: ConsoleStore? = null
    private val listeners = LinkedHashSet<() -> Unit>()
    private var generation = 0
    private var attachedAt = 0L
    private var roster = ""
    private var viewer = ""
    private var threads: Map<String, Int> = emptyMap()

    var computers: List<AssistantComputer> = emptyList(); private set
    var statuses: Map<String, Status> = emptyMap(); private set
    var entry: AssistantComputer? = null; private set
    var devices: List<ConsoleDevice> = emptyList(); private set
    var members: List<Member> = emptyList(); private set
    var self: String = ""; private set
    private var details: Map<String, JSONObject> = emptyMap()
    var readAt = 0L; private set
    var reading = false; private set

    val sessionViewer: String get() = "$viewer|${entry?.key.orEmpty()}"
    val status: Status get() = entry?.let { statuses[it.key] } ?: Status()
    val ready: Boolean get() = entry != null && devices.isNotEmpty() && status.state == ConsoleState.Ready && service?.nodeReady == true
    /** The roster keeps the name a computer enrolled with; its own device list knows a later rename. */
    val entryName: String get() = devices.firstOrNull { it.local }?.name?.takeIf { it.isNotEmpty() } ?: entry?.name.orEmpty()

    fun open(context: Context) {
        if (store != null) return
        SessionSnapshots.open(context)
        val opened = ConsoleStore(context)
        store = opened
        val saved = opened.json("entry").let {
            AssistantComputer(it.text("endpoint"), it.text("member"), it.text("incarnation"), it.text("name"))
        }.takeIf { it.endpoint.isNotEmpty() }
        entry = saved ?: AssistantStore(context).selected()
        threads = opened.json("threads").let { value -> value.keys().asSequence().associateWith { value.optInt(it) } }
    }

    fun attach(service: CoreService?) {
        if (this.service === service) return
        SessionFeed.stop()
        TaskFeed.reset()
        // A newly attached node must recheck the directory and the phone grant.
        statuses = emptyMap()
        readAt = 0
        this.service = service
        attachedAt = System.currentTimeMillis()
        generation++
        reading = false
    }

    fun observe(listener: () -> Unit) { listeners.add(listener) }
    fun removeObserver(listener: () -> Unit) { listeners.remove(listener) }
    private fun changed() = listeners.toList().forEach { it() }

    /** Follow the member roster of this phone: only enrolled computers can be chosen. */
    fun roster(snapshot: JSONObject) {
        val own = snapshot.child("profile").text("endpoint")
        val listed = if (snapshot.text("membership") != "active") emptyList() else snapshot.rows("members").mapNotNull { row ->
            val endpoint = row.text("endpoint")
            if (endpoint.isEmpty() || endpoint == own) null
            else Member(endpoint, row.text("name").ifEmpty { "未命名设备" }, !row.isNull("ssh_access"), !row.isNull("native_access"))
        }
        val next = snapshot.rows("members").mapNotNull { row ->
            val endpoint = row.text("endpoint")
            if (endpoint.isEmpty() || endpoint == own || row.isNull("ssh_access")) return@mapNotNull null
            AssistantComputer(endpoint, row.text("member"), row.text("incarnation"),
                row.text("name").ifEmpty { endpoint.take(10) }, !row.isNull("native_access"))
                .takeIf { it.member.isNotEmpty() && it.incarnation.isNotEmpty() }
        }
        val active = snapshot.text("membership") == "active"
        val member = snapshot.rows("members").find { it.text("endpoint") == own } ?: snapshot.child("profile")
        val identity = if (active) listOf(own, member.text("member"), member.text("incarnation")).joinToString("/") else ""
        if (identity != viewer) {
            if (viewer.isNotEmpty()) {
                select(entry)
                SessionSnapshots.clear()
            }
            viewer = identity
        }
        val signature = "$identity|$active|${snapshot.optBoolean("running")}|${snapshot.child("android_runtime").text("phase")}|$own|$listed|$next"
        if (signature == roster) return
        roster = signature
        self = own
        members = listed
        computers = next
        statuses = statuses.filterKeys { key -> next.any { it.key == key } }
        val current = entry
        if (current != null && active) {
            // The same computer can rejoin under a new member identity.
            val same = next.find { it.key == current.key } ?: next.find { it.endpoint == current.endpoint }
            if (same?.key != current.key) select(same) else entry = same
        }
        refresh(force = true)
        changed()
    }

    fun choose(computer: AssistantComputer) {
        if (entry?.key == computer.key) return refresh(force = true)
        select(computer)
        refresh(force = true)
        changed()
    }

    private fun select(computer: AssistantComputer?) {
        generation++
        reading = false
        entry = computer
        devices = emptyList()
        details = emptyMap()
        readAt = 0
        SessionFeed.reset()
        TaskFeed.reset()
        store?.save("entry", computer?.let {
            jsonOf("endpoint" to it.endpoint, "member" to it.member, "incarnation" to it.incarnation, "name" to it.name)
        })
    }

    /** Without a chosen computer, take the first one that allows this phone. */
    fun refresh(force: Boolean = false) {
        if (service == null || reading) return
        // The phone's own node needs a moment after a page opens. That says nothing about the computer.
        if (service?.nodeReady != true && System.currentTimeMillis() - attachedAt < 8_000) return
        if (!force && System.currentTimeMillis() - readAt < (if (ready) 30_000 else 12_000)) return
        val current = entry
        if (current == null) probe(computers.filter { it.native }, choose = true) else read(current) {}
    }

    /** Check every computer so the chooser can say why one is not usable. */
    fun probeAll() = probe(computers.filter { it.native && it.key != entry?.key }, choose = false)

    private fun probe(queue: List<AssistantComputer>, choose: Boolean) {
        val next = queue.firstOrNull() ?: return
        if (choose) reading = true
        val ticket = generation
        ask(next, "device.directory.list", jsonOf("detail" to "full", "include" to JSONArray(listOf("resources"))), 10_000) { reply ->
            if (ticket != generation) return@ask
            note(next, reply)
            if (choose) reading = false
            if (choose && entry == null && reply.ok) {
                select(next)
                apply(reply.result)
            } else probe(queue.drop(1), choose)
            readAt = System.currentTimeMillis()
            changed()
        }
    }

    private fun read(computer: AssistantComputer, done: () -> Unit) {
        reading = true
        val ticket = generation
        ask(computer, "device.directory.list", jsonOf("detail" to "full", "include" to JSONArray(listOf("resources"))), 15_000) { reply ->
            if (ticket != generation) return@ask
            reading = false
            readAt = System.currentTimeMillis()
            note(computer, reply)
            // Keep the last list while the computer is away; pages mark it as not current.
            if (reply.ok) apply(reply.result)
            done()
            changed()
        }
    }

    private fun note(computer: AssistantComputer, reply: ConsoleReply) {
        if (computer.key == entry?.key && consoleState(reply.code) == ConsoleState.Denied) {
            select(computer)
            SessionSnapshots.clear()
        }
        statuses = statuses + (computer.key to Status(consoleState(reply.code), reply.message))
    }

    private fun apply(result: JSONObject) {
        details = result.rows("devices").associateBy { it.text("id") }
        devices = result.rows("devices").map { row ->
            ConsoleDevice(row.text("id"), row.text("name").ifEmpty { row.text("id").take(10) }, row.text("platform"),
                row.optBoolean("local"), row.text("connection"), row.text("connection_state"),
                row.strings("capabilities").toSet(), row.text("member"), row.text("incarnation"),
                row.text("ssh_account"), row.text("version"), row.text("last_seen"), row.text("session_scope"))
        }.sortedWith(compareByDescending<ConsoleDevice> { it.local }.thenByDescending { it.online }.thenBy { it.name.lowercase() })
        val next = consoleThreads(threads, devices.map { it.id })
        if (next != threads) {
            threads = next
            store?.save("threads", JSONObject(next))
        }
    }

    fun device(id: String): ConsoleDevice? = devices.find { it.id == id || (it.local && id == "local") }
    /** The complete last entry, including the cached resource sample. */
    fun detail(id: String): JSONObject = details[id] ?: JSONObject()
    fun thread(id: String): Int = threads[id] ?: 0

    private fun scope(id: String, args: JSONObject): String? {
        if (viewer.isEmpty() || !ready || devices.none { it.local && it.has("agent.session.sync.v1") }) return null
        if (id !in pageFields || args.text("query").isNotEmpty() || !args.isNull("cursor") || !args.isNull("before")) return null
        val target = device(args.text("device")) ?: return null
        if (target.account.isEmpty() || (!target.local && target.connection != args.text("connection"))) return null
        if (args.text("owner_account").let { it.isNotEmpty() && it != target.account }) return null
        val provider = id.substringAfter("agent.").substringBefore('.')
        return JSONArray(listOf(sessionViewer, target.sessionOwner(provider), id, args.text("id"), args.text("session"),
            args.text("thread_id"), args.text("limit"), args.optBoolean("archived"))).toString()
    }

    private val pageFields = mapOf("agent.codex.sessions" to "sessions", "agent.codex.history" to "turns",
        "agent.claude.sessions" to "sessions", "agent.claude.projects" to "projects", "agent.claude.messages" to "messages")
    private val pendingPages = mutableMapOf<String, Any>()

    fun preview(id: String, args: JSONObject, done: (JSONObject, Long) -> Unit) {
        val key = scope(id, args) ?: return
        val ticket = generation
        SessionSnapshots.read(key) { page ->
            if (page != null && ticket == generation && scope(id, args) == key) done(page.child("data"), page.optLong("at"))
        }
    }

    fun call(id: String, arguments: JSONObject, timeoutMs: Long = 25_000, refresh: Boolean = false,
        preview: ((JSONObject, Long) -> Unit)? = null, done: (ConsoleReply) -> Unit) {
        val key = scope(id, arguments) ?: return direct(id, arguments, timeoutMs, done)
        val ticket = generation
        val epoch = SessionSnapshots.generation
        val serial = Any()
        pendingPages[key] = serial
        fun current() = generation == ticket && scope(id, arguments) == key
        fun finish(reply: ConsoleReply) {
            pendingPages.remove(key, serial)
            done(reply)
        }
        fun expired() = finish(ConsoleReply(JSONObject(), "connection_closed", "设备或执行账户已变化，请重新读取。", "not_started"))
        fun fetch(old: JSONObject?) {
            val params = jsonOf("id" to id, "arguments" to arguments, "refresh" to refresh, "base" to old?.text("revision"))
            direct("agent.session.read", params, timeoutMs) { reply ->
                if (!reply.ok) return@direct finish(reply)
                if (!current()) return@direct expired()
                val data = expandSessionPage(old, reply.result, pageFields.getValue(id))
                if (data == null && old != null) return@direct fetch(null)
                if (data == null || data.text("owner_account") != device(arguments.text("device"))?.account ||
                    data.text("device") != device(arguments.text("device"))?.id)
                    return@direct finish(ConsoleReply(JSONObject(), "invalid_page", "会话版本或归属不一致，请重新读取。", "not_started"))
                if (pendingPages[key] === serial && epoch == SessionSnapshots.generation)
                    SessionSnapshots.save(key, reply.result.text("revision"), data)
                finish(ConsoleReply(data, "", "", ""))
            }
        }
        SessionSnapshots.read(key) { old ->
            if (!current()) return@read expired()
            if (old != null && pendingPages[key] === serial) preview?.invoke(old.child("data"), old.optLong("at"))
            fetch(old)
        }
    }

    private fun direct(id: String, arguments: JSONObject, timeoutMs: Long, done: (ConsoleReply) -> Unit) {
        val computer = entry
            ?: return done(ConsoleReply(JSONObject(), "connection_closed", "还没有选择电脑。", "not_started"))
        val ticket = generation
        if (id in readsWithoutConnection) arguments.remove("connection")
        ask(computer, id, arguments, timeoutMs) { reply ->
            // Do not continue a multi-step operation through a newly selected computer.
            if (ticket != generation) return@ask done(ConsoleReply(JSONObject(), "connection_closed",
                "接入电脑已变化，请先在原电脑核对结果。", "unknown"))
            if (reply.ok && status.state == ConsoleState.Offline) refresh(force = true)
            // A permission change shows up in whichever call runs first.
            if (reply.code == "permission_denied" || reply.code == "grant_revoked") {
                note(computer, reply)
                changed()
            }
            done(reply)
        }
    }

    /** After a broken connection the request goes out once more, unless it could then run twice. */
    private fun ask(computer: AssistantComputer, id: String, arguments: JSONObject, timeoutMs: Long, again: Boolean = true,
        done: (ConsoleReply) -> Unit) {
        val owner = service
            ?: return done(ConsoleReply(JSONObject(), "connection_closed", "手机的织域服务还没有启动。", "not_started"))
        val target = jsonOf("member" to jsonOf("endpoint" to computer.endpoint, "member" to computer.member,
            "incarnation" to computer.incarnation))
        val ticket = generation
        owner.consoleCall(target, id, arguments, timeoutMs) { raw ->
            val response = raw.optJSONObject("response") ?: raw
            val error = response.optJSONObject("error")
            if (again && ticket == generation && consoleRetry(id, error?.text("code").orEmpty(), error?.text("execution").orEmpty()))
                return@consoleCall ask(computer, id, arguments, timeoutMs, false, done)
            done(when {
                response.text("status") == "ok" -> ConsoleReply(response.child("result"), "", "", "")
                else -> ConsoleReply(JSONObject(), error?.text("code").orEmpty().ifEmpty { "internal" },
                    error?.text("message").orEmpty().ifEmpty { "请求没有完成。" }, error?.text("execution").orEmpty())
            })
        }
    }
}

/** Keep the actual endpoint even for the entry computer. A different entry must never
 * interpret an old page's command as a command for itself. */
internal fun ConsoleDevice.args(vararg pairs: Pair<String, Any?>): JSONObject =
    jsonOf(*pairs).put("device", id).apply { if (!local) put("connection", connection) }

/** Which hub conversation started an Agent task. Known while the app keeps running. */
internal object HubOrigins {
    data class Origin(val computer: AssistantComputer, val session: String)
    private val tasks = LinkedHashMap<String, Origin>()

    fun remember(task: String, origin: Origin) {
        tasks.remove(task)
        tasks[task] = origin
        if (tasks.size > 200) tasks.remove(tasks.keys.first())
    }
    fun of(task: String): Origin? = tasks[task]
}

/** The Agent session behind a hub event or wait, or null when it has no conversation page. */
internal fun hubSession(ref: JSONObject?): AgentSession? {
    val device = ref?.text("device").orEmpty()
    if (ref == null || device.isEmpty()) return null
    val task = ref.text("task")
    return when (ref.text("provider")) {
        "codex" -> if (task.isEmpty()) null else AgentSession(device, "codex", task = AgentTask(task, ""))
        "claude" -> if (ref.text("id").isEmpty()) null else AgentSession(device, "claude", id = ref.text("id"), project = ref.text("project"))
        else -> null
    }
}
