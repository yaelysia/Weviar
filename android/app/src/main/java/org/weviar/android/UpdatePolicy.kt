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


    private const val num = "(?:0|[1-9][0-9]{0,5})"
    private val pattern = Regex("$num[.]$num[.]$num(?:-alpha[.][1-9][0-9]{0,5})?")
    fun accepts(version: String, alpha: String?): Boolean =
        pattern.matches(version) && if (alpha == null) '-' !in version else version == alpha && '-' in version

    fun isNewer(candidate: String, installed: String): Boolean {
        fun parts(v: String): List<Int> {
            require(pattern.matches(v))
            return v.substringBefore('-').split('.').map(String::toInt) +
                (v.substringAfter("-alpha.", "").toIntOrNull() ?: Int.MAX_VALUE)
        }
        val next = parts(candidate)
        val current = parts(installed)
        for (i in next.indices) if (next[i] != current[i]) return next[i] > current[i]
        return false
    }
}
