package dev.pclink

import android.app.KeyguardManager
import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.os.PowerManager
import android.os.SystemClock
import android.util.Base64
import android.view.View
import android.widget.RemoteViews

/**
 * The PC screen on the phone's home screen: a widget the user stretches over
 * a whole home-screen page. It shows the PC's primary monitor as a picture
 * refreshed about once a second (every 3 s over the relay); tapping it opens
 * the live, touchable view ([ScreenPanel]), and Back returns home.
 *
 * Refreshes only while the "PC screen page" setting is on, the phone is
 * unlocked with its screen on, PCLink is connected, and PCLink's own screens
 * aren't in front (they'd be streaming already).
 */
class ScreenWidgetProvider : AppWidgetProvider() {
    override fun onUpdate(context: Context, manager: AppWidgetManager, ids: IntArray) = ScreenWidget.kick(context)
    override fun onEnabled(context: Context) = ScreenWidget.kick(context)
    override fun onAppWidgetOptionsChanged(context: Context, manager: AppWidgetManager, id: Int, options: android.os.Bundle) =
        ScreenWidget.kick(context)
}

object ScreenWidget {
    @Volatile private var loop: Thread? = null
    /** What the widget shows now, so it isn't redrawn with the same text over and over. */
    @Volatile private var shownStatus: String? = null

    private fun ids(ctx: Context): IntArray =
        AppWidgetManager.getInstance(ctx).getAppWidgetIds(ComponentName(ctx, ScreenWidgetProvider::class.java))

    /** Starts the refresh loop if there's a widget to feed; safe to call often. */
    fun kick(ctx: Context) {
        val app = ctx.applicationContext
        shownStatus = null
        if (ids(app).isEmpty()) return
        synchronized(this) {
            if (loop?.isAlive == true) { loop?.interrupt(); return }
            loop = Thread({ run(app) }, "pclink-widget").apply { isDaemon = true; start() }
        }
    }

    private fun run(ctx: Context) {
        val power = ctx.getSystemService(PowerManager::class.java)
        val keyguard = ctx.getSystemService(KeyguardManager::class.java)
        while (true) {
            val started = SystemClock.elapsedRealtime()
            if (ids(ctx).isEmpty()) return
            if (!ScreenPage.isOn(ctx)) {
                status(ctx, "PC screen is off.\nTap to turn it on.", turnOn = true)
                return
            }
            // About once a second: the home screen needn't be a video (tap in for that).
            var wait = 1000L
            val link = LinkService.current
            when {
                // Nobody can see the home screen: check again soon, cheaply.
                !power.isInteractive || keyguard.isKeyguardLocked -> wait = 1500
                // PCLink's own screens are in front.
                MainActivity.visible || ScreenPanel.isStreaming -> wait = 1500
                link == null -> { status(ctx, "Connecting to your PC…"); wait = 2000 }
                else -> {
                    try {
                        frame(ctx, link)
                    } catch (e: InterruptedException) {
                        continue
                    } catch (e: Exception) {
                        status(ctx, "PC screen unavailable\n${e.message ?: ""}".trim())
                        wait = 3000
                    }
                    if (link.viaSlowRelay) wait = 3000
                }
            }
            try {
                Thread.sleep((wait - (SystemClock.elapsedRealtime() - started)).coerceAtLeast(100))
            } catch (_: InterruptedException) {
                // Kicked: something changed, look again now.
            }
        }
    }

