package dev.pclink

/**
 * KCP, a fast reliable protocol over UDP: a line-for-line port of ikcp.c by
 * skywind3000 (MIT licence, https://github.com/skywind3000/kcp), in stream
 * mode, wire-compatible with the PC agent's `kcp` crate.
 *
 * Not thread-safe: one thread drives it ([P2p]'s tunnel loop).
 * Sequence numbers and timestamps are 32-bit and compared by signed
 * difference, as in the C code.
 */
class Kcp(private val conv: Int, private val output: (ByteArray, Int) -> Unit) {
    private class Seg(var data: ByteArray) {
        var conv = 0; var cmd = 0; var frg = 0; var wnd = 0
        var ts = 0; var sn = 0; var una = 0
        var resendts = 0; var rto = 0; var fastack = 0; var xmit = 0
    }

    private var mtu = MTU_DEF
    private var mss = mtu - OVERHEAD
    private var sndUna = 0; private var sndNxt = 0; private var rcvNxt = 0
    private var ssthresh = THRESH_INIT
    private var rxRttval = 0; private var rxSrtt = 0; private var rxRto = RTO_DEF; private var rxMinrto = RTO_MIN
    private var sndWnd = WND_SND; private var rcvWnd = WND_RCV; private var rmtWnd = WND_RCV
    private var cwnd = 0; private var incr = 0; private var probe = 0
    private var current = 0; private var interval = INTERVAL; private var tsFlush = INTERVAL
    private var nodelay = 0; private var updated = false
    private var tsProbe = 0; private var probeWait = 0
    private var deadLink = DEADLINK; private var fastresend = 0; private var nocwnd = false
    private var buffer = ByteArray((mtu + OVERHEAD) * 3)
    private val sndQueue = ArrayDeque<Seg>()
    private val rcvQueue = ArrayDeque<Seg>()
    private val sndBuf = ArrayList<Seg>()
    private val rcvBuf = ArrayList<Seg>()
    private val acklist = ArrayList<Int>() // sn, ts pairs

    /** Set once a segment has been sent [deadLink] times without an ack. */
    var dead = false
        private set

    fun nodelay(nd: Int, interval: Int, resend: Int, nc: Boolean) {
        nodelay = nd
        rxMinrto = if (nd != 0) RTO_NDL else RTO_MIN
        this.interval = interval.coerceIn(10, 5000)
        fastresend = resend
        nocwnd = nc
    }

    fun wndsize(snd: Int, rcv: Int) {
        if (snd > 0) sndWnd = snd
        if (rcv > 0) rcvWnd = maxOf(rcv, WND_RCV)
    }

    fun setMtu(m: Int) {
        mtu = m
        mss = m - OVERHEAD
        buffer = ByteArray((m + OVERHEAD) * 3)
    }

    /** Bytes queued and not yet acked (for back-pressure). */
    fun waitSnd(): Int = sndBuf.size + sndQueue.size

    /** Queues [len] bytes. Stream mode: tops up the last unsent segment first. */
    fun send(buf: ByteArray, off: Int, len: Int): Int {
        var o = off
        var left = len
        if (left <= 0) return -1
        sndQueue.lastOrNull()?.let { old ->
            if (old.data.size < mss) {
                val extend = minOf(left, mss - old.data.size)
                old.data = old.data + buf.copyOfRange(o, o + extend)
                o += extend; left -= extend
            }
        }
        if (left == 0) return 0
        val count = (left + mss - 1) / mss
        if (count >= WND_RCV) return -2
        for (i in 0 until count) {
            val size = minOf(left, mss)
            sndQueue.addLast(Seg(buf.copyOfRange(o, o + size)).apply { frg = 0 })
            o += size; left -= size
        }
        return 0
    }

