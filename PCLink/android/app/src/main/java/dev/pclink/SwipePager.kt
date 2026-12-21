package dev.pclink

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import android.view.MotionEvent
import android.view.VelocityTracker
import android.view.View
import android.view.ViewConfiguration
import android.widget.FrameLayout
import kotlin.math.abs

/**
 * Two pages side by side: the home screen and the PC screen to its right.
 * Swipe left on home to reach the PC screen. Once there, swiping is locked
 * (every touch goes to the PC); only Back ([back]) returns to home.
 */
class SwipePager(ctx: Context, private val home: View, private val screen: View) : FrameLayout(ctx) {
    var page = 0
        private set
    var onPageChanged: (Int) -> Unit = {}
    private val slop = ViewConfiguration.get(ctx).scaledTouchSlop
    private var downX = 0f
    private var downY = 0f
    private var dragging = false
    private var velocity: VelocityTracker? = null

    init {
        addView(home, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        addView(screen, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
    }

    override fun onSizeChanged(w: Int, h: Int, ow: Int, oh: Int) = layoutPages(if (page == 0) 0f else -w.toFloat())

    private fun layoutPages(offset: Float) {
        home.translationX = offset
        screen.translationX = offset + width
        screen.visibility = if (offset == 0f) View.INVISIBLE else View.VISIBLE
    }

    fun show(p: Int, animate: Boolean = true) {
        val target = if (p == 0) 0f else -width.toFloat()
        val changed = p != page
        page = p
        if (animate && width > 0) {
            screen.visibility = View.VISIBLE
            home.animate().translationX(target).setDuration(220).start()
            screen.animate().translationX(target + width).setDuration(220)
                .withEndAction { if (page == 0) screen.visibility = View.INVISIBLE }.start()
        } else {
            layoutPages(target)
        }
        if (changed) onPageChanged(p)
    }

    /** Back: from the PC screen to home. False when already home. */
    fun back(): Boolean {
        if (page == 0) return false
        show(0)
        return true
    }

    override fun onInterceptTouchEvent(e: MotionEvent): Boolean {
        if (page != 0) return false // Locked on the PC screen.
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> { downX = e.x; downY = e.y; dragging = false }
            MotionEvent.ACTION_MOVE -> {
                val dx = e.x - downX
                val dy = e.y - downY
                // Only a clearly horizontal leftward swipe starts a page change.
                if (dx < -slop && abs(dx) > 2 * abs(dy)) {
                    dragging = true
                    downX = e.x
                    velocity = VelocityTracker.obtain()
                    return true
                }
            }
        }
        return false
    }

    override fun onTouchEvent(e: MotionEvent): Boolean {
        if (!dragging) return page == 0 && e.actionMasked == MotionEvent.ACTION_DOWN
        velocity?.addMovement(e)
        val dx = (e.x - downX).coerceIn(-width.toFloat(), 0f)
        when (e.actionMasked) {
            MotionEvent.ACTION_MOVE -> {
                home.translationX = dx
                screen.translationX = dx + width
                screen.visibility = View.VISIBLE
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                velocity?.computeCurrentVelocity(1000)
                val vx = velocity?.xVelocity ?: 0f
                velocity?.recycle(); velocity = null
                dragging = false
                show(if (e.actionMasked == MotionEvent.ACTION_UP && (dx < -width / 3f || vx < -1500)) 1 else 0)
            }
        }
        return true
    }
}

/**
 * The "PC screen page" setting: the page itself, its Quick Settings tile and
 * an ongoing notification reminding that it's on.
 */
object ScreenPage {
    private const val NOTIF_ID = 7301
    const val ACTION_OFF = "dev.pclink.SCREEN_PAGE_OFF"
    const val ACTION_ON = "dev.pclink.SCREEN_PAGE_ON"
    const val EXTRA_OPEN = "open_screen_page"
    /** Opened by tapping the home-screen widget: Back returns to the home screen. */
    const val EXTRA_FROM_WIDGET = "from_widget"

    fun isOn(ctx: Context) = Prefs(ctx).screenPage

    fun set(ctx: Context, on: Boolean) {
        Prefs(ctx).screenPage = on
        refresh(ctx)
        TileService.requestListeningState(ctx, ComponentName(ctx, ScreenTile::class.java))
        ScreenWidget.kick(ctx)
        listeners.forEach { it() }
    }

    /** Called when the app starts and on any change: shows or clears the reminder. */
    fun refresh(ctx: Context) {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        if (!isOn(ctx)) { nm.cancel(NOTIF_ID); return }
        val open = PendingIntent.getActivity(ctx, 7301,
            Intent(ctx, MainActivity::class.java).putExtra(EXTRA_OPEN, true).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val off = PendingIntent.getBroadcast(ctx, 7302,
            Intent(ctx, ScreenPageReceiver::class.java).setAction(ACTION_OFF),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val n = Notification.Builder(ctx, App.CH_LINK)
            .setSmallIcon(android.R.drawable.ic_menu_view)
            .setContentTitle("PC screen page is on")
            .setContentText("Your PC's screen is on your home-screen widget and PCLink's last page.")
            .setOngoing(true)
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, "Turn off", off).build())
            .build()
        nm.notify(NOTIF_ID, n)
    }

    /** UI callbacks (main thread) when the setting changes. */
    val listeners = java.util.concurrent.CopyOnWriteArrayList<() -> Unit>()
}

/** "Turn off" in the reminder notification. */
class ScreenPageReceiver : BroadcastReceiver() {
    override fun onReceive(c: Context, i: Intent) {
        when (i.action) {
            ScreenPage.ACTION_OFF -> ScreenPage.set(c, false)
            ScreenPage.ACTION_ON -> ScreenPage.set(c, true)
        }
    }
}

/** Quick Settings tile: turn the PC screen page on and off. */
class ScreenTile : TileService() {
    override fun onStartListening() = refresh()

    private fun refresh() {
        qsTile?.apply {
            state = if (ScreenPage.isOn(this@ScreenTile)) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
            updateTile()
        }
    }

    override fun onClick() {
        ScreenPage.set(this, !ScreenPage.isOn(this))
        refresh()
    }
}
