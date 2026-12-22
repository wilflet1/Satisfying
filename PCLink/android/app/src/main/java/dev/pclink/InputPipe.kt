package dev.pclink

import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference

/**
 * Sends taps and keys to the PC in order, over the WebRTC channel while that
 * works and over the link otherwise. Every message has a number and the PC
 * acknowledges those that came through the channel. When it stops doing so,
 * the unanswered ones go again over the link, which carries on from there:
 * the PC skips numbers it already did, so nothing is lost or done twice.
 *
 * Everything happens on [exec], a single thread.
 */
class InputPipe<T>(
    private val exec: Executor,
    /** Over the link; may block. `again`: a repeat of one the channel didn't confirm. */
    private val viaLink: (n: Long, msg: T, again: Boolean) -> Unit,
    /** Over the channel; false when it isn't open. */
    private val viaChannel: (n: Long, msg: T) -> Boolean,
    private val clock: () -> Long = { System.nanoTime() / 1_000_000 },
) {
    private class Sent<T>(val n: Long, val msg: T, val at: Long)

    private var channel = false
    private var acks = false
    private val unacked = ArrayDeque<Sent<T>>()
    private val latest = AtomicReference<T?>(null)
    private val waiting = AtomicInteger(0)

    /** Messages not handed over yet: more than a few means the way out is stuck. */
    val backlog: Int get() = waiting.get()

    private fun run(work: () -> Unit) {
        waiting.incrementAndGet()
        try {
            exec.execute { try { work() } finally { waiting.decrementAndGet() } }
        } catch (_: RejectedExecutionException) {
            waiting.decrementAndGet() // The panel is gone.
        }
    }

    fun send(msg: T) = run { deliver(msg) }

    /** For drag positions: a slow link gets the newest one, not a backlog. */
    fun sendLatest(msg: T) {
        if (latest.getAndSet(msg) == null) run { latest.getAndSet(null)?.let { deliver(it) } }
    }

    private fun deliver(msg: T) {
        val n = counter.incrementAndGet()
        if (channel) {
            if (viaChannel(n, msg)) {
                if (acks) unacked.addLast(Sent(n, msg, clock()))
                return
            }
            leaveChannel()
        }
        viaLink(n, msg, false)
    }

    private fun leaveChannel() {
        channel = false
        while (unacked.isNotEmpty()) unacked.removeFirst().let { viaLink(it.n, it.msg, true) }
    }

    /**
     * Starts using the channel. [settled] waits until the PC has everything
     * sent over the link, or later messages would overtake it; when it throws,
     * input stays on the link.
     */
    fun useChannel(acks: Boolean, settled: () -> Unit) = run {
        try {
            settled()
            channel = true
            this.acks = acks
        } catch (_: Exception) {
        }
    }

    /** Back to the link (the WebRTC session is ending). */
    fun useLink() = run { leaveChannel() }

    fun onAck(n: Long) = run {
        while (unacked.isNotEmpty() && unacked.first().n <= n) unacked.removeFirst()
    }

    /** Call now and then: notices a channel that takes messages but doesn't deliver. */
    fun check() = run {
        if (channel && unacked.isNotEmpty() && clock() - unacked.first().at >= ACK_MS) leaveChannel()
    }

    companion object {
        /** Longer than a bad round trip; giving up too early does no harm. */
        const val ACK_MS = 1_500L
        /** Shared by all panels, as they share the link. */
        private val counter = AtomicLong(0)
    }
}