    /** Copies the next received piece into [dst]; -1 when there is none. */
    fun recv(dst: ByteArray): Int {
        if (rcvQueue.isEmpty()) return -1
        val peek = peeksize()
        if (peek < 0) return -1
        if (peek > dst.size) return -3
        val recover = rcvQueue.size >= rcvWnd
        var n = 0
        while (rcvQueue.isNotEmpty()) {
            val seg = rcvQueue.removeFirst()
            System.arraycopy(seg.data, 0, dst, n, seg.data.size)
            n += seg.data.size
            if (seg.frg == 0) break
        }
        moveToQueue()
        if (recover && rcvQueue.size < rcvWnd) probe = probe or ASK_TELL
        return n
    }

    private fun peeksize(): Int {
        val seg = rcvQueue.firstOrNull() ?: return -1
        if (seg.frg == 0) return seg.data.size
        if (rcvQueue.size < seg.frg + 1) return -1
        var len = 0
        for (s in rcvQueue) { len += s.data.size; if (s.frg == 0) break }
        return len
    }

    private fun moveToQueue() {
        while (rcvBuf.isNotEmpty()) {
            val seg = rcvBuf[0]
            if (seg.sn == rcvNxt && rcvQueue.size < rcvWnd) {
                rcvBuf.removeAt(0)
                rcvQueue.addLast(seg)
                rcvNxt++
            } else break
        }
    }

    private fun updateAck(rtt: Int) {
        if (rxSrtt == 0) {
            rxSrtt = rtt; rxRttval = rtt / 2
        } else {
            var delta = rtt - rxSrtt
            if (delta < 0) delta = -delta
            rxRttval = (3 * rxRttval + delta) / 4
            rxSrtt = (7 * rxSrtt + rtt) / 8
            if (rxSrtt < 1) rxSrtt = 1
        }
        val rto = rxSrtt + maxOf(interval, 4 * rxRttval)
        rxRto = rto.coerceIn(rxMinrto, RTO_MAX)
    }

    private fun shrinkBuf() { sndUna = if (sndBuf.isNotEmpty()) sndBuf[0].sn else sndNxt }

    private fun parseAck(sn: Int) {
        if (sn - sndUna < 0 || sn - sndNxt >= 0) return
        val it = sndBuf.iterator()
        while (it.hasNext()) {
            val seg = it.next()
            if (sn == seg.sn) { it.remove(); break }
            if (sn - seg.sn < 0) break
        }
    }

    private fun parseUna(una: Int) {
        while (sndBuf.isNotEmpty() && una - sndBuf[0].sn > 0) sndBuf.removeAt(0)
    }

    private fun parseFastack(sn: Int) {
        if (sn - sndUna < 0 || sn - sndNxt >= 0) return
        for (seg in sndBuf) {
            if (sn - seg.sn < 0) break
            else if (sn != seg.sn) seg.fastack++
        }
    }

    private fun parseData(newseg: Seg) {
        val sn = newseg.sn
        if (sn - (rcvNxt + rcvWnd) >= 0 || sn - rcvNxt < 0) return
        var i = rcvBuf.size - 1
        var repeat = false
        while (i >= 0) {
            val seg = rcvBuf[i]
            if (seg.sn == sn) { repeat = true; break }
            if (sn - seg.sn > 0) break
            i--
        }
        if (!repeat) rcvBuf.add(i + 1, newseg)
        moveToQueue()
    }

