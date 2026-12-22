package dev.pclink

/**
 * Which PC keys are down. Normal keys are down while a finger is on them.
 * Ctrl, Alt, Shift and Win work as follows:
 *  - held with a finger: down for that long;
 *  - a quick tap: stays down for the next key or click ([Mod.LATCHED]);
 *  - a double tap: stays down until tapped again ([Mod.LOCKED]).
 *
 * No Android in here, so it can be unit-tested. Main thread only.
 */
class KeyHolder(private val out: Out, private val now: () -> Long) {
    interface Out {
        /** The PC knows separate downs and ups; an older one only gets whole taps. */
        val holds: Boolean
        fun down(key: String)
        fun up(key: String)
        fun tap(key: String, mods: List<String>)
        /** Something to redraw. */
        fun changed()
    }

    enum class Mod { OFF, HELD, LATCHED, LOCKED }

    private class State {
        /** Down on the PC: anything but OFF. */
        var mod = Mod.OFF
        var before = Mod.OFF
        var finger = false
        /** Another key was pressed while the finger was on it. */
        var used = false
        var since = 0L
        var lastTap = 0L
    }

    private val mods = MODS.associateWith { State() }
    private val keys = LinkedHashSet<String>()

    fun mod(name: String): Mod = mods.getValue(name).let { if (it.finger && it.mod != Mod.LOCKED) Mod.HELD else it.mod }

    private fun activeMods() = mods.filterValues { it.mod != Mod.OFF }.keys.toList()

    /** Everything down on the PC, to remind it. */
    fun held(): List<String> = activeMods() + keys

    val anyMod: Boolean get() = mods.values.any { it.mod != Mod.OFF }

    fun press(name: String) {
        val m = mods[name]
        if (m == null) keyDown(name) else modDown(name, m)
        out.changed()
    }

    /** [lifted]: false when the finger was taken away by something else. */
    fun release(name: String, lifted: Boolean = true) {
        val m = mods[name]
        if (m == null) keyUp(name) else modUp(name, m, tap = lifted)
        out.changed()
    }

    private fun modDown(name: String, m: State) {
        if (m.finger) return
        m.finger = true
        m.used = false
        m.since = now()
        m.before = m.mod
        if (m.mod == Mod.OFF) {
            m.mod = Mod.HELD
            if (out.holds) out.down(name)
        }
    }

    private fun modUp(name: String, m: State, tap: Boolean) {
        if (!m.finger) return
        m.finger = false
        val quick = tap && !m.used && now() - m.since < TAP_MS
        when {
            m.before == Mod.OFF && quick -> { m.mod = Mod.LATCHED; m.lastTap = now() }
            m.before == Mod.LATCHED && quick && m.since - m.lastTap < DOUBLE_MS -> m.mod = Mod.LOCKED
            m.before == Mod.LOCKED && (m.used || !tap) -> {}
            else -> modOff(name, m)
        }
    }

    private fun modOff(name: String, m: State) {
        if (m.mod == Mod.OFF) return
        m.mod = Mod.OFF
        if (out.holds) out.up(name)
    }

    private fun keyDown(name: String) {
        if (!keys.add(name)) return
        for (m in mods.values) m.used = true
        if (out.holds) out.down(name) else out.tap(name, activeMods())
    }

    private fun keyUp(name: String) {
        if (!keys.remove(name)) return
        if (out.holds) out.up(name)
        unlatch()
    }

    /** The key that auto-repeats: the one pressed last. */
    val repeating: String? get() = keys.lastOrNull()?.takeIf { it !in ONCE }

    fun repeat() {
        val k = repeating ?: return
        if (out.holds) out.down(k) else out.tap(k, activeMods())
    }

    /** A whole keypress (a button, or a character from the phone keyboard), with what's held. */
    fun tap(name: String, vararg with: String) {
        out.tap(name, if (out.holds) with.toList() else (with.toList() + activeMods()).distinct())
        acted()
    }

    /** Something else happened that a latched modifier was meant for (a click). */
    fun acted() {
        for (m in mods.values) m.used = true
        unlatch()
        out.changed()
    }

    private fun unlatch() {
        if (keys.isNotEmpty()) return
        for ((name, m) in mods) if (m.mod == Mod.LATCHED && !m.finger) modOff(name, m)
    }

    /** Fingers are gone without lifting (the panel changes); taps and locks stay. */
    fun cancel() {
        for (k in keys.toList()) keyUp(k)
        for ((name, m) in mods) modUp(name, m, tap = false)
        out.changed()
    }

    /** Nothing stays down. */
    fun releaseAll() {
        for (k in keys.toList()) { keys.remove(k); if (out.holds) out.up(k) }
        for ((name, m) in mods) { m.finger = false; modOff(name, m) }
        out.changed()
    }

    companion object {
        val MODS = listOf("ctrl", "shift", "alt", "win")
        /** Holding these doesn't repeat them. */
        private val ONCE = (1..12).map { "f$it" }.toSet() + setOf("esc", "printscreen", "insert")
        const val TAP_MS = 300L
        const val DOUBLE_MS = 400L
    }
}
