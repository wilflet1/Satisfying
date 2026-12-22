package dev.pclink

import android.content.Context
import android.graphics.SurfaceTexture
import org.json.JSONObject
import org.webrtc.CandidatePairChangeEvent
import org.webrtc.DataChannel
import org.webrtc.DefaultVideoDecoderFactory
import org.webrtc.DefaultVideoEncoderFactory
import org.webrtc.EglBase
import org.webrtc.EglRenderer
import org.webrtc.GlRectDrawer
import org.webrtc.IceCandidate
import org.webrtc.MediaConstraints
import org.webrtc.MediaStream
import org.webrtc.MediaStreamTrack
import org.webrtc.PeerConnection
import org.webrtc.PeerConnectionFactory
import org.webrtc.RtpTransceiver
import org.webrtc.SdpObserver
import org.webrtc.SessionDescription
import org.webrtc.VideoSink
import org.webrtc.VideoTrack
import java.nio.ByteBuffer
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * The live screen over WebRTC (Settings: "WebRTC"). The PC's H.264 arrives as
 * a WebRTC video track and is drawn into the screen panel's own TextureView,
 * so zoom, pan and the pointer work exactly as with the tunnel. Taps and keys
 * go back over the "input" data channel, which also brings the PC's pointer
 * position (the video has no pointer in it).
 */
