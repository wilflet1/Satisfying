package dev.pclink

import android.util.Log
import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.NetworkInterface
import java.net.ServerSocket
import java.net.Socket
import java.net.SocketTimeoutException
import java.security.SecureRandom
import java.util.concurrent.ConcurrentHashMap
import kotlin.concurrent.thread
import org.json.JSONArray
import org.json.JSONObject

/**
 * Direct phone <-> PC connection over UDP (like Chrome Remote Desktop): ask
 * the relay server for our public address, swap addresses with the PC over
 * the existing link (`p2p.offer`), punch through both routers, and carry the
 * PCLink connection over KCP. If punching fails, the same datagrams bounce
 * through the relay server's UDP port instead (still faster than TCP).
 *
 * Datagram: 8-byte session id (big-endian), 1-byte kind, payload.
 */
object P2p {
    const val LOCAL_HOST = Relay.LOCAL_HOST
    const val UDP_PORT = 47901
    private const val TAG = "PCLink.p2p"
    private const val PROBE = 0
    private const val PROBE_ACK = 1
    private const val KCP = 2
    private const val KEEPALIVE = 3
    private const val PUNCH_MS = 3_000L
    const val SILENCE_MS = 10_000L
    // Well inside SILENCE_MS, so an idle tunnel (and the routers' mappings) stay up.
    private const val KEEPALIVE_MS = 3_000L

    /** Bridge port -> path label ("direct" or "via server (UDP)"), while the tunnel lives. */
    val paths: MutableMap<Int, String> = ConcurrentHashMap()

    fun packet(sid: Long, kind: Int, payload: ByteArray = ByteArray(0), len: Int = payload.size): ByteArray {
        val b = ByteArray(9 + len)
        for (i in 0 until 8) b[i] = (sid ushr (56 - 8 * i)).toByte()
        b[8] = kind.toByte()
        System.arraycopy(payload, 0, b, 9, len)
        return b
    }

    private fun sidOf(b: ByteArray): Long {
        var s = 0L
        for (i in 0 until 8) s = (s shl 8) or (b[i].toLong() and 0xff)
        return s
    }

    /** "1.2.3.4:5" or "[2001:db8::1]:5". */
    fun parseAddr(s: String): InetSocketAddress? = try {
        val t = s.trim()
        val (host, port) = if (t.startsWith("[")) {
            t.substring(1, t.indexOf("]:")) to t.substring(t.indexOf("]:") + 2)
        } else {
            t.substring(0, t.lastIndexOf(':')) to t.substring(t.lastIndexOf(':') + 1)
        }
        InetSocketAddress(InetAddress.getByName(host), port.toInt())
    } catch (_: Exception) {
        null
    }

    private fun format(a: InetSocketAddress): String {
        val ip = a.address
        return if (ip is Inet6Address) "[${ip.hostAddress!!.substringBefore('%')}]:${a.port}" else "${ip.hostAddress}:${a.port}"
    }

    /**
     * Sets up a tunnel to the PC behind [link] (a relay link). Returns the
     * local port to open a new [Link] on and the path label, or null.
     */
    fun open(link: Link, host: String, room: String): Pair<Int, String>? {
        val udp = DatagramSocket()
        try {
            val reflector = InetAddress.getAllByName(host).let { all -> all.firstOrNull { it is Inet4Address } ?: all.first() }
                .let { InetSocketAddress(it, UDP_PORT) }
            val ours = ArrayList<InetSocketAddress>()
            stun(udp, reflector)?.let { ours += it }
            ours += localAddrs(udp.localPort)
            val sid = SecureRandom().nextLong()
            val reply = link.request(
                "p2p.offer",
                JSONObject()
                    .put("sid", "%016x".format(sid))
                    .put("candidates", JSONObject().put("addrs", JSONArray(ours.distinct().map(::format)))),
                timeoutMs = 10_000,
            )
            val addrs = reply.optJSONObject("candidates")?.optJSONArray("addrs") ?: JSONArray()
            val theirs = (0 until addrs.length()).mapNotNull { parseAddr(addrs.optString(it)) }
            Log.i(TAG, "offer: ${ours.size} ours, ${theirs.size} theirs")
            val direct = punch(udp, sid, theirs)
            val (peer, path) = if (direct != null) {
                direct to "direct"
            } else {
                (bounce(udp, reflector, room, sid) ?: throw IOException("UDP bounce refused")) to "via server (UDP)"
            }
            Log.i(TAG, "tunnel up: $path")
            val port = Tunnel(udp, peer, sid).bridge()
            paths[port] = path
            return port to path
        } catch (e: Exception) {
            Log.i(TAG, "no tunnel: ${e.message}")
            udp.close()
            return null
        }
    }

