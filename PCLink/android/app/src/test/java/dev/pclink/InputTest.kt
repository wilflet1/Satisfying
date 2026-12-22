package dev.pclink

import java.util.concurrent.Executor
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class InputTest {
    private var t = 1_000L
    private val log = mutableListOf<String>()
    private var newPc = true
    private val keys = KeyHolder(object : KeyHolder.Out {
        override val holds get() = newPc
        override fun down(key: String) { log += "+$key" }
        override fun up(key: String) { log += "-$key" }
        override fun tap(key: String, mods: List<String>) { log += (mods + key).joinToString("+") }
        override fun changed() {}
    }) { t }

    private fun tap(k: String, ms: Long = 80) { keys.press(k); t += ms; keys.release(k); t += 80 }
    private fun sent(vararg want: String) { assertEquals(want.toList(), log); log.clear() }

    @Test
    fun severalFingersHoldAChord() {
        keys.press("ctrl"); keys.press("shift"); keys.press("left")
        t += 1_000
        keys.repeat(); keys.repeat()
        assertEquals(listOf("ctrl", "shift", "left"), keys.held())
        keys.release("left"); keys.release("shift"); keys.release("ctrl")
        sent("+ctrl", "+shift", "+left", "+left", "+left", "-left", "-shift", "-ctrl")
        assertTrue(keys.held().isEmpty())
    }

    @Test
    fun altStaysDownWhileTabIsTapped() {
        keys.press("alt")
        tap("tab"); tap("tab")
        keys.release("alt")
        sent("+alt", "+tab", "-tab", "+tab", "-tab", "-alt")
        // A quick chord is not a tap of Alt.
        assertEquals(KeyHolder.Mod.OFF, keys.mod("alt"))
    }

    @Test
    fun tapLatchesForOneKey() {
        tap("ctrl")
        assertEquals(KeyHolder.Mod.LATCHED, keys.mod("ctrl"))
        tap("c")
        sent("+ctrl", "+c", "-c", "-ctrl")
        tap("v")
        sent("+v", "-v")
    }

    @Test
    fun latchedModifiersAddUpAndServeAClick() {
        tap("ctrl"); t += 1_000; tap("shift")
        keys.acted()
        sent("+ctrl", "+shift", "-ctrl", "-shift")
    }

    @Test
    fun doubleTapLocksUntilTappedAgain() {
        tap("shift"); tap("shift")
        assertEquals(KeyHolder.Mod.LOCKED, keys.mod("shift"))
        tap("left"); tap("left")
        sent("+shift", "+left", "-left", "+left", "-left")
        t += 5_000
        tap("shift")
        sent("-shift")
    }

    @Test
    fun aSlowSecondTapOrALongPressLetsGo() {
        tap("win"); t += 1_000; tap("win")
        sent("+win", "-win")
        tap("win", ms = 900)
        sent("+win", "-win")
    }

    @Test
    fun releaseAllAndCancel() {
        tap("ctrl"); keys.press("alt"); keys.press("delete")
        keys.cancel()
        // The latched Ctrl went with Delete.
        sent("+ctrl", "+alt", "+delete", "-delete", "-ctrl", "-alt")
        tap("ctrl"); tap("ctrl"); keys.press("up")
        keys.releaseAll()
        sent("+ctrl", "+up", "-up", "-ctrl")
        keys.release("up") // The finger lifts afterwards: nothing more.
        sent()
        assertNull(keys.repeating)
    }

    @Test
    fun anOlderPcGetsWholeTaps() {
        newPc = false
        tap("ctrl"); tap("c")
        keys.press("left"); keys.repeat(); keys.release("left")
        sent("ctrl+c", "left", "left")
    }

    @Test
    fun buttonsAndPhoneKeyboard() {
        tap("alt"); tap("alt")
        keys.tap("delete", "ctrl", "alt")
        sent("+alt", "ctrl+alt+delete")
        assertEquals(KeyHolder.Mod.LOCKED, keys.mod("alt"))
        assertNull(KeyHolder(object : KeyHolder.Out {
            override val holds = true
            override fun down(key: String) {}
            override fun up(key: String) {}
            override fun tap(key: String, mods: List<String>) {}
            override fun changed() {}
        }) { 0 }.apply { press("f5") }.repeating)
    }

    // ------------------------------------------------------------- the pipe

    private var open = true
    private val numbers = mutableListOf<Long>()
    private val pipe = InputPipe<String>(
        Executor { it.run() },
        viaLink = { n, m, again -> numbers += n; log += (if (again) "again:" else "link:") + m },
        viaChannel = { n, m -> open.also { if (it) { numbers += n; log += "rtc:$m" } } },
        clock = { t },
    )

    @Test
    fun aDeadChannelLosesNothing() {
        pipe.send("a")
        pipe.useChannel(acks = true) {}
        pipe.send("down"); pipe.onAck(numbers.last())
        pipe.send("move"); pipe.send("up")
        t += InputPipe.ACK_MS - 1; pipe.check()
        sent("link:a", "rtc:down", "rtc:move", "rtc:up")
        val (move, up) = numbers.takeLast(2)
        t += 1; pipe.check()
        pipe.send("b")
        sent("again:move", "again:up", "link:b")
        assertEquals("the same numbers, then a new one", listOf(move, up, up + 1), numbers.takeLast(3))
    }

    @Test
    fun aClosedChannelFallsBackAtOnceInOrder() {
        pipe.useChannel(acks = true) {}
        pipe.send("down")
        open = false
        pipe.send("up")
        sent("rtc:down", "again:down", "link:up")
    }

    @Test
    fun staysOnTheLinkWhenItCannotSettle() {
        pipe.useChannel(acks = true) { error("no answer") }
        pipe.send("a")
        sent("link:a")
    }

    @Test
    fun anOlderPcThatNeverAcksKeepsTheChannel() {
        pipe.useChannel(acks = false) {}
        pipe.send("a")
        t += 60_000; pipe.check()
        pipe.send("b")
        sent("rtc:a", "rtc:b")
    }
}