    /** Fetches one JPEG of the primary monitor and shows it. */
    private fun frame(ctx: Context, link: Link) {
        val dm = ctx.resources.displayMetrics
        // Sharp enough for a full page; the bitmap stays well under the widget memory limit.
        val maxW = maxOf(dm.widthPixels, dm.heightPixels).coerceIn(960, 1600)
        // The part of the monitor the user was last zoomed into (whole monitor if none),
        // widened or narrowed around its centre to the widget's own shape: no black bars.
        val view = fitShape(ScreenPanel.savedView ?: floatArrayOf(0f, 0f, 1f, 1f), widgetShape(ctx), ScreenPanel.monitorAspect)
        val args = jsonOf("monitor" to ScreenPanel.savedMonitor, "max_w" to maxW, "quality" to 75)
        args.put("x", view[0].toDouble()); args.put("y", view[1].toDouble()); args.put("w", view[2].toDouble()); args.put("h", view[3].toDouble())
        val res = link.request("screen.frame", args, 10_000)
        val jpeg = Base64.decode(res.getString("jpeg"), Base64.DEFAULT)
        var bmp = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size) ?: throw IllegalStateException("bad frame")
        // The live view opens on this picture instead of a black screen.
        ScreenPanel.lastPicture = bmp to view.copyOf()
        // A wide PC screen in a tall widget: turn it sideways so it fills the page
        // (turn the phone anticlockwise to read it).
        if (widgetIsTall(ctx) && bmp.width > bmp.height) {
            val m = android.graphics.Matrix().apply { postRotate(90f) }
            bmp = Bitmap.createBitmap(bmp, 0, 0, bmp.width, bmp.height, m, true)
        }
        // Widget bitmaps may use at most 1.5 x screen x 4 bytes; halve until it fits.
        val limit = (dm.widthPixels.toLong() * dm.heightPixels * 4 * 3 / 2) / 2
        while (bmp.byteCount > limit) {
            bmp = Bitmap.createScaledBitmap(bmp, bmp.width / 2, bmp.height / 2, true)
        }
        val views = RemoteViews(ctx.packageName, R.layout.widget_screen).apply {
            setImageViewBitmap(R.id.widget_image, bmp)
            setViewVisibility(R.id.widget_status, View.GONE)
            setOnClickPendingIntent(R.id.widget_root, openLive(ctx))
        }
        AppWidgetManager.getInstance(ctx).updateAppWidget(ComponentName(ctx, ScreenWidgetProvider::class.java), views)
        shownStatus = null
    }

    /**
     * Width / height the picture should have to fill the widget: for a tall
     * widget the picture is turned sideways, so its height over its width.
     */
    private fun widgetShape(ctx: Context): Float {
        val id = ids(ctx).firstOrNull() ?: return 16f / 9
        val o = AppWidgetManager.getInstance(ctx).getAppWidgetOptions(id)
        val w = o.getInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH).toFloat()
        val h = o.getInt(AppWidgetManager.OPTION_APPWIDGET_MAX_HEIGHT).toFloat()
        if (w <= 0 || h <= 0) return 16f / 9
        return if (h > w) h / w else w / h
    }

    /**
     * [r] (x, y, w, h as monitor fractions) grown, or shrunk where it hits the
     * monitor's edge, around its centre until its pixels have shape [target]
     * (width / height). [monitor] is the monitor's width / height.
     */
    fun fitShape(r: FloatArray, target: Float, monitor: Float): FloatArray {
        val cx = r[0] + r[2] / 2
        val cy = r[1] + r[3] / 2
        var w = r[2]
        var h = r[3]
        // Pixel shape = (w * monitor) / h.
        if (w * monitor / h < target) {
            w = h * target / monitor
            if (w > 1f) { w = 1f; h = w * monitor / target }
        } else {
            h = w * monitor / target
            if (h > 1f) { h = 1f; w = h * target / monitor }
        }
        val x = (cx - w / 2).coerceIn(0f, 1f - w)
        val y = (cy - h / 2).coerceIn(0f, 1f - h)
        return floatArrayOf(x, y, w, h)
    }

    /** The first widget's shape as placed, in portrait (taller than wide counts as tall). */
    private fun widgetIsTall(ctx: Context): Boolean {
        val id = ids(ctx).firstOrNull() ?: return true
        val o = AppWidgetManager.getInstance(ctx).getAppWidgetOptions(id)
        // In portrait a widget is MIN_WIDTH wide and MAX_HEIGHT tall (dp).
        val w = o.getInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH)
        val h = o.getInt(AppWidgetManager.OPTION_APPWIDGET_MAX_HEIGHT)
        return w == 0 || h == 0 || h > w
    }

    private fun status(ctx: Context, text: String, turnOn: Boolean = false) {
        if (shownStatus == text) return
        shownStatus = text
        val views = RemoteViews(ctx.packageName, R.layout.widget_screen).apply {
            setImageViewBitmap(R.id.widget_image, null)
            setTextViewText(R.id.widget_status, text)
            setViewVisibility(R.id.widget_status, View.VISIBLE)
            setOnClickPendingIntent(R.id.widget_root, if (turnOn) turnOnIntent(ctx) else openLive(ctx))
        }
        AppWidgetManager.getInstance(ctx).updateAppWidget(ComponentName(ctx, ScreenWidgetProvider::class.java), views)
    }

    /** Opens PCLink straight onto the live PC screen; Back goes back to the home screen. */
    private fun openLive(ctx: Context): PendingIntent = PendingIntent.getActivity(
        ctx, 7310,
        Intent(ctx, MainActivity::class.java)
            .putExtra(ScreenPage.EXTRA_OPEN, true)
            .putExtra(ScreenPage.EXTRA_FROM_WIDGET, true)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    private fun turnOnIntent(ctx: Context): PendingIntent = PendingIntent.getBroadcast(
        ctx, 7311,
        Intent(ctx, ScreenPageReceiver::class.java).setAction(ScreenPage.ACTION_ON),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
}
