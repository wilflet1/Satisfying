package dev.pclink

import android.app.Activity
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.SystemClock
import android.text.Editable
import android.text.InputType
import android.text.TextWatcher
import android.util.Base64
import android.view.GestureDetector
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.ScaleGestureDetector
import android.view.Surface
import android.view.TextureView
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * The live PC screen: a top row (keyboard, keys, monitor swap) over the
 * H.264 video. Used by [ScreenActivity] and by the last page of
 * [MainActivity]. The host calls [setActive] when the panel is on screen
 * and the app is in front; the stream only runs while active.
 *
 * Zoom is sharp: once a pinch or pan settles, the panel asks the PC for just
 * the visible part of the monitor (`screen.viewport`), so the same video size
 * carries more PC pixels. Each frame says which part of the monitor it shows
 * (`rect`), and the texture is placed over exactly that part.
 */
class ScreenPanel(private val activity: Activity) : LinearLayout(activity) {
    /** Which way the screen is travelling ("direct", "via server (UDP)", "via server"). */
    private val prefs = Prefs(activity)
    /** One-finger drag scrolls (like a phone app) instead of dragging the mouse. */
    /** "mouse" (left-button drag), "phone" (scrolls the page) or "pan" (moves the zoomed view). */
    @Volatile private var touchMode = prefs.touchMode.takeIf { it in listOf("mouse", "phone", "pan") } ?: "mouse"
    private fun touchLabel() = when (touchMode) {
        "phone" -> "\u2195 Scroll"
        "pan" -> "\u270B Pan"
        else -> "\uD83D\uDDB1 Mouse"
    }
    private val pathLabel = Ui.text(activity, "", 12f, muted = true).apply { setPadding(16, 0, 16, 0) }
    private val sender = Executors.newSingleThreadExecutor()
    /** Starts and stops go out one at a time, in order (a late start can't follow a stop). */
    private val control = Executors.newSingleThreadExecutor()
    private val frames = LinkedBlockingQueue<JSONObject>(30)
    @Volatile private var running = false
    @Volatile private var streamId = 0
    private var active = false
    private var link: Link? = null
    private var roi = false
    private var monitor = 0
    private var monitors = 1
    private var revision = 0
    private val view: ScreenView
    /** The WebRTC session while the screen comes that way (Settings: WebRTC). */
    @Volatile private var rtc: RtcView? = null
    /** Asks the decoder thread to let go of the video view (WebRTC draws into it). */
    @Volatile private var dropDecoder = false
    private val keys: EditText
    /** The PC's own keys (F1-F12, arrows, Ctrl...), each held as long as a finger is on it. */
    private val pcKeys: KeysPanel
    /** The keys that are down. */
    private val holder = KeyHolder(object : KeyHolder.Out {
        override val holds get() = LinkService.current?.holdsKeys == true
        override fun down(key: String) = input("kind" to "keydown", "key" to key)
        override fun up(key: String) = input("kind" to "keyup", "key" to key)
        override fun tap(key: String, mods: List<String>) = input("kind" to "key", "key" to key, "modifiers" to org.json.JSONArray(mods))
        override fun changed() = pcKeys.refresh()
    }) { SystemClock.uptimeMillis() }
    /** The left button is down on the PC (a drag). */
    private var dragging = false
    /** Taps and keys on their way to the PC: op and arguments. */
    private val pipe = InputPipe<Pair<String, JSONObject>>(
        sender,
        viaLink = { n, (op, args), again ->
            val l = LinkService.current
            // Only the connection the WebRTC session belongs to knows its numbers.
            if (l != null && !(again && l !== link)) l.post(op, args.put("n", n))
        },
        viaChannel = { n, (op, args) -> rtc?.send(op, args.put("n", n)) == true },
    )
    /** Twice a second while active: a dead channel, and what's still held. */
    private val beat = object : Runnable {
        private var odd = false
        override fun run() {
            pipe.check()
            followKeyboard()
            odd = !odd
            val held = holder.held()
            if (odd && (held.isNotEmpty() || dragging) && LinkService.current?.holdsKeys == true) {
                input("kind" to "hold", "keys" to org.json.JSONArray(held), "pointer" to dragging)
            }
            postDelayed(this, 500)
        }
    }
    private val swap: Button

