package dev.pclink

import java.io.File
import java.util.Random
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class KcpTest {
    /** Written by the PC's `writes_interop_fixture` test (pc/src/p2p/kcp_stream.rs). */
    private val fixture = File("../../pc/tests/fixtures/kcp-hello.bin").readBytes()
    private val conv = 0x89abcdef.toInt() // low 32 bits of sid 0x0123456789abcdef

    private fun configured(out: (ByteArray, Int) -> Unit) = Kcp(conv, out).apply {
        nodelay(1, 10, 2, true)
        wndsize(1024, 1024)
        setMtu(1200 - 9)
    }

    @Test
    fun matches_pc_bytes() {
        val sent = ArrayList<ByteArray>()
        val k = configured { b, n -> sent.add(b.copyOf(n)) }
        val hello = "hello".toByteArray()
        k.send(hello, 0, hello.size)
        k.update(0)
        assertEquals(1, sent.size)
        assertArrayEquals(fixture, sent[0])
    }

    @Test
    fun reads_pc_bytes() {
        val k = configured { _, _ -> }
        k.update(0)
        assertEquals(0, k.input(fixture, 0, fixture.size))
        val buf = ByteArray(64)
        val n = k.recv(buf)
        assertEquals("hello", String(buf, 0, n))
    }

    @Test
    fun survives_loss_between_two_phones() {
        val rnd = Random(3)
        val toB = ArrayList<ByteArray>()
        val toA = ArrayList<ByteArray>()
        val a = configured { b, n -> if (rnd.nextDouble() >= 0.05) toB.add(b.copyOf(n)) }
        val b = configured { d, n -> if (rnd.nextDouble() >= 0.05) toA.add(d.copyOf(n)) }
        val data = ByteArray(200_000).also { rnd.nextBytes(it) }
        var off = 0
        val got = java.io.ByteArrayOutputStream()
        val buf = ByteArray(64 * 1024)
        var now = 0
        while (got.size() < data.size && now < 60_000) {
            while (off < data.size && a.waitSnd() < 2048) {
                val n = minOf(8192, data.size - off)
                a.send(data, off, n); off += n
            }
            now += 10
            a.update(now); b.update(now)
            toB.toList().also { toB.clear() }.forEach { b.input(it, 0, it.size) }
            toA.toList().also { toA.clear() }.forEach { a.input(it, 0, it.size) }
            while (true) { val n = b.recv(buf); if (n <= 0) break; got.write(buf, 0, n) }
        }
        assertArrayEquals(data, got.toByteArray())
    }
}
