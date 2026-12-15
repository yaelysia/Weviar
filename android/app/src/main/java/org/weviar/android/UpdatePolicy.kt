package org.weviar.android

internal data class UpdateSource(val name: String, val member: String? = null, val auto: Boolean = false)

internal object UpdatePolicy {
    // Reorder current candidates only. A stored identity cannot add a removed member back.
    fun plan(sources: List<UpdateSource>, selected: UpdateSource, preferred: String?): List<UpdateSource> {
        val available = sources.filterNot { it.auto }
        if (!selected.auto) return available.filter { it.member == selected.member }
        return available.sortedByDescending { it.member == preferred }
    }

    fun canUse(version: String, newest: String?) = newest == null || !isNewer(newest, version)


    fun isNewer(candidate: String, installed: String): Boolean {
        val next = candidate.split('.').map(String::toInt)
        val current = installed.substringBefore('-').split('.').map(String::toInt)
        require(next.size == 3 && current.size == 3)
        for (i in next.indices) if (next[i] != current[i]) return next[i] > current[i]
        return '-' in installed
    }
}