    private fun stun(udp: DatagramSocket, reflector: InetSocketAddress): InetSocketAddress? {
        val buf = ByteArray(128)
        repeat(3) {
            udp.send(DatagramPacket("PCLINK-STUN 1".toByteArray(), 13, reflector))
            val until = System.currentTimeMillis() + 500
            while (System.currentTimeMillis() < until) {
                udp.soTimeout = (until - System.currentTimeMillis()).toInt().coerceAtLeast(1)
                val p = DatagramPacket(buf, buf.size)
                try { udp.receive(p) } catch (_: SocketTimeoutException) { break }
                val s = String(buf, 0, p.length)
                if (s.startsWith("ADDR ")) return parseAddr(s.removePrefix("ADDR "))
            }
        }
        return null
    }

    private fun localAddrs(port: Int): List<InetSocketAddress> = try {
        NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { it.inetAddresses.toList() }
            .filter {
                when (it) {
                    is Inet4Address -> !it.isLoopbackAddress && !it.isLinkLocalAddress
                    is Inet6Address -> (it.address[0].toInt() and 0xe0) == 0x20 // global unicast
                    else -> false
                }
            }
            .map { InetSocketAddress(it, port) }
    } catch (_: Exception) {
        emptyList()
    }

    private fun same(a: java.net.SocketAddress?, b: InetSocketAddress): Boolean {
        if (a !is InetSocketAddress || a.port != b.port) return false
        fun v4(x: InetAddress) = if (x is Inet6Address && x.address.let { b -> b.take(10).all { it == 0.toByte() } && b[10] == 0xff.toByte() && b[11] == 0xff.toByte() })
            InetAddress.getByAddress(x.address.copyOfRange(12, 16)) else x
        return v4(a.address) == v4(b.address)
    }

    private fun punch(udp: DatagramSocket, sid: Long, theirs: List<InetSocketAddress>): InetSocketAddress? {
        if (theirs.isEmpty()) return null
        val probe = packet(sid, PROBE)
        val ack = packet(sid, PROBE_ACK)
        val deadline = System.currentTimeMillis() + PUNCH_MS
        var ackedBy: InetSocketAddress? = null
        var heardProbe = false
        var nextProbe = 0L
        val buf = ByteArray(2048)
        while (System.currentTimeMillis() < deadline) {
            val now = System.currentTimeMillis()
            if (now >= nextProbe) {
                nextProbe = now + 100
                for (a in theirs) try { udp.send(DatagramPacket(probe, probe.size, a)) } catch (_: IOException) {}
            }
            udp.soTimeout = (minOf(nextProbe, deadline) - System.currentTimeMillis()).toInt().coerceAtLeast(1)
            val p = DatagramPacket(buf, buf.size)
            try { udp.receive(p) } catch (_: SocketTimeoutException) { continue }
            if (p.length < 9 || sidOf(buf) != sid) continue
            when (buf[8].toInt()) {
                PROBE -> {
                    heardProbe = true
                    udp.send(DatagramPacket(ack, ack.size, p.socketAddress))
                }
                PROBE_ACK -> ackedBy = p.socketAddress as InetSocketAddress
            }
            if (ackedBy != null && heardProbe) return ackedBy
        }
        return null
    }

    private fun bounce(udp: DatagramSocket, reflector: InetSocketAddress, room: String, sid: Long): InetSocketAddress? {
        val msg = "PCLINK-BIND 1 $room ${"%016x".format(sid)} phone".toByteArray()
        val buf = ByteArray(128)
        repeat(3) {
            udp.send(DatagramPacket(msg, msg.size, reflector))
            val until = System.currentTimeMillis() + 500
            while (System.currentTimeMillis() < until) {
                udp.soTimeout = (until - System.currentTimeMillis()).toInt().coerceAtLeast(1)
                val p = DatagramPacket(buf, buf.size)
                try { udp.receive(p) } catch (_: SocketTimeoutException) { break }
                if (!same(p.socketAddress, reflector)) continue
                when (String(buf, 0, p.length)) {
                    "BOUND" -> return reflector
                    "ERR room" -> return null
                }
            }
        }
        return null
    }

