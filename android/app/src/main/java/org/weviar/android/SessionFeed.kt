package org.weviar.android

import org.json.JSONObject
import java.time.OffsetDateTime

/**
 * Codex and Claude Code sessions of every device the chosen computer can reach. Each agent on
 * each device is one source; what returns first is shown first, and a source that cannot be
 * read keeps its last rows. Kept across pages so that returning to the list shows it at once.
 */
internal object SessionFeed {
    class Page(val query: String) {
        var rows: List<AgentSession> = emptyList()
        var cursor: Any? = null
        var expanded = false
        var reading = false
    }

    class Source(var device: ConsoleDevice, val provider: String, val tasksOnly: Boolean) {
        val pages = LinkedHashMap<String, Page>()
        var tasks: List<AgentTask> = emptyList()
        var account = ""
        var error = ""
        var at = 0L
        var loading = false
        var offline = false
        var version = 0
        val claude: Boolean get() = provider == "claude"
    }

    private val sources = LinkedHashMap<String, Source>()
    private val listeners = LinkedHashSet<() -> Unit>()
    /** Titles of tasks started here, until the device reports the thread. */
    private val started = HashMap<String, String>()

    // At most two list reads run at a time, which leaves a thread free for whatever the user taps.
    private val waiting = ArrayDeque<() -> Unit>()
    private var running = 0
    private var epoch = 0

    var query = ""; private set
    var archived = false; private set

    fun observe(listener: () -> Unit) { listeners.add(listener) }
    fun removeObserver(listener: () -> Unit) {
        listeners.remove(listener)
        if (listeners.isEmpty()) stop()
    }
    private fun changed() = listeners.toList().forEach { it() }

    fun reset() {
        epoch++
        waiting.clear()
        running = 0
        sources.clear()
        started.clear()
    }

    /** Nothing shows the list any more. Forget what has not been sent; the rows stay. */
    private fun stop() {
        waiting.clear()
        sources.values.forEach { source ->
            source.loading = false
            source.version++
            source.pages.values.forEach { it.reading = false }
        }
    }

    private fun request(source: Source, id: String, arguments: JSONObject, done: (ConsoleReply) -> Unit) {
        val ticket = epoch
        waiting.addLast {
            running++
            ConsoleHub.call(id, arguments, 25_000) { reply ->
                if (ticket != epoch) return@call
                running--
                if (sources.containsValue(source)) done(reply)
                next()
            }
        }
        next()
    }

    private fun next() { while (running < 2) (waiting.removeFirstOrNull() ?: return)() }

    private fun sync() {
        val known = HashSet<String>()
        for (device in ConsoleHub.devices) for ((provider, tasksOnly) in agentSources(device)) {
            val key = device.identity + "/" + provider
            known += key
            val old = sources[key]
            if (old != null && old.device.connection == device.connection && old.tasksOnly == tasksOnly) {
                old.device = device
                old.offline = false
                continue
            }
            // A reconnect keeps rows to look at. Cursors and unfinished reads belong to the old connection.
            sources[key] = Source(device, provider, tasksOnly).apply {
                old?.pages?.forEach { (name, page) -> if (page.query.isEmpty()) pages[name] = Page("").apply { rows = page.rows } }
                tasks = old?.tasks.orEmpty()
            }
        }
        val present = ConsoleHub.devices.associateBy { it.identity }
        val each = sources.entries.iterator()
        while (each.hasNext()) {
            val (key, source) = each.next()
            if (key in known) continue
            if (source.device.identity !in present) each.remove()
            else {
                source.offline = true
                source.loading = false
                source.version++
            }
        }
    }

    fun refresh(force: Boolean = false, device: String? = null) {
        if (!ConsoleHub.ready) return
        sync()
        val now = System.currentTimeMillis()
        for (source in sources.values.toList()) {
            if (source.offline || (device != null && source.device.id != device)) continue
            val age = now - source.at
            if (force || (!source.loading && age > 30_000)) read(source, force)
        }
        changed()
    }

    /** Something changed there. Read it again as soon as the list is visible. */
    fun stale(device: String) { sources.values.forEach { if (it.device.id == device) it.at = 0 } }