    init {
        orientation = VERTICAL
        setBackgroundColor(Color.BLACK)
        keys = object : EditText(activity) {
            override fun onKeyDown(code: Int, e: KeyEvent): Boolean {
                if (code == KeyEvent.KEYCODE_DEL) { key("backspace"); return true }
                if (code == KeyEvent.KEYCODE_ENTER) { key("enter"); return true }
                return super.onKeyDown(code, e)
            }
        }.apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_ACTION_NONE
            setText(" ")
            alpha = 0f
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
                override fun onTextChanged(s: CharSequence?, a: Int, b: Int, c: Int) {}
                override fun afterTextChanged(e: Editable) {
                    // Keep one placeholder char so backspace always has something to delete.
                    val t = e.toString()
                    if (t == " ") return
                    if (t.isEmpty()) key("backspace") else t.removePrefix(" ").takeIf { it.isNotEmpty() }?.let { typed ->
                        when {
                            typed == "\n" -> key("enter")
                            // Ctrl/Alt/Shift/Win held above the keyboard: a shortcut (Ctrl+C...).
                            holder.anyMod && typed.length == 1 -> key(typed.lowercase())
                            else -> { input("kind" to "text", "text" to typed); holder.acted() }
                        }
                    }
                    removeTextChangedListener(this)
                    setText(" ")
                    setSelection(1)
                    addTextChangedListener(this)
                }
            })
        }
        swap = Ui.button(activity, "\uD83D\uDDA5 1") {
            if (monitors <= 1) { Ui.toast(activity, "The PC has one monitor"); return@button }
            monitor = (monitor + 1) % monitors
            savedMonitor = monitor
            view.reset()
            restart()
        }
        addView(Ui.grid(activity, listOf(
            // Phone keyboard <-> PC keys (F-keys, arrows, Ctrl...), like Chrome Remote Desktop.
            Ui.button(activity, "\u2328") { switchKeyboard() },
            Ui.button(activity, "Esc") { key("esc") },
            Ui.button(activity, "Tab") { key("tab") },
            Ui.button(activity, "Win") { key("win") },
            Ui.button(activity, "C-A-Del") { key("delete", "ctrl", "alt") },
            reloadShortcut(),
            swap,
            Ui.button(activity, touchLabel()) { b ->
                touchMode = when (touchMode) { "mouse" -> "phone"; "phone" -> "pan"; else -> "mouse" }
                prefs.touchMode = touchMode
                (b as android.widget.Button).text = touchLabel()
                Ui.toast(activity, when (touchMode) {
                    "phone" -> "One-finger drag scrolls"
                    "pan" -> "One-finger drag moves around the zoomed screen"
                    else -> "One-finger drag moves the mouse"
                })
            },
        ).onEach { it.slim() }, perRow = 8))
        addView(keys, LayoutParams(1, 1))
        view = ScreenView(activity)
        addView(view, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        pcKeys = KeysPanel(activity, holder, prefs, { pipe.backlog > 2 }, { showPhoneKeyboard() }, { closeSpecialKeys() })
        addView(pcKeys)
        Ui.fitSystemBars(this)
    }

    /** Streams while true; the host passes "visible, selected and in front". */
    fun setActive(on: Boolean) {
        if (on == active) return
        active = on
        if (on) {
            activity.window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            monitor = savedMonitor
            view.showPlaceholder()
            current = this
            running = true
            thread(name = "pclink-video") { decodeLoop() }
            post(beat)
            restart()
        } else {
            activity.window.clearFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            view.snapshot(force = true)
            removeCallbacks(beat)
            letGo()
            pcKeys.show(KeysPanel.Mode.HIDDEN)
            view.warn(null)
            pipe.useLink()
            if (current === this) current = null
            running = false
            frames.clear()
            val id = streamId
            streamId = 0
            rtc?.let { r -> control.execute { sent(); rtc = null; r.stop(); try { LinkService.current?.post("rtc.stop", JSONObject()) } catch (_: Exception) {} } }
            LinkService.current?.let { l -> control.execute { sent(); try { l.post("screen.stop", jsonOf("stream_id" to id)) } catch (_: Exception) {} } }
            activity.currentFocus?.let { activity.getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(it.windowToken, 0) }
        }
    }

    /** The connection changed (reconnect, relay switch): restart on the new one. */
    fun onLinkChanged() {
        if (active && LinkService.current != null && LinkService.current !== link) {
            // The PC let go of everything when the old connection closed.
            letGo()
            restart()
        }
    }

    /** Nothing stays down on the PC. */
    private fun letGo() {
        holder.releaseAll()
        if (dragging) view.endDrag()
    }

    /** Waits a moment for taps and keys to go out before the way there closes. */
    private fun sent() {
        try { sender.submit {}.get(1, TimeUnit.SECONDS) } catch (_: Exception) {}
    }

    /** What the PC says about our taps and keys (link reader thread). */
    private fun onInput(ev: String, data: JSONObject) {
        post {
            when (ev) {
                "input.state" -> view.warn(data.optString("text").takeIf { !data.optBoolean("ok", true) })
                // It let go of keys we still show (the connection stalled).
                "input.released" -> holder.releaseAll()
            }
        }
    }

    override fun dispatchApplyWindowInsets(insets: android.view.WindowInsets): android.view.WindowInsets {
        followKeyboard()
        return super.dispatchApplyWindowInsets(insets)
    }

    /**
     * The phone keyboard came or went: the row of PC keys above it follows.
     * Before Android 15 the window doesn't always pass that on, so [beat] looks too.
     */
    private fun followKeyboard() {
        if (!active) return
        val up = phoneKeyboardUp()
        if (up && keys.hasFocus() && pcKeys.mode == KeysPanel.Mode.HIDDEN) pcKeys.show(KeysPanel.Mode.BAR)
        if (!up && imeWasUp && pcKeys.mode == KeysPanel.Mode.BAR) closeKeys()
        imeWasUp = up
    }
    private var imeWasUp = false

    private fun closeKeys() {
        holder.releaseAll()
        pcKeys.show(KeysPanel.Mode.HIDDEN)
    }

    fun destroy() {
        setActive(false)
        sender.shutdown()
        control.shutdown()
    }

    private fun restart() {
        frames.clear()
        val id = (System.nanoTime().toInt() and 0x7fffffff).coerceAtLeast(1)
        streamId = id
        revision = 0
        val mon = monitor
        control.execute {
            if (streamId != id) return@execute
            try {
                val l = LinkService.await(activity.applicationContext)
                pipe.useLink()
                sent()
                link = l
                rtc?.let { r -> rtc = null; r.stop() }
                // Automatic: the direct connection carries the video itself; without
                // one, WebRTC; the server only when WebRTC can't connect either.
                val tryRtc = when (prefs.transport) {
                    "webrtc" -> true
                    "server" -> false
                    else -> l.path != "direct"
                }
                if (tryRtc && startRtc(l, mon, id)) return@execute
                if (streamId != id) return@execute
                val dm = resources.displayMetrics
                // The whole monitor at full 2K all the time: zooming in shows real PC
                // pixels everywhere at once, nothing to load. The slow HTTPS relay
                // can't carry that, so it stays light.
                val maxW = if (l.viaSlowRelay) maxOf(dm.widthPixels, dm.heightPixels).coerceIn(1280, 1600) else 2560
                val bitrate = when { l.viaSlowRelay -> 1_000_000; l.viaRelay -> 12_000_000; else -> 20_000_000 }
                val fps = if (l.viaSlowRelay) 15 else 30
                val res = l.request("screen.start", jsonOf("monitor" to mon, "max_w" to maxW, "fps" to fps, "bitrate" to bitrate, "stream_id" to id), 15_000)
                if (streamId != id) return@execute
                activity.runOnUiThread {
                    pathLabel.text = "Connection: ${l.path}"
                    monitors = res.optInt("monitors", 1).coerceAtLeast(1)
                    // An unplugged monitor falls back to the primary: follow what the PC chose.
                    monitor = res.optInt("monitor", monitor)
                    savedMonitor = monitor
                    // Over the relay a sharper crop costs a whole new keyframe on a slow
                    // link, so zooming there stays local (instant, no reloading).
                    // Always the whole monitor (no cropping to the zoomed part).
                    roi = false
                    swap.text = "\uD83D\uDDA5 ${monitor + 1}/$monitors"
                    view.setMonitorSize(res.optInt("source_w", res.optInt("w")), res.optInt("source_h", res.optInt("h")))
                    view.sendViewport(force = true)
                }
            } catch (e: Exception) {
                activity.runOnUiThread { if (active) Ui.toast(activity, e.message ?: "Screen unavailable") }
            }
        }
    }

    /**
     * The screen over WebRTC (on the control thread). False, with nothing
     * left running, when it can't connect: the caller uses the tunnel.
     */
    private fun startRtc(l: Link, mon: Int, id: Int): Boolean {
        // The decoder must let go of the video view first.
        dropDecoder = true
        val until = System.currentTimeMillis() + 1_000
        while (dropDecoder && running && System.currentTimeMillis() < until) Thread.sleep(20)
        val texture = view.texture ?: return false
        val r = RtcView(activity,
            onSize = { w, h -> post { view.show(Shown(w, h, 0f, 0f, 1f, 1f)) } },
            onCursor = { x, y -> post { view.pointAt(x, y, local = false) } },
            onAck = { n -> pipe.onAck(n) },
            onPath = { p -> post { pathLabel.text = "Connection: $p" } },
            onFailed = { post { if (active && rtc != null) { Ui.toast(activity, "WebRTC dropped: using the tunnel"); pipe.useLink(); rtc?.let { old -> rtc = null; control.execute { old.stop() } }; restart() } } },
        )
        try {
            val res = r.start(l, mon, texture)
            if (!r.awaitConnected(RtcView.CONNECT_MS) || streamId != id) error("no WebRTC connection")
            rtc = r
            pipe.useChannel(res.optBoolean("input_ack")) { l.request("ping", timeoutMs = 5_000) }
            activity.runOnUiThread {
                monitors = res.optInt("monitors", 1).coerceAtLeast(1)
                monitor = res.optInt("monitor", monitor)
                savedMonitor = monitor
                roi = false
                swap.text = "\uD83D\uDDA5 ${monitor + 1}/$monitors"
                if (pathLabel.text.isNullOrEmpty() || !pathLabel.text.contains("WebRTC")) pathLabel.text = "Connection: WebRTC"
                view.setMonitorSize(res.optInt("w"), res.optInt("h"))
            }
            return true
        } catch (e: Exception) {
            r.stop()
            try { l.post("rtc.stop", JSONObject()) } catch (_: Exception) {}
            activity.runOnUiThread { if (active && streamId == id) Ui.toast(activity, "WebRTC didn't connect: using the tunnel") }
            return false
        }
    }

    /** Frames from the PC (link reader thread): queue for the decoder and ack. */
    private fun onVideo(data: JSONObject) {
        val id = streamId
        if (data.has("stream_id") && data.optInt("stream_id") != id) return
        if (!frames.offer(data)) {
            // Decoder fell behind: drop the backlog and restart from a keyframe.
            frames.clear()
            LinkService.current?.event("screen.key", jsonOf("stream_id" to id))
        }
        LinkService.current?.event("screen.ack", jsonOf("seq" to data.optLong("seq"), "stream_id" to id))
    }

    private fun keyframe() = LinkService.current?.event("screen.key", jsonOf("stream_id" to streamId))

    /** What a decoded frame shows: its size and the part of the monitor (0..1). */
    private data class Shown(val w: Int, val h: Int, val x: Float, val y: Float, val rw: Float, val rh: Float,
                             val cx: Float = -1f, val cy: Float = -1f)

    private fun decodeLoop() {
        var codec: MediaCodec? = null
        var size = 0 to 0
        var pts = 0L
        val shown = java.util.concurrent.ConcurrentHashMap<Long, Shown>()
        val info = MediaCodec.BufferInfo()
        fun release() {
            try { codec?.stop() } catch (_: Exception) {}
            try { codec?.release() } catch (_: Exception) {}
            codec = null
            shown.clear()
        }
        fun drain(c: MediaCodec, timeoutUs: Long) {
            var wait = timeoutUs
            while (true) {
                val out = c.dequeueOutputBuffer(info, wait)
                if (out >= 0) {
                    // Place the texture for this frame as it goes on screen.
                    shown.remove(info.presentationTimeUs)?.let { s -> post { view.show(s) } }
                    c.releaseOutputBuffer(out, true)
                } else if (out != MediaCodec.INFO_OUTPUT_FORMAT_CHANGED && out != MediaCodec.INFO_OUTPUT_BUFFERS_CHANGED) break
                wait = 0
            }
        }
        while (running) {
            if (dropDecoder) { release(); size = 0 to 0; dropDecoder = false }
            val f = frames.poll(200, TimeUnit.MILLISECONDS) ?: continue
            val surface = view.surface ?: continue
            val w = f.optInt("w")
            val h = f.optInt("h")
            val r = f.optJSONObject("rect")
            val cur = f.optJSONArray("cursor")
            val s = Shown(w, h,
                r?.optDouble("x", 0.0)?.toFloat() ?: 0f, r?.optDouble("y", 0.0)?.toFloat() ?: 0f,
                r?.optDouble("w", 1.0)?.toFloat() ?: 1f, r?.optDouble("h", 1.0)?.toFloat() ?: 1f,
                cur?.optDouble(0, -1.0)?.toFloat() ?: -1f, cur?.optDouble(1, -1.0)?.toFloat() ?: -1f)
            try {
                if (codec == null || size != w to h) {
                    release()
                    size = w to h
                    codec = MediaCodec.createDecoderByType("video/avc").apply {
                        val fmt = MediaFormat.createVideoFormat("video/avc", w, h).apply {
                            // Show each frame as soon as it's decoded instead of
                            // holding a few back (that froze still screens).
                            setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                            setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
                        }
                        configure(fmt, surface, null, 0)
                        start()
                    }
                    keyframe()
                }
                val c = codec!!
                val bytes = Base64.decode(f.getString("data"), Base64.DEFAULT)
                drain(c, 0)
                val idx = c.dequeueInputBuffer(100_000)
                if (idx >= 0) {
                    c.getInputBuffer(idx)!!.apply { clear(); put(bytes) }
                    shown[pts] = s
                    c.queueInputBuffer(idx, 0, bytes.size, pts, 0)
                    pts += 33_333
                } else {
                    // Dropping a frame breaks the ones after it: resync.
                    keyframe()
                }
                // Give the decoder a moment so this frame shows now, not with the next one.
                drain(c, 15_000)
            } catch (e: Exception) {
                release()
                keyframe()
            }
        }
        release()
    }

    private fun input(vararg pairs: Pair<String, Any?>) {
        pipe.send("input" to jsonOf(*pairs))
    }

    private fun key(key: String, vararg mods: String) {
        // Whatever is held on the PC keys goes with it.
        holder.tap(key, *mods)
    }

    private fun imm() = activity.getSystemService(InputMethodManager::class.java)

    /** The phone keyboard is on screen (from the window insets where Android says). */
    private fun phoneKeyboardUp(): Boolean {
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            rootWindowInsets?.let { return it.isVisible(android.view.WindowInsets.Type.ime()) }
        }
        return view.keyboardUp
    }

    /** Back: closes the PC keys if they're open. True when it did. */
    fun closeSpecialKeys(): Boolean {
        if (pcKeys.mode != KeysPanel.Mode.KEYS) return false
        closeKeys()
        return true
    }

    private fun showPhoneKeyboard() {
        // Ctrl & co. tapped on the PC keys stay on for what's typed next.
        pcKeys.show(KeysPanel.Mode.BAR)
        keys.requestFocus()
        imm().showSoftInput(keys, 0)
        // No keyboard came up (or a real one is attached): no row for it either.
        postDelayed({ if (pcKeys.mode == KeysPanel.Mode.BAR && !phoneKeyboardUp()) closeKeys() }, 3_000)
    }

    /**
     * The keyboard button: phone keyboard first; pressed while it's up, it
     * swaps to the PC keys; pressed on the PC keys, back to the phone keyboard.
     */
    private fun switchKeyboard() {
        when {
            pcKeys.mode == KeysPanel.Mode.KEYS -> showPhoneKeyboard()
            phoneKeyboardUp() -> {
                pcKeys.show(KeysPanel.Mode.KEYS)
                imm().hideSoftInputFromWindow(keys.windowToken, 0)
            }
            else -> showPhoneKeyboard()
        }
    }

    private fun reloadShortcut() = Ui.button(activity, "C-S-R") {
        // This fixed chord must not pick up a held Alt or Win.
        holder.releaseAll()
        key("r", "ctrl", "shift")
    }.apply {
        contentDescription = "Ctrl+Shift+R"
        tooltipText = contentDescription
        setAutoSizeTextTypeUniformWithConfiguration(8, 12, 1, android.util.TypedValue.COMPLEX_UNIT_SP)
    }

    /** Top-bar button: as short as the text allows. */
    private fun android.view.View.slim() {
        (this as? Button)?.apply {
            minHeight = 0; minimumHeight = 0; minWidth = 0; minimumWidth = 0
            textSize = 12f
            isSingleLine = true; isAllCaps = false
            setAutoSizeTextTypeUniformWithConfiguration(8, 12, 1, android.util.TypedValue.COMPLEX_UNIT_SP)
            setPadding(0, Ui.dp(context, 2), 0, Ui.dp(context, 2))
        }
    }

    private fun pointer(action: String, fx: Float, fy: Float, dy: Int = 0) {
        // Show the pointer where the finger is right away; the PC's own
        // position takes over again once the video catches up.
        if (action != "scroll") view.pointAt(fx, fy, local = true)
        // `hold`: we keep telling the PC the button is down, so it may let go when we go quiet.
        val msg = "screen.pointer" to jsonOf("monitor" to monitor, "x" to fx, "y" to fy, "action" to action, "dy" to dy, "hold" to true)
        if (action == "move") return pipe.sendLatest(msg)
        pipe.send(msg)
        if (action == "down" || action == "up") dragging = action == "down"
        // Ctrl+click and the like: a tapped Ctrl was for this click.
        if (action != "down" && action != "scroll") holder.acted()
    }

    /**
     * Shows the video with zoom/pan and turns touches into pointer actions.
     * Zoom and pan are kept in whole-monitor terms ([mw] x [mh] PC pixels),
     * independent of which part of the monitor the current frame carries.
     */
    private inner class ScreenView(ctx: Context) : FrameLayout(ctx) {
        private val tex = TextureView(ctx)
        @Volatile var surface: Surface? = null
            private set
        /** The video view's texture, for WebRTC to draw into. */
        val texture: SurfaceTexture? get() = tex.surfaceTexture
        private var mw = 0
        private var mh = 0
        private var frame: Shown? = null
        private var scale = 1f
        private var tx = 0f
        private var ty = 0f
        /** Left button held on the PC: a one-finger drag in progress. */
        private var pressed = false
        /** One finger held still past the long-press time: right click on release. */
        private var held = false
        /** A second finger joined this gesture: it's zoom/pan/scroll, not mouse. */
        private var multi = false
        private var holdX = 0f
        private var holdY = 0f
        private val slop = android.view.ViewConfiguration.get(ctx).scaledTouchSlop
        private var scrollAcc = 0f
        /** Where the last touch began (view coordinates): kept above the keyboard. */
        private var lastTouchY = -1f
        private var lastSent: List<Int>? = null
        private val settle = Runnable { saveView(); sendViewport() }
        /**
         * A still picture under the video: shown at once on opening (no black
         * screen while the stream starts) and covering areas the current video
         * crop doesn't, so panning never shows black.
         */
        private val under = android.widget.ImageView(ctx).apply { scaleType = android.widget.ImageView.ScaleType.FIT_XY }
        private var underRect: FloatArray? = null
        private var lastSnapshot = 0L
        /** Zoom to restore once the monitor size is known. */
        private var restore: FloatArray? = null
        /** Zoom and pan when the keyboard opened: put back when it closes. */
        private var beforeKeyboard: FloatArray? = null
        /** Phone pixels per PC pixel while a keyboard is open, whatever its height. */
        private var keyboardZoom = 1f
        /** The phone keyboard (or anything else) has shortened the view. */
        val keyboardUp: Boolean get() = beforeKeyboard != null
        init {
            addView(under, LayoutParams(0, 0))
            addView(tex, LayoutParams(1, 1))
            tex.pivotX = 0f
            tex.pivotY = 0f
            tex.surfaceTextureListener = object : TextureView.SurfaceTextureListener {
                override fun onSurfaceTextureAvailable(st: SurfaceTexture, w: Int, h: Int) { surface = Surface(st) }
                override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, w: Int, h: Int) {}
                override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean { surface?.release(); surface = null; return true }
                override fun onSurfaceTextureUpdated(st: SurfaceTexture) {}
            }
        }

        /** Why taps and keys do nothing, over the top of the picture. */
        private val warning = Ui.text(ctx, "", 14f, bold = true).apply {
            val p = Ui.dp(ctx, 10)
            setPadding(p, p, p, p)
            setTextColor(Color.WHITE)
            background = android.graphics.drawable.GradientDrawable().apply { setColor(Color.rgb(176, 32, 48)); cornerRadius = p.toFloat() }
            accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE
            visibility = GONE
        }
        private var warnedAt = 0L
        private val unwarn = Runnable { warning.visibility = GONE }

        fun warn(text: String?) {
            removeCallbacks(unwarn)
            if (text != null) {
                if (warning.parent == null) addView(warning, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT, android.view.Gravity.TOP or android.view.Gravity.CENTER_HORIZONTAL).apply { topMargin = Ui.dp(context, 8) })
                warning.text = text
                warning.bringToFront()
                if (warning.visibility != VISIBLE) warnedAt = SystemClock.uptimeMillis()
                warning.visibility = VISIBLE
            } else {
                // Long enough to read, also when it lasted a moment.
                postDelayed(unwarn, (warnedAt + 4_000 - SystemClock.uptimeMillis()).coerceAtLeast(0))
            }
        }

        /** The finger is as good as gone: button up where it was last. */
        fun endDrag() {
            pressed = false
            held = false
            pointer("up", ptrX.coerceIn(0f, 1f), ptrY.coerceIn(0f, 1f))
        }

        fun setMonitorSize(w: Int, h: Int) {
            if (w <= 0 || h <= 0) return
            if (w == mw && h == mh && restore == null) return
            mw = w; mh = h
            monitorAspect = w.toFloat() / h
            restoreView()
            apply()
        }

        /** Opening: show the latest picture right away and come back to the saved zoom. */
        fun showPlaceholder() {
            restore = savedView
            lastPicture?.let { (bmp, rect) ->
                under.setImageBitmap(bmp)
                underRect = rect
                // Until the PC says, assume the picture's shape is the monitor's.
                if (mw == 0) { mw = (bmp.width / rect[2]).toInt(); mh = (bmp.height / rect[3]).toInt() }
            }
            restoreView()
            apply()
        }

        private fun restoreView() {
            val r = restore ?: return
            if (mw == 0 || width == 0) return
            restore = null
            val f = fit()
            // The saved part fills the view: as much zoom as its narrower side allows.
            scale = minOf(width / (r[2] * mw * f), height / (r[3] * mh * f)).coerceIn(1f, MAX_ZOOM)
            val s = f * scale
            tx = width / 2f - (r[0] + r[2] / 2) * mw * s
            ty = height / 2f - (r[1] + r[3] / 2) * mh * s
        }

        /** A decoded frame is going on screen: fit the texture to its part of the monitor. */
        fun show(s: Shown) {
            if (mw == 0) { mw = (s.w / s.rw).toInt(); mh = (s.h / s.rh).toInt() }
            val old = frame
            frame = s
            if (old == null || old.w != s.w || old.h != s.h) tex.layoutParams = LayoutParams(s.w, s.h)
            place()
            if (s.cx >= 0f) pointAt(s.cx, s.cy, local = false)
        }

        /** The mouse pointer, drawn on the phone (the video has none). */
        private val arrow by lazy { object : android.view.View(context) {
            private val fill = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE }
            private val edge = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.BLACK; style = Paint.Style.STROKE; strokeWidth = 2f }
            private val d = resources.displayMetrics.density
            private val path = android.graphics.Path().apply {
                moveTo(0f, 0f); lineTo(0f, 17f * d); lineTo(4.5f * d, 13f * d); lineTo(7.5f * d, 19.5f * d)
                lineTo(10f * d, 18.5f * d); lineTo(7f * d, 12f * d); lineTo(12.5f * d, 12f * d); close()
            }
            override fun onDraw(c: Canvas) { c.drawPath(path, fill); c.drawPath(path, edge) }
        }.apply { visibility = INVISIBLE } }
        private var ptrX = -1f
        private var ptrY = -1f
        private var localUntil = 0L

        fun pointAt(fx: Float, fy: Float, local: Boolean) {
            val now = SystemClock.uptimeMillis()
            if (local) localUntil = now + 600 else if (now < localUntil) return
            ptrX = fx; ptrY = fy
            placePointer()
        }

        private fun placePointer() {
            if (ptrX < 0f || mw == 0) return
            if (arrow.parent == null) {
                val d = resources.displayMetrics.density
                addView(arrow, LayoutParams((14 * d).toInt(), (21 * d).toInt()))
            }
            val s = fit() * scale
            arrow.translationX = tx + ptrX * mw * s
            arrow.translationY = ty + ptrY * mh * s
            arrow.visibility = VISIBLE
        }

        /** Keeps a copy of a whole-monitor frame as the picture underneath (every 2 s at most). */
        fun snapshot(force: Boolean = false) {
            val f = frame ?: return
            val now = SystemClock.uptimeMillis()
            if (!force && now - lastSnapshot < 2000) return
            lastSnapshot = now
            if (!tex.isAvailable) return
            val w = minOf(f.w, 1280)
            val bmp = try { tex.getBitmap(w, (w.toLong() * f.h / f.w).toInt().coerceAtLeast(1)) } catch (_: Exception) { null } ?: return
            val rect = floatArrayOf(f.x, f.y, f.rw, f.rh)
            lastPicture = bmp to rect
            // Only a whole-monitor frame is useful underneath a crop.
            if (f.rw >= 0.99f && f.rh >= 0.99f) {
                under.setImageBitmap(bmp)
                underRect = rect
                placeUnder()
            }
        }

        /** Remembers the visible part of the monitor for next time and for the widget. */
        private fun saveView() {
            if (mw == 0 || width == 0) return
            if (scale <= 1.05f) { savedView = null; return }
            val s = fit() * scale
            val x0 = (-tx / (mw * s)).coerceIn(0f, 1f)
            val y0 = (-ty / (mh * s)).coerceIn(0f, 1f)
            val x1 = ((width - tx) / (mw * s)).coerceIn(0f, 1f)
            val y1 = ((height - ty) / (mh * s)).coerceIn(0f, 1f)
            savedView = floatArrayOf(x0, y0, x1 - x0, y1 - y0)
        }

        fun reset() {
            scale = 1f; tx = 0f; ty = 0f
            lastSent = null
            frame = null
            savedView = null
            restore = null
            under.setImageDrawable(null)
            underRect = null
            mw = 0; mh = 0
            apply()
        }

        override fun onSizeChanged(w: Int, h: Int, ow: Int, oh: Int) {
            // Same width, shorter: the keyboard opened. Taller again: it closed,
            // so go back to exactly the view from before it opened.
            if (w == ow && mw > 0 && beforeKeyboard?.let { h < it[3] } == true) {
                // Still sliding, or another keyboard: keep the same on-screen zoom.
                scale = (keyboardZoom / fit()).coerceIn(1f, MAX_ZOOM)
                apply()
                return
            }
            if (w == ow && oh > 0 && h < oh && beforeKeyboard == null) {
                beforeKeyboard = floatArrayOf(scale, tx, ty, oh.toFloat())
                if (mw > 0) {
                    // Stay exactly as zoomed in as before: the shorter view would
                    // otherwise shrink the fit (in landscape) and with it the zoom.
                    val oldFit = minOf(ow / mw.toFloat(), oh / mh.toFloat())
                    keyboardZoom = scale * oldFit
                    scale = (keyboardZoom / fit()).coerceIn(1f, MAX_ZOOM)
                    // Keep the spot last touched (usually the text box) in view,
                    // a little above the keyboard.
                    val y = if (lastTouchY >= 0f) lastTouchY else oh / 2f
                    val target = minOf(y, h * 0.6f)
                    ty += target - y
                    apply()
                    removeCallbacks(settle)
                    postDelayed(settle, 150)
                    return
                }
            } else if (w == ow && h > oh) {
                beforeKeyboard?.takeIf { h >= it[3] }?.let { b ->
                    scale = b[0]; tx = b[1]; ty = b[2]
                    beforeKeyboard = null
                    apply()
                    removeCallbacks(settle)
                    postDelayed(settle, 150)
                    return
                }
            } else if (w != ow) beforeKeyboard = null
            restoreView()
            apply()
        }

        private fun fit() = if (mw == 0) 1f else minOf(width / mw.toFloat(), height / mh.toFloat())

        private fun apply() {
            if (mw == 0) return
            scale = scale.coerceIn(1f, MAX_ZOOM)
            val s = fit() * scale
            val w = mw * s
            val h = mh * s
            tx = if (w <= width) (width - w) / 2 else tx.coerceIn(width - w, 0f)
            ty = if (h <= height) (height - h) / 2 else ty.coerceIn(height - h, 0f)
            placeUnder()
            place()
            placePointer()
        }

        private fun placeUnder() {
            val r = underRect ?: return
            val d = under.drawable ?: return
            if (mw == 0) return
            val s = fit() * scale
            val bw = d.intrinsicWidth.coerceAtLeast(1)
            val bh = d.intrinsicHeight.coerceAtLeast(1)
            if (under.layoutParams.width != bw || under.layoutParams.height != bh) under.layoutParams = LayoutParams(bw, bh)
            under.pivotX = 0f; under.pivotY = 0f
            under.scaleX = r[2] * mw * s / bw
            under.scaleY = r[3] * mh * s / bh
            under.translationX = tx + r[0] * mw * s
            under.translationY = ty + r[1] * mh * s
        }

        private fun place() {
            val f = frame ?: return
            if (mw == 0) return
            val s = fit() * scale
            tex.scaleX = f.rw * mw * s / f.w
            tex.scaleY = f.rh * mh * s / f.h
            tex.translationX = tx + f.x * mw * s
            tex.translationY = ty + f.y * mh * s
        }

        /** After a gesture settles, ask the PC for the visible part (plus a margin) only. */
        fun sendViewport(force: Boolean = false) {
            if (!roi || mw == 0 || streamId == 0) return
            val s = fit() * scale
            var x0 = 0f; var y0 = 0f; var x1 = 1f; var y1 = 1f
            if (scale > 1.05f) {
                x0 = -tx / (mw * s); x1 = (width - tx) / (mw * s)
                y0 = -ty / (mh * s); y1 = (height - ty) / (mh * s)
                val mx = (x1 - x0) * 0.15f
                val my = (y1 - y0) * 0.15f
                x0 = (x0 - mx).coerceIn(0f, 1f); x1 = (x1 + mx).coerceIn(0f, 1f)
                y0 = (y0 - my).coerceIn(0f, 1f); y1 = (y1 + my).coerceIn(0f, 1f)
            }
            val key = listOf(x0, y0, x1, y1).map { (it * 100).toInt() }
            if (!force && key == lastSent) return
            lastSent = key
            val l = LinkService.current ?: return
            val args = jsonOf("stream_id" to streamId, "revision" to ++revision,
                "x" to x0, "y" to y0, "w" to (x1 - x0), "h" to (y1 - y0))
            control.execute { try { l.request("screen.viewport", args, 5_000) } catch (_: Exception) {} }
        }

        private fun moved() {
            apply()
            keyboardZoom = fit() * scale
            removeCallbacks(settle)
            postDelayed(settle, 150)
        }

        /** View point -> monitor fraction (0..1). */
        private fun frac(x: Float, y: Float): Pair<Float, Float>? {
            if (mw == 0) return null
            val s = fit() * scale
            return ((x - tx) / s / mw).coerceIn(0f, 1f) to ((y - ty) / s / mh).coerceIn(0f, 1f)
        }

        private fun act(action: String, e: MotionEvent) {
            frac(e.x, e.y)?.let { (fx, fy) -> pointer(action, fx, fy) }
        }

        private val scaler = ScaleGestureDetector(ctx, object : ScaleGestureDetector.SimpleOnScaleGestureListener() {
            override fun onScale(d: ScaleGestureDetector): Boolean {
                val ns = (scale * d.scaleFactor).coerceIn(1f, MAX_ZOOM)
                val k = ns / scale
                tx = d.focusX - (d.focusX - tx) * k
                ty = d.focusY - (d.focusY - ty) * k
                scale = ns
                moved()
                return true
            }
        })

        private val gestures = GestureDetector(ctx, object : GestureDetector.SimpleOnGestureListener() {
            override fun onSingleTapConfirmed(e: MotionEvent): Boolean { act("click", e); return true }
            override fun onDoubleTap(e: MotionEvent): Boolean { act("double", e); return true }
            override fun onLongPress(e: MotionEvent) {
                // Held still: a right click when the finger lifts (or a drag if it moves).
                if (multi || pressed) return
                held = true
                holdX = e.x; holdY = e.y
                performHapticFeedback(android.view.HapticFeedbackConstants.LONG_PRESS)
            }
            override fun onScroll(e1: MotionEvent?, e2: MotionEvent, dx: Float, dy: Float): Boolean {
                if (multi || e2.pointerCount >= 2) {
                    if (!scaler.isInProgress) {
                        // Two-finger vertical swipe scrolls the PC (one notch per 40 px).
                        scrollAcc += dy
                        val notches = (scrollAcc / 40).toInt()
                        if (notches != 0) {
                            scrollAcc -= notches * 40
                            frac(e2.x, e2.y)?.let { (fx, fy) -> pointer("scroll", fx, fy, -notches) }
                        }
                    }
                    tx -= dx; ty -= dy
                    moved()
                    return true
                }
                if (touchMode == "pan") {
                    // Move around the zoomed-in screen, like a photo.
                    tx -= dx; ty -= dy
                    moved()
                    return true
                }
                if (touchMode == "phone") {
                    // Like a phone app: the page follows the finger. One wheel
                    // notch per ~40 px at fit, finer as you zoom in.
                    scrollAcc += dy
                    val step = 40f * scale
                    val notches = (scrollAcc / step).toInt()
                    if (notches != 0) {
                        scrollAcc -= notches * step
                        // The page follows the finger: drag down, see what's above.
                        frac(e2.x, e2.y)?.let { (fx, fy) -> pointer("scroll", fx, fy, notches) }
                    }
                    return true
                }
                // One finger moving: left-button drag on the PC, from where it landed.
                if (!pressed) {
                    pressed = true
                    frac(e1?.x ?: e2.x, e1?.y ?: e2.y)?.let { (fx, fy) -> pointer("down", fx, fy) }
                }
                return true // the move itself goes out from onTouchEvent
            }
        })

        override fun onTouchEvent(e: MotionEvent): Boolean {
            // Never let a parent (the page swiper) take these touches.
            parent?.requestDisallowInterceptTouchEvent(true)
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> { multi = false; held = false; pressed = false; lastTouchY = e.y }
                MotionEvent.ACTION_POINTER_DOWN -> {
                    // A second finger: end any mouse action and treat it as zoom/pan.
                    multi = true
                    held = false
                    if (pressed) { act("up", e); pressed = false }
                }
                MotionEvent.ACTION_MOVE -> if (held && !multi && kotlin.math.hypot(e.x - holdX, e.y - holdY) > slop) {
                    // Held, then moved: drag from where the hold began.
                    held = false
                    pressed = true
                    frac(holdX, holdY)?.let { (fx, fy) -> pointer("down", fx, fy) }
                }
            }
            scaler.onTouchEvent(e)
            gestures.onTouchEvent(e)
            if (pressed && e.actionMasked == MotionEvent.ACTION_MOVE && !multi) act("move", e)
            when (e.actionMasked) {
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    when {
                        pressed -> act("up", e)
                        held && e.actionMasked == MotionEvent.ACTION_UP -> frac(holdX, holdY)?.let { (fx, fy) -> pointer("right", fx, fy) }
                    }
                    pressed = false
                    held = false
                    scrollAcc = 0f
                }
            }
            return true
        }
    }

    companion object {
        /** How far a pinch can zoom in (times the whole-monitor fit). */
        const val MAX_ZOOM = 30f
        @Volatile private var current: ScreenPanel? = null


        /** A live view is on screen right now (the widget needn't refresh). */
        val isStreaming: Boolean get() = current != null

        /**
         * Where the user was zoomed: the visible part of the monitor (x, y, w, h,
         * 0..1), or null for the whole monitor. Kept across visits, and the
         * home-screen widget shows the same part.
         */
        @Volatile var savedView: FloatArray? = null
        @Volatile var savedMonitor = 0
        /** The shown monitor's width / height (2560 x 1440 here until the PC says). */
        @Volatile var monitorAspect = 16f / 9

        /** The latest picture of the PC (from the widget or the stream) and the part of the monitor it shows. */
        @Volatile var lastPicture: Pair<android.graphics.Bitmap, FloatArray>? = null

        /** `screen.video` events from the PC. */
        fun dispatch(data: JSONObject) {
            current?.onVideo(data)
        }

        /** `input.*` events from the PC; false when no live screen is open. */
        fun dispatchInput(ev: String, data: JSONObject): Boolean {
            current?.onInput(ev, data) ?: return false
            return true
        }
    }
}
