package dev.pclink

import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class P2pTest {
    @Test
    fun tunnelDiesOnSilence() {
        var now = 0L
        val udp = DatagramSocket(0, InetAddress.getLoopbackAddress())
        val nobody = InetSocketAddress(InetAddress.getLoopbackAddress(), DatagramSocket(0).use { it.localPort })
        val port = P2p.Tunnel(udp, nobody, 42L, clock = { now }).bridge()
        val s = Socket(P2p.LOCAL_HOST, port).apply { soTimeout = 300 }

        now = 9_000
        val stillOpen = try { s.getInputStream().read(); false } catch (_: SocketTimeoutException) { true }
        assertTrue("open after 9 s of silence", stillOpen)

        now = 10_001
        s.soTimeout = 2_000
        assertEquals("EOF after 10 s of silence", -1, s.getInputStream().read())
        assertTrue(udp.isClosed)
    }

    @Test
    fun idleTunnelStaysUp() {
        var now = 0L
        val a = DatagramSocket(0, InetAddress.getLoopbackAddress())
        val b = DatagramSocket(0, InetAddress.getLoopbackAddress())
        val pa = P2p.Tunnel(a, b.localSocketAddress as InetSocketAddress, 9L, clock = { now }).bridge()
        val pb = P2p.Tunnel(b, a.localSocketAddress as InetSocketAddress, 9L, clock = { now }).bridge()
        val sa = Socket(P2p.LOCAL_HOST, pa)
        val sb = Socket(P2p.LOCAL_HOST, pb).apply { soTimeout = 3_000 }
        // Half a minute with nothing to say, in 250 ms steps.
        repeat(120) { now += 250; Thread.sleep(15) }
        assertTrue("still open", !a.isClosed && !b.isClosed)
        // Time keeps moving while the bytes go across.
        val ticker = Thread { while (!Thread.currentThread().isInterrupted) { now += 10; try { Thread.sleep(5) } catch (_: InterruptedException) { break } } }.apply { start() }
        sa.getOutputStream().write("still here".toByteArray())
        val got = ByteArray(10)
        var n = 0
        while (n < 10) { val r = sb.getInputStream().read(got, n, 10 - n); assertTrue(r > 0); n += r }
        ticker.interrupt()
        assertEquals("still here", String(got))
    }

    @Test
    fun twoTunnelsCarryBytes() {
        val a = DatagramSocket(0, InetAddress.getLoopbackAddress())
        val b = DatagramSocket(0, InetAddress.getLoopbackAddress())
        val pa = P2p.Tunnel(a, b.localSocketAddress as InetSocketAddress, 7L).bridge()
        val pb = P2p.Tunnel(b, a.localSocketAddress as InetSocketAddress, 7L).bridge()
        val sa = Socket(P2p.LOCAL_HOST, pa)
        val sb = Socket(P2p.LOCAL_HOST, pb).apply { soTimeout = 5_000 }
        val data = ByteArray(300_000) { (it * 31).toByte() }
        Thread { sa.getOutputStream().write(data); sa.getOutputStream().flush() }.start()
        val got = ByteArray(data.size)
        var n = 0
        while (n < got.size) {
            val r = sb.getInputStream().read(got, n, got.size - n)
            assertTrue(r > 0)
            n += r
        }
        assertTrue(data.contentEquals(got))
    }
}