    /** Between full reads only tasks are checked; they are what waits for an answer. */
    fun refreshActive() {
        if (!ConsoleHub.ready) return
        sync()
        for (source in sources.values.toList())
            if (!source.offline && !source.loading && !source.claude) readTasks(source) {}
    }

    private fun read(source: Source, force: Boolean) {
        val version = ++source.version
        source.loading = true
        var open = 1
        var failure = ""
        fun finish(error: String = "") {
            if (source.version != version) return
            if (failure.isEmpty()) failure = error
            if (--open > 0) return
            source.loading = false
            source.at = System.currentTimeMillis()
            source.error = failure
            changed()
        }
        if (source.claude) {
            readClaude(source, version, force, ::finish)
            return
        }
        if (!source.tasksOnly) for (text in listOf("", query).distinct()) for (old in scopes()) {
            open++
            readThreads(source, text, old, false, ::finish)
        }
        if (source.device.has("agent.codex.owned.v1")) readTasks(source, ::finish) else finish()
    }

    private fun readClaude(source: Source, version: Int, force: Boolean, finish: (String) -> Unit) {
        request(source, "agent.claude.projects", source.device.args()) { reply ->
            if (source.version != version) return@request
            if (!reply.ok) return@request finish(reply.message)
            source.account = reply.result.text("owner_account")
            val selected = reply.result.text("selected")
            val projects = reply.result.rows("projects").sortedByDescending { it.text("id") == selected }
            source.pages.keys.retainAll(projects.map { it.text("id") }.toSet())
            var left = projects.size
            var failure = ""
            if (left == 0) finish("")
            for (project in projects) {
                val id = project.text("id")
                request(source, "agent.claude.sessions", source.device.args("id" to id, "refresh" to force)) { page ->
                    if (source.version != version) return@request
                    if (page.ok) source.pages[id] = Page("").apply {
                        rows = page.result.rows("sessions").map { claudeRow(source, it, id, project.text("workspace")) }
                    } else if (failure.isEmpty()) failure = page.message
                    changed()
                    if (--left == 0) finish(failure)
                }
            }
        }
    }

    private fun claudeRow(source: Source, row: JSONObject, project: String, path: String) = AgentSession(
        source.device.id, "claude", row.text("session_id"),
        row.text("title").ifEmpty { row.text("summary") }.ifEmpty { row.text("first_prompt") },
        row.text("cwd").ifEmpty { path }, row.optLong("last_modified"), row.text("phase"),
        row.text("route_id").isNotEmpty(), project, path, text = row.text("summary") + "\n" + row.text("first_prompt"),
    )

    private fun scopes() = if (archived) listOf(false, true) else listOf(false)
    private fun pageKey(text: String, old: Boolean) = (if (text.isEmpty()) "" else "search:") + if (old) "archived" else "threads"

    private fun readThreads(source: Source, text: String, old: Boolean, append: Boolean, finish: (String) -> Unit) {
        val key = pageKey(text, old)
        val page = source.pages[key]?.takeIf { it.query == text } ?: Page(text).also { source.pages[key] = it }
        if (page.reading || (append && page.cursor == null)) return finish("")
        page.reading = true
        request(source, "agent.codex.sessions", source.device.args("query" to text.ifEmpty { null }, "archived" to old,
            "cursor" to if (append) page.cursor else null)) { reply ->
            page.reading = false
            if (source.pages[key] !== page) return@request finish("")
            if (!reply.ok) return@request finish(reply.message)
            source.account = reply.result.text("owner_account").ifEmpty { source.account }
            val rows = reply.result.rows("sessions").map { row ->
                AgentSession(source.device.id, "codex", row.text("thread_id"), row.text("title"), row.text("workspace"),
                    row.optLong("updated_at") * 1000, row.text("status"), model = row.text("model"), archived = old)
            }
            val cursor = reply.result.opt("next_cursor").takeUnless { it == null || it == JSONObject.NULL }
            // Rows read further down stay as long as the first page still has more after it.
            val keep = !append && page.expanded && cursor != null
            page.rows = (if (append) page.rows + rows else if (keep) rows + page.rows else rows).distinctBy { it.id }
            if (!keep) page.cursor = cursor
            page.expanded = append || keep
            changed()
            finish("")
        }
    }