    /** Feeds one received datagram (without PCLink's 9-byte header). */
    fun input(data: ByteArray, off: Int, size: Int): Int {
        if (size < OVERHEAD) return -1
        val prevUna = sndUna
        var maxack = 0
        var flag = false
        var p = off
        var left = size
        while (left >= OVERHEAD) {
            val c = r32(data, p)
            if (c != conv) return -1
            val cmd = data[p + 4].toInt() and 0xff
            val frg = data[p + 5].toInt() and 0xff
            val wnd = r16(data, p + 6)
            val ts = r32(data, p + 8)
            val sn = r32(data, p + 12)
            val una = r32(data, p + 16)
            val len = r32(data, p + 20)
            p += OVERHEAD; left -= OVERHEAD
            if (len < 0 || left < len) return -2
            if (cmd != CMD_PUSH && cmd != CMD_ACK && cmd != CMD_WASK && cmd != CMD_WINS) return -3
            rmtWnd = wnd
            parseUna(una)
            shrinkBuf()
            when (cmd) {
                CMD_ACK -> {
                    if (current - ts >= 0) updateAck(current - ts)
                    parseAck(sn)
                    shrinkBuf()
                    if (!flag) { flag = true; maxack = sn } else if (sn - maxack > 0) maxack = sn
                }
                CMD_PUSH -> {
                    if (sn - (rcvNxt + rcvWnd) < 0) {
                        acklist.add(sn); acklist.add(ts)
                        if (sn - rcvNxt >= 0) {
                            parseData(Seg(data.copyOfRange(p, p + len)).apply {
                                this.conv = c; this.cmd = cmd; this.frg = frg; this.wnd = wnd
                                this.ts = ts; this.sn = sn; this.una = una
                            })
                        }
                    }
                }
                CMD_WASK -> probe = probe or ASK_TELL
                CMD_WINS -> {}
            }
            p += len; left -= len
        }
        if (flag) parseFastack(maxack)
        if (sndUna - prevUna > 0 && cwnd < rmtWnd) {
            if (cwnd < ssthresh) {
                cwnd++; incr += mss
            } else {
                if (incr < mss) incr = mss
                incr += (mss * mss) / incr + (mss / 16)
                if ((cwnd + 1) * mss <= incr) cwnd = (incr + mss - 1) / (if (mss > 0) mss else 1)
            }
            if (cwnd > rmtWnd) { cwnd = rmtWnd; incr = rmtWnd * mss }
        }
        return 0
    }

    private fun wndUnused() = if (rcvQueue.size < rcvWnd) rcvWnd - rcvQueue.size else 0

    private fun encode(seg: Seg, at: Int): Int {
        w32(buffer, at, seg.conv)
        buffer[at + 4] = seg.cmd.toByte()
        buffer[at + 5] = seg.frg.toByte()
        w16(buffer, at + 6, seg.wnd)
        w32(buffer, at + 8, seg.ts)
        w32(buffer, at + 12, seg.sn)
        w32(buffer, at + 16, seg.una)
        w32(buffer, at + 20, seg.data.size)
        return at + OVERHEAD
    }

    fun flush() {
        if (!updated) return
        val seg = Seg(EMPTY).apply { conv = this@Kcp.conv; cmd = CMD_ACK; wnd = wndUnused(); una = rcvNxt }
        var ptr = 0
        fun room(need: Int) { if (ptr + need > mtu) { output(buffer, ptr); ptr = 0 } }

        var i = 0
        while (i < acklist.size) {
            room(OVERHEAD)
            seg.sn = acklist[i]; seg.ts = acklist[i + 1]
            ptr = encode(seg, ptr)
            i += 2
        }
        acklist.clear()

        if (rmtWnd == 0) {
            if (probeWait == 0) {
                probeWait = PROBE_INIT; tsProbe = current + probeWait
            } else if (current - tsProbe >= 0) {
                if (probeWait < PROBE_INIT) probeWait = PROBE_INIT
                probeWait += probeWait / 2
                if (probeWait > PROBE_LIMIT) probeWait = PROBE_LIMIT
                tsProbe = current + probeWait
                probe = probe or ASK_SEND
            }
        } else { tsProbe = 0; probeWait = 0 }
        if (probe and ASK_SEND != 0) { seg.cmd = CMD_WASK; room(OVERHEAD); ptr = encode(seg, ptr) }
        if (probe and ASK_TELL != 0) { seg.cmd = CMD_WINS; room(OVERHEAD); ptr = encode(seg, ptr) }
        probe = 0

        var cw = minOf(sndWnd, rmtWnd)
        if (!nocwnd) cw = minOf(cwnd, cw)
        while (sndNxt - (sndUna + cw) < 0) {
            val s = sndQueue.removeFirstOrNull() ?: break
            s.conv = conv; s.cmd = CMD_PUSH; s.wnd = seg.wnd; s.ts = current
            s.sn = sndNxt++; s.una = rcvNxt; s.resendts = current; s.rto = rxRto
            s.fastack = 0; s.xmit = 0
            sndBuf.add(s)
        }
        val resent = if (fastresend > 0) fastresend else Int.MAX_VALUE
        val rtomin = if (nodelay == 0) rxRto shr 3 else 0
        var change = false
        var lost = false
        for (s in sndBuf) {
            var needsend = false
            if (s.xmit == 0) {
                needsend = true; s.xmit++; s.rto = rxRto; s.resendts = current + s.rto + rtomin
            } else if (current - s.resendts >= 0) {
                needsend = true; s.xmit++
                if (nodelay == 0) s.rto += maxOf(s.rto, rxRto)
                else { val step = if (nodelay < 2) s.rto else rxRto; s.rto += step / 2 }
                s.resendts = current + s.rto
                lost = true
            } else if (s.fastack >= resent) {
                if (s.xmit <= FASTACK_LIMIT) {
                    needsend = true; s.xmit++; s.fastack = 0; s.resendts = current + s.rto
                    change = true
                }
            }
            if (needsend) {
                s.ts = current; s.wnd = seg.wnd; s.una = rcvNxt
                room(OVERHEAD + s.data.size)
                ptr = encode(s, ptr)
                System.arraycopy(s.data, 0, buffer, ptr, s.data.size)
                ptr += s.data.size
                if (s.xmit >= deadLink) dead = true
            }
        }
        if (ptr > 0) output(buffer, ptr)

        if (change) {
            val inflight = sndNxt - sndUna
            ssthresh = maxOf(inflight / 2, THRESH_MIN)
            cwnd = ssthresh + resent
            incr = cwnd * mss
        }
        if (lost) {
            ssthresh = maxOf(cw / 2, THRESH_MIN)
            cwnd = 1; incr = mss
        }
        if (cwnd < 1) { cwnd = 1; incr = mss }
    }