class RtcView(
    private val ctx: Context,
    /** The video's size changed (also the first frame). */
    private val onSize: (Int, Int) -> Unit,
    /** The PC's pointer, as fractions of the monitor. */
    private val onCursor: (Float, Float) -> Unit,
    /** The PC got the input with this number (and all before it). */
    private val onAck: (Long) -> Unit,
    /** "WebRTC (direct)" or "WebRTC (via server)". */
    private val onPath: (String) -> Unit,
    /** The connection failed after it was up. */
    private val onFailed: () -> Unit,
) {
    companion object {
        private val egl: EglBase by lazy { EglBase.create() }
        private var factory: PeerConnectionFactory? = null

        @Synchronized
        private fun factory(ctx: Context): PeerConnectionFactory = factory ?: run {
            PeerConnectionFactory.initialize(
                PeerConnectionFactory.InitializationOptions.builder(ctx.applicationContext).createInitializationOptions()
            )
            PeerConnectionFactory.builder()
                .setVideoDecoderFactory(DefaultVideoDecoderFactory(egl.eglBaseContext))
                .setVideoEncoderFactory(DefaultVideoEncoderFactory(egl.eglBaseContext, true, true))
                .createPeerConnectionFactory()
                .also { factory = it }
        }

        /** How long to wait for the WebRTC connection before using the tunnel. */
        const val CONNECT_MS = 8_000L
    }

    private var pc: PeerConnection? = null
    private var dc: DataChannel? = null
    private val renderer = EglRenderer("pclink-rtc")
    private var rendering = false
    @Volatile private var stopped = false
    private val connected = CountDownLatch(1)
    @Volatile private var size = 0 to 0

    private val sink = VideoSink { f ->
        val s = f.rotatedWidth to f.rotatedHeight
        if (s != size) {
            size = s
            onSize(s.first, s.second)
        }
        renderer.onFrame(f)
    }

    /**
     * Connects (blocking: call off the UI thread) and returns the PC's reply
     * `{w, h, monitor, monitors}`, or throws. The video then plays into
     * [texture] until [stop].
     */
    fun start(link: Link, monitor: Int, texture: SurfaceTexture): JSONObject {
        renderer.init(egl.eglBaseContext, EglBase.CONFIG_PLAIN, GlRectDrawer())
        renderer.createEglSurface(texture)
        rendering = true

        // TURN logins from the server, through the PC (no TURN, direct only).
        val servers = mutableListOf<PeerConnection.IceServer>()
        try {
            val t = link.request("rtc.turn", JSONObject(), 12_000)
            val urls = t.optJSONArray("urls")
            if (urls != null && urls.length() > 0) {
                servers += PeerConnection.IceServer.builder((0 until urls.length()).map { urls.getString(it) })
                    .setUsername(t.optString("username"))
                    .setPassword(t.optString("credential"))
                    .createIceServer()
            }
        } catch (_: Exception) {}

        val gathered = CountDownLatch(1)
        val cfg = PeerConnection.RTCConfiguration(servers).apply {
            sdpSemantics = PeerConnection.SdpSemantics.UNIFIED_PLAN
            continualGatheringPolicy = PeerConnection.ContinualGatheringPolicy.GATHER_ONCE
        }
        val p = factory(ctx).createPeerConnection(cfg, object : PeerConnection.Observer {
            override fun onSignalingChange(s: PeerConnection.SignalingState) {}
            override fun onIceConnectionChange(s: PeerConnection.IceConnectionState) {}
            override fun onConnectionChange(s: PeerConnection.PeerConnectionState) {
                when (s) {
                    PeerConnection.PeerConnectionState.CONNECTED -> connected.countDown()
                    PeerConnection.PeerConnectionState.FAILED -> if (!stopped && connected.count == 0L) onFailed()
                    else -> {}
                }
            }
            override fun onIceConnectionReceivingChange(b: Boolean) {}
            override fun onIceGatheringChange(s: PeerConnection.IceGatheringState) {
                if (s == PeerConnection.IceGatheringState.COMPLETE) gathered.countDown()
            }
            override fun onIceCandidate(c: IceCandidate) {}
            override fun onIceCandidatesRemoved(c: Array<out IceCandidate>) {}
            override fun onSelectedCandidatePairChanged(e: CandidatePairChangeEvent) {
                onPath(if (e.local.sdp.contains(" typ relay")) "WebRTC (via server)" else "WebRTC (direct)")
            }
            override fun onAddStream(s: MediaStream) {}
            override fun onRemoveStream(s: MediaStream) {}
            override fun onDataChannel(d: DataChannel) {}
            override fun onRenegotiationNeeded() {}
            override fun onTrack(t: RtpTransceiver) {
                (t.receiver.track() as? VideoTrack)?.addSink(sink)
            }
        }) ?: error("WebRTC unavailable")
        pc = p
        p.addTransceiver(
            MediaStreamTrack.MediaType.MEDIA_TYPE_VIDEO,
            RtpTransceiver.RtpTransceiverInit(RtpTransceiver.RtpTransceiverDirection.RECV_ONLY),
        )
        val d = p.createDataChannel("input", DataChannel.Init().apply { ordered = true })
        dc = d
        d.registerObserver(object : DataChannel.Observer {
            override fun onBufferedAmountChange(l: Long) {}
            override fun onStateChange() {}
            override fun onMessage(b: DataChannel.Buffer) {
                val bytes = ByteArray(b.data.remaining()).also { b.data.get(it) }
                val m = try { JSONObject(String(bytes)) } catch (_: Exception) { return }
                if (m.has("ack")) return onAck(m.optLong("ack"))
                val c = m.optJSONArray("cursor") ?: return
                onCursor(c.optDouble(0).toFloat(), c.optDouble(1).toFloat())
            }
        })

        val offer = await<SessionDescription> { obs -> p.createOffer(obs, MediaConstraints()) }
        await<Unit> { obs -> p.setLocalDescription(obs, offer) }
        // No trickle: the PC answers with everything at once.
        gathered.await(5, TimeUnit.SECONDS)
        val res = link.request(
            "rtc.offer",
            jsonOf("sdp" to p.localDescription.description, "monitor" to monitor, "fps" to 30, "max_w" to 2560, "bitrate" to 12_000_000),
            25_000,
        )
        await<Unit> { obs -> p.setRemoteDescription(obs, SessionDescription(SessionDescription.Type.ANSWER, res.getString("sdp"))) }
        return res
    }

    /** Waits for the connection to come up. */
    fun awaitConnected(ms: Long): Boolean = connected.await(ms, TimeUnit.MILLISECONDS)

    /** Sends `{op, args}` to the PC; false if the channel isn't open (use the link). */
    fun send(op: String, args: JSONObject): Boolean {
        val d = dc ?: return false
        if (stopped || d.state() != DataChannel.State.OPEN) return false
        val bytes = jsonOf("op" to op, "args" to args).toString().toByteArray()
        return try { d.send(DataChannel.Buffer(ByteBuffer.wrap(bytes), false)) } catch (_: Exception) { false }
    }

    /** Ends the session and lets go of the panel's video view. Blocking. */
    fun stop() {
        if (stopped) return
        stopped = true
        try { dc?.close() } catch (_: Exception) {}
        try { pc?.close() } catch (_: Exception) {}
        try { pc?.dispose() } catch (_: Exception) {}
        pc = null
        dc = null
        if (rendering) {
            rendering = false
            renderer.release()
        }
    }

    /** Runs a WebRTC call that reports through an SdpObserver, and waits. */
    private fun <T> await(call: (SdpObserver) -> Unit): T {
        val done = CountDownLatch(1)
        var result: Any? = null
        var error: String? = null
        call(object : SdpObserver {
            override fun onCreateSuccess(s: SessionDescription) { result = s; done.countDown() }
            override fun onSetSuccess() { result = Unit; done.countDown() }
            override fun onCreateFailure(e: String?) { error = e; done.countDown() }
            override fun onSetFailure(e: String?) { error = e; done.countDown() }
        })
        if (!done.await(10, TimeUnit.SECONDS)) error("WebRTC timed out")
        error?.let { error("WebRTC: $it") }
        @Suppress("UNCHECKED_CAST")
        return result as T
    }
}