    private fun readTasks(source: Source, finish: (String) -> Unit) {
        if (!source.device.has("agent.codex.owned.v1")) return finish("")
        request(source, "task.record.list", jsonOf("owner_device" to source.device.id, "kind" to "codex", "limit" to 50,
            "connection" to source.device.connection.ifEmpty { null })) { reply ->
            if (!reply.ok) return@request finish(reply.message)
            source.tasks = reply.result.rows("tasks").map { row ->
                val record = row.child("record")
                val id = row.child("task").text("id")
                AgentTask(id, row.text("phase"), record.text("codex_session_id"),
                    record.text("title").ifEmpty { started[id].orEmpty() },
                    record.text("cwd").ifEmpty { record.text("workspace") },
                    parseTime(record.text("updated_at").ifEmpty { record.text("created_at") }))
            }
            changed()
            finish("")
        }
    }

    fun search(text: String) {
        val next = text.trim()
        if (next == query) return
        query = next
        for (source in sources.values) if (!source.claude) source.pages.keys.removeAll { it.startsWith("search:") }
        if (next.isNotEmpty()) for (source in sources.values.toList())
            if (!source.claude && !source.tasksOnly && !source.offline) for (old in scopes())
                readThreads(source, next, old, false) { error -> if (error.isNotEmpty()) source.error = error; changed() }
        changed()
    }

    fun includeArchived(value: Boolean) {
        if (archived == value) return
        archived = value
        for (source in sources.values) if (!source.claude) source.pages.clear()
        refresh(force = true)
    }

    fun more() {
        for (source in sources.values.toList()) if (!source.claude && !source.offline) for (old in scopes())
            readThreads(source, query, old, true) { error -> source.error = error; changed() }
        changed()
    }

    val hasMore: Boolean get() = sources.values.any { source ->
        !source.offline && !source.claude && scopes().any { source.pages[pageKey(query, it)]?.cursor != null }
    }
    val loading: List<String> get() = sources.values.filter { it.loading }.map { it.device.name }.distinct()
    val failed: List<Pair<String, String>> get() = sources.values.filter { it.error.isNotEmpty() && !it.loading }
        .map { "${it.device.name} 的 ${agentName(it.provider)}" to it.error }
    val any: Boolean get() = sources.isNotEmpty()

    fun rows(): List<AgentSession> = sources.values.flatMap { source ->
        val name = source.device.name
        val pages = source.pages.values
        val base = pages.filter { it.query.isEmpty() }.flatMap { it.rows }.filter { sessionMatches(it, query, name) }
        val found = if (query.isEmpty()) emptyList() else pages.filter { it.query == query }.flatMap { it.rows }
        val merged = if (source.claude) {
            val best = LinkedHashMap<String, AgentSession>()
            for (row in base) best[row.key] = preferSession(best[row.key], row)
            best.values.toList()
        } else {
            val all = (found + base).distinctBy { it.key }
            mergeSessions(all, source.tasks, source.device.id, source.pages["threads"]?.cursor != null)
                .filter { row -> all.any { it.key == row.key } || sessionMatches(row, query, name) }
        }
        merged.map { it.copy(offline = source.offline || !source.device.online) }
    }.sortedWith(compareByDescending<AgentSession> { it.time }.thenBy { it.key })

    fun find(key: String): AgentSession? = rows().find { it.key == key }

    /** Directories where some session already worked, newest first. */
    fun directories(): List<AgentSession> = sources.values.flatMap { source -> source.pages.values.flatMap { it.rows } }
        .filter { it.workspace.isNotEmpty() }.sortedByDescending { it.time }.distinctBy { it.device to it.workspace }

    fun claudeProject(device: String, path: String): String = sources.values.filter { it.claude && it.device.id == device }
        .flatMap { it.pages.values.flatMap { page -> page.rows } }.firstOrNull { it.projectPath == path }?.project.orEmpty()

    fun start(task: String, title: String) { started[task] = title }
}

internal fun parseTime(value: String): Long =
    if (value.isEmpty()) 0 else runCatching { OffsetDateTime.parse(value).toInstant().toEpochMilli() }.getOrDefault(0)