    /** Call every few ms with a millisecond clock. */
    fun update(nowMs: Int) {
        current = nowMs
        if (!updated) { updated = true; tsFlush = current }
        var slap = current - tsFlush
        if (slap >= 10000 || slap < -10000) { tsFlush = current; slap = 0 }
        if (slap >= 0) {
            tsFlush += interval
            if (current - tsFlush >= 0) tsFlush = current + interval
            flush()
        }
    }

    companion object {
        const val OVERHEAD = 24
        private const val RTO_NDL = 30
        private const val RTO_MIN = 100
        private const val RTO_DEF = 200
        private const val RTO_MAX = 60000
        private const val CMD_PUSH = 81
        private const val CMD_ACK = 82
        private const val CMD_WASK = 83
        private const val CMD_WINS = 84
        private const val ASK_SEND = 1
        private const val ASK_TELL = 2
        private const val WND_SND = 32
        private const val WND_RCV = 128
        private const val MTU_DEF = 1400
        private const val INTERVAL = 100
        private const val DEADLINK = 20
        private const val THRESH_INIT = 2
        private const val THRESH_MIN = 2
        private const val PROBE_INIT = 7000
        private const val PROBE_LIMIT = 120000
        private const val FASTACK_LIMIT = 5
        private val EMPTY = ByteArray(0)

        private fun r32(b: ByteArray, p: Int) =
            (b[p].toInt() and 0xff) or ((b[p + 1].toInt() and 0xff) shl 8) or
                ((b[p + 2].toInt() and 0xff) shl 16) or ((b[p + 3].toInt() and 0xff) shl 24)
        private fun r16(b: ByteArray, p: Int) = (b[p].toInt() and 0xff) or ((b[p + 1].toInt() and 0xff) shl 8)
        private fun w32(b: ByteArray, p: Int, v: Int) {
            b[p] = v.toByte(); b[p + 1] = (v ushr 8).toByte(); b[p + 2] = (v ushr 16).toByte(); b[p + 3] = (v ushr 24).toByte()
        }
        private fun w16(b: ByteArray, p: Int, v: Int) { b[p] = v.toByte(); b[p + 1] = (v ushr 8).toByte() }
    }
}