    /**
     * One KCP tunnel on [udp] (already punched through to [peer]), bridged to
     * a local TCP port so [Link] can run TLS over it unchanged. Ends after
     * [SILENCE_MS] without a datagram from the PC.
     */
    class Tunnel(
        private val udp: DatagramSocket,
        peer: InetSocketAddress,
        private val sid: Long,
        private val clock: () -> Long = { System.nanoTime() / 1_000_000 },
    ) {
        @Volatile private var peer: java.net.SocketAddress = peer
        @Volatile private var closed = false
        private val lock = Object()
        private val start = clock()
        @Volatile private var lastSent = start
        private var local: Socket? = null
        private var port = 0
        private val kcp = Kcp(sid.toInt()) { b, n -> send(KCP, b, n) }.apply {
            nodelay(1, 10, 2, true)
            wndsize(1024, 1024)
            setMtu(1200 - 9)
        }

        private fun send(kind: Int, b: ByteArray = ByteArray(0), n: Int = 0) {
            val d = packet(sid, kind, b, n)
            try { udp.send(DatagramPacket(d, d.size, peer)) } catch (_: IOException) {}
            lastSent = clock()
        }

        /** Starts the tunnel; returns the local port (accepts one connection within 15 s). */
        fun bridge(): Int {
            val server = ServerSocket(0, 1, InetAddress.getByName(LOCAL_HOST))
            server.soTimeout = 15_000
            port = server.localPort
            udp.soTimeout = 10
            // The network side runs from the start, so silence counts even
            // before the app connects.
            thread(name = "pclink-p2p-net") { netLoop() }
            thread(name = "pclink-p2p-accept") {
                val s = try { server.accept() } catch (_: IOException) { close(); return@thread } finally { server.close() }
                s.tcpNoDelay = true
                synchronized(lock) { local = s }
                if (closed) { s.close(); return@thread }
                upLoop(s)
            }
            return port
        }

        private fun upLoop(s: Socket) {
            val buf = ByteArray(32 * 1024)
            try {
                val i = s.getInputStream()
                while (!closed) {
                    val n = i.read(buf)
                    if (n < 0) break
                    synchronized(lock) {
                        while (!closed && kcp.waitSnd() >= 2048) lock.wait(50)
                        kcp.send(buf, 0, n)
                    }
                }
            } catch (_: Exception) {
            }
            close()
        }

        private fun netLoop() {
            val buf = ByteArray(2048)
            val out = ByteArray(64 * 1024)
            var lastHeard = clock()
            val pending = java.io.ByteArrayOutputStream()
            while (!closed) {
                val p = DatagramPacket(buf, buf.size)
                var got = false
                try {
                    udp.receive(p)
                    got = true
                } catch (_: SocketTimeoutException) {
                } catch (_: IOException) {
                    break
                }
                if (got && p.length >= 9 && sidOf(buf) == sid) {
                    lastHeard = clock()
                    peer = p.socketAddress // follow NAT rebinding
                    when (buf[8].toInt()) {
                        KCP -> synchronized(lock) { kcp.input(buf, 9, p.length - 9) }
                        PROBE -> send(PROBE_ACK)
                    }
                }
                val now = clock()
                synchronized(lock) {
                    kcp.update((now - start).toInt())
                    while (true) {
                        val n = kcp.recv(out)
                        if (n <= 0) break
                        pending.write(out, 0, n)
                    }
                    lock.notifyAll()
                }
                val s = synchronized(lock) { local }
                if (pending.size() > 0 && s != null) {
                    try {
                        s.getOutputStream().write(pending.toByteArray())
                        s.getOutputStream().flush()
                    } catch (_: IOException) {
                        break
                    }
                    pending.reset()
                }
                if (now - lastSent >= KEEPALIVE_MS) send(KEEPALIVE)
                if (now - lastHeard >= SILENCE_MS || kcp.dead) break
            }
            close()
        }

        fun close() {
            if (closed) return
            closed = true
            paths.remove(port)
            udp.close()
            synchronized(lock) {
                try { local?.close() } catch (_: IOException) {}
                lock.notifyAll()
            }
        }
    }
}
