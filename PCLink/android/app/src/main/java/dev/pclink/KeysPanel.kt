package dev.pclink

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.widget.LinearLayout
import android.widget.TextView

/**
 * The PC's own keys under the screen. Every key is down for as long as a
 * finger is on it, several at once, so Ctrl+Shift+arrow or Alt+Tab work by
 * holding (see [KeyHolder] for taps on Ctrl, Alt, Shift and Win).
 */
class KeysPanel(
    ctx: Context,
    private val keys: KeyHolder,
    private val prefs: Prefs,
    /** Too much is still on its way to the PC: skip a repeat. */
    private val behind: () -> Boolean,
    private val onPhoneKeyboard: () -> Unit,
    private val onClose: () -> Unit,
) : LinearLayout(ctx) {
    /** BAR: one row of the keys a phone keyboard lacks, shown above it. */
    enum class Mode { HIDDEN, KEYS, BAR }

    /** One cell: what it says, how wide it is and what it does. */
    private class Cell(val label: String, val width: Float, val key: String? = null, val hint: String? = null, val action: (() -> Unit)? = null)

    var mode = Mode.HIDDEN
        private set
    private val modCaps = ArrayList<Pair<String, Cap>>()

    init {
        orientation = VERTICAL
        setBackgroundColor(Color.rgb(24, 24, 24))
        visibility = GONE
    }

    fun show(m: Mode) {
        if (m == mode) return
        stopRepeat()
        keys.cancel()
        mode = m
        build()
        visibility = if (m == Mode.HIDDEN) GONE else VISIBLE
    }

    /** Ctrl, Alt, Shift or Win changed: show it. */
    fun refresh() {
        for ((name, cap) in modCaps) cap.show(keys.mod(name))
    }

    override fun onConfigurationChanged(c: android.content.res.Configuration) {
        super.onConfigurationChanged(c)
        // Turned, or resized in split screen: other rows fit.
        stopRepeat()
        keys.cancel()
        build()
    }

    override fun onDetachedFromWindow() {
        stopRepeat()
        super.onDetachedFromWindow()
    }

    // ------------------------------------------------------------- layout

    private fun k(label: String, width: Float = 1f, key: String = label.lowercase()) = Cell(label, width, key)
    private fun gap(width: Float) = Cell("", width)
    private fun chars(s: String) = s.map { k(it.uppercase(), 1f, it.toString()) }
    private fun fs(r: IntRange) = r.map { k("F$it") }
    private fun mod(name: String, width: Float) = k(name.replaceFirstChar { it.uppercase() }, width, name)

    private val up = k("\u2191", 1f, "up")
    private val left = k("\u2190", 1f, "left")
    private val down = k("\u2193", 1f, "down")
    private val right = k("\u2192", 1f, "right")
    private fun back(w: Float) = k("\u232B", w, "backspace")
    private fun prtSc(w: Float) = k("PrtSc", w, "printscreen")
    private fun pgUp(w: Float) = k("PgUp", w, "pageup")
    private fun pgDn(w: Float) = k("PgDn", w, "pagedown")
    private fun ins(w: Float) = k("Ins", w, "insert")
    private fun del(w: Float) = k("Del", w, "delete")
    private fun cad(w: Float) = Cell("C-A-Del", w, hint = "Ctrl+Alt+Del") { keys.tap("delete", "ctrl", "alt") }
    private fun csr(w: Float) = Cell("C-S-R", w, hint = "Ctrl+Shift+R") {
        // This fixed chord must not pick up a held Alt or Win.
        keys.releaseAll()
        keys.tap("r", "ctrl", "shift")
    }
    private fun phone(w: Float) = Cell("\u2328", w, hint = "Phone keyboard", action = onPhoneKeyboard)
    private fun close(w: Float) = Cell("\u2715", w, hint = "Close the PC keys", action = onClose)
    private fun letters(w: Float) = Cell(if (withLetters()) "ABC \u25BE" else "ABC \u25B4", w, hint = "Letters and digits") {
        prefs.keysLetters = if (withLetters()) 0 else 1
        stopRepeat()
        keys.cancel()
        build()
    }

    /** Letters and digits too: the user's choice, or when the screen is tall enough. */
    private fun withLetters() = when (prefs.keysLetters) {
        0 -> false
        1 -> true
        else -> resources.configuration.screenHeightDp >= 500
    }

    /** Wide, like a laptop: 17 units, the arrows at the bottom right. */
    private fun wideFull() = listOf(
        listOf(k("Esc")) + fs(1..12) + prtSc(1f) + letters(1f) + phone(1f) + close(1f),
        chars("`1234567890-=") + back(2f) + ins(1f) + del(1f),
        listOf(k("Tab", 1.5f)) + chars("qwertyuiop[]") + k("\\", 1.5f) + k("Home") + pgUp(1f),
        listOf(cad(1.7f)) + chars("asdfghjkl;'") + k("Enter", 2.3f) + k("End") + pgDn(1f),
        listOf(mod("shift", 2.3f)) + chars("zxcvbnm,./") + mod("shift", 1.7f) + csr(1f) + up + gap(1f),
        listOf(mod("ctrl", 2f), mod("win", 2f), mod("alt", 2f), k("Space", 6f), mod("ctrl", 2f), left, down, right),
    )

    private fun wideCompact() = listOf(
        listOf(k("Esc")) + fs(1..12) + prtSc(1f) + letters(1f),
        listOf(k("Tab", 2f), ins(1.5f), del(1.5f), k("Home", 1.5f), k("End", 1.5f), pgUp(1.5f), pgDn(1.5f), back(2f), k("Enter", 2f)),
        listOf(mod("shift", 3f), cad(2.5f), csr(2.5f), phone(2.5f), close(2.5f), up, gap(1f)),
        listOf(mod("ctrl", 2.5f), mod("win", 2.5f), mod("alt", 2.5f), k("Space", 4.5f), left, down, right),
    )

    private fun tall(full: Boolean) = listOfNotNull(
        listOf(k("Esc")) + fs(1..6) + prtSc(1f) + letters(1f) + close(1f),
        listOf(k("Tab")) + fs(7..12) + ins(1f) + del(1f) + phone(1f),
        if (full) chars("1234567890") else null,
        if (full) chars("qwertyuiop") else null,
        if (full) chars("asdfghjkl") + back(1f) else null,
        if (full) chars("zxcvbnm,./") else null,
        if (full) chars("`-=[]\\;'") + k("Enter", 2f) else listOf(back(5f), k("Enter", 5f)),
        listOf(mod("shift", 2f), k("Home"), k("End"), pgUp(1f), pgDn(1f), cad(1f), gap(1f), up, csr(1f)),
        listOf(mod("ctrl", 1.7f), mod("win", 1.6f), mod("alt", 1.7f), k("Space", 2f), left, down, right),
    )

    private fun bar() = listOf(listOf(mod("ctrl", 1.3f), mod("shift", 1.3f), mod("alt", 1.3f), mod("win", 1.3f), k("Esc"), k("Tab"), del(1f), left, down, up, right))

    private fun build() {
        removeAllViews()
        modCaps.clear()
        if (mode == Mode.HIDDEN) return
        val c = resources.configuration
        val rows = when {
            mode == Mode.BAR -> bar()
            c.screenWidthDp >= 600 -> if (withLetters()) wideFull() else wideCompact()
            else -> tall(withLetters())
        }
        // Up to about half the screen, with keys a finger can hold: the last
        // two rows (arrows, Ctrl, Shift) are the biggest.
        val share = if (c.screenWidthDp >= 600) 0.5f else 0.45f
        val height = if (mode == Mode.BAR) 34f else (c.screenHeightDp * share / (rows.size + 0.5f)).coerceIn(29f, 50f)
        rows.forEachIndexed { i, row ->
            val h = if (mode == Mode.KEYS && i >= rows.size - 2) height * 1.25f else height
            addView(row(row), LayoutParams(LayoutParams.MATCH_PARENT, px(h)))
        }
        refresh()
    }

    private fun row(cells: List<Cell>) = LinearLayout(context).apply {
        orientation = HORIZONTAL
        isBaselineAligned = false
        weightSum = cells.fold(0f) { a, c -> a + c.width }
        for (c in cells) {
            val v = if (c.label.isEmpty()) View(context) else Cap(c).also { cap -> c.key?.let { if (it in KeyHolder.MODS) modCaps += it to cap } }
            addView(v, LayoutParams(0, LayoutParams.MATCH_PARENT, c.width).apply { val m = px(1.5f); setMargins(m, m, m, m) })
        }
    }

    private fun px(dp: Float) = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_DIP, dp, resources.displayMetrics).toInt()

    // ------------------------------------------------------------- repeat

    private val repeat = object : Runnable {
        override fun run() {
            if (keys.repeating == null) return
            if (!behind()) keys.repeat()
            postDelayed(this, REPEAT_MS)
        }
    }

    private fun startRepeat() {
        stopRepeat()
        postDelayed(repeat, REPEAT_DELAY_MS)
    }

    private fun stopRepeat() {
        removeCallbacks(repeat)
    }

    // ------------------------------------------------------------- one key

    /** A key. Android gives each finger to the key it landed on, so many can be down. */
    @SuppressLint("ViewConstructor")
    private inner class Cap(private val cell: Cell) : TextView(context) {
        private val face = GradientDrawable().apply { cornerRadius = px(6f).toFloat() }

        init {
            text = cell.label
            contentDescription = cell.hint ?: cell.label
            gravity = Gravity.CENTER
            isSingleLine = true
            setPadding(px(2f), 0, px(2f), 0)
            setTextColor(Color.WHITE)
            setAutoSizeTextTypeUniformWithConfiguration(7, 15, 1, TypedValue.COMPLEX_UNIT_SP)
            background = face
            isHapticFeedbackEnabled = true
            paint(KEY)
        }

        private fun paint(color: Int, edge: Int = 0) {
            face.setColor(color)
            face.setStroke(if (edge == 0) 0 else px(2f), edge)
        }

        fun show(m: KeyHolder.Mod) {
            typeface = if (m == KeyHolder.Mod.OFF) Typeface.DEFAULT else Typeface.DEFAULT_BOLD
            text = if (m == KeyHolder.Mod.LOCKED) "\uD83D\uDD12 ${cell.label}" else cell.label
            when (m) {
                KeyHolder.Mod.OFF -> paint(KEY)
                KeyHolder.Mod.HELD -> paint(DOWN)
                KeyHolder.Mod.LATCHED -> paint(KEY, ON)
                KeyHolder.Mod.LOCKED -> paint(ON)
            }
            stateDescription = when (m) {
                KeyHolder.Mod.LATCHED -> "on for the next key"
                KeyHolder.Mod.LOCKED -> "locked"
                else -> null
            }
        }

        @SuppressLint("ClickableViewAccessibility")
        override fun onTouchEvent(e: MotionEvent): Boolean {
            when (e.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    // The page swiper must not take the finger away.
                    parent?.requestDisallowInterceptTouchEvent(true)
                    performHapticFeedback(HapticFeedbackConstants.KEYBOARD_TAP)
                    paint(DOWN)
                    cell.key?.let {
                        keys.press(it)
                        if (it !in KeyHolder.MODS) startRepeat()
                    }
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    paint(KEY)
                    cell.key?.let { keys.release(it, lifted = e.actionMasked == MotionEvent.ACTION_UP) }
                    if (keys.repeating == null) stopRepeat()
                    if (e.actionMasked == MotionEvent.ACTION_UP) cell.action?.invoke()
                }
            }
            return true
        }
    }

    private companion object {
        const val REPEAT_DELAY_MS = 400L
        const val REPEAT_MS = 45L
        val KEY = Color.rgb(62, 62, 68)
        val DOWN = Color.rgb(120, 120, 132)
        val ON = Color.rgb(124, 77, 255)
    }
}
