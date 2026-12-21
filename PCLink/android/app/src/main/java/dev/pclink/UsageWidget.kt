package dev.pclink

import android.app.KeyguardManager
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.os.PowerManager
import android.view.View
import android.widget.RemoteViews
import org.json.JSONObject

/**
 * Usage against limits on a full home-screen page: Claude's 5-hour and
 * weekly limits, Codex's limits and credits, the relay server's CPU, memory,
 * disk and monthly bandwidth, and PCLink's own relay traffic. The PC gathers
 * it (`usage.report`); this draws it as bars, once a minute while the phone
 * is unlocked with its screen on.
 */
class UsageWidgetProvider : AppWidgetProvider() {
    override fun onUpdate(context: Context, manager: AppWidgetManager, ids: IntArray) = UsageWidget.kick(context)
    override fun onEnabled(context: Context) = UsageWidget.kick(context)
    override fun onAppWidgetOptionsChanged(context: Context, manager: AppWidgetManager, id: Int, options: android.os.Bundle) =
        UsageWidget.kick(context)
}

object UsageWidget {
    @Volatile private var loop: Thread? = null
    @Volatile private var last: JSONObject? = null

    private fun ids(ctx: Context): IntArray =
        AppWidgetManager.getInstance(ctx).getAppWidgetIds(ComponentName(ctx, UsageWidgetProvider::class.java))

    fun kick(ctx: Context) {
        val app = ctx.applicationContext
        if (ids(app).isEmpty()) return
        synchronized(this) {
            if (loop?.isAlive == true) { loop?.interrupt(); return }
            loop = Thread({ run(app) }, "pclink-usage").apply { isDaemon = true; start() }
        }
    }

    private fun run(ctx: Context) {
        val power = ctx.getSystemService(PowerManager::class.java)
        val keyguard = ctx.getSystemService(KeyguardManager::class.java)
        var lastFetch = 0L
        while (ids(ctx).isNotEmpty()) {
            val visible = power.isInteractive && !keyguard.isKeyguardLocked
            val link = LinkService.current
            if (visible && System.currentTimeMillis() - lastFetch > 60_000) {
                if (link == null) {
                    draw(ctx, last, "Connecting to your PC…")
                } else {
                    try {
                        last = link.request("usage.report", JSONObject(), 20_000)
                        lastFetch = System.currentTimeMillis()
                        draw(ctx, last, null)
                    } catch (e: InterruptedException) {
                        continue
                    } catch (e: Exception) {
                        draw(ctx, last, "Couldn't update: ${e.message}")
                        lastFetch = System.currentTimeMillis() - 45_000 // retry in 15 s
                    }
                }
            }
            try { Thread.sleep(if (visible) 5_000 else 15_000) } catch (_: InterruptedException) { lastFetch = 0 }
        }
    }

    // ------------------------------------------------------------ drawing

    private class Row(val label: String, val fraction: Double?, val detail: String)

    private fun pct(v: Double) = "${Math.round(v)}%"

    private fun bytes(b: Double): String {
        val u = listOf("B", "KB", "MB", "GB", "TB")
        var x = b
        var i = 0
        while (x >= 1000 && i < u.size - 1) { x /= 1000; i++ }
        return if (i == 0) "${x.toLong()} B" else String.format("%.1f %s", x, u[i])
    }

    private fun resetsIn(epoch: Double): String {
        if (epoch <= 0) return ""
        val ms = (if (epoch < 1e12) epoch * 1000 else epoch) - System.currentTimeMillis()
        if (ms <= 0) return "resets now"
        val m = (ms / 60_000).toLong()
        return if (m < 60 * 24) "resets in ${m / 60}h ${m % 60}m" else "resets in ${m / 1440}d ${(m % 1440) / 60}h"
    }

    private fun ago(at: Long): String {
        if (at <= 0) return ""
        val m = (System.currentTimeMillis() - at) / 60_000
        return when { m < 1 -> "just now"; m < 60 -> "${m} min ago"; m < 1440 -> "${m / 60} h ago"; else -> "${m / 1440} d ago" }
    }

    private fun sections(r: JSONObject?): List<Pair<String, List<Row>>> {
        if (r == null) return emptyList()
        val out = mutableListOf<Pair<String, List<Row>>>()

        val claude = r.optJSONObject("claude")
        val cl = mutableListOf<Row>()
        val rl = claude?.optJSONObject("rate_limits")
        if (rl != null) {
            for ((key, name) in listOf("five_hour" to "5-hour limit", "seven_day" to "Weekly limit")) {
                val w = rl.optJSONObject(key) ?: continue
                val p = w.optDouble("used_percentage", Double.NaN)
                if (p.isNaN()) continue
                cl += Row(name, p / 100, "${pct(p)} · ${resetsIn(w.optDouble("resets_at", 0.0))}")
            }
            cl += Row("Reported", null, ago(claude.optLong("at")))
        } else cl += Row("No data", null, claude?.optString("error") ?: "")
        out += "Claude" to cl

        val codex = r.optJSONObject("codex")
        val cx = mutableListOf<Row>()
        val crl = codex?.optJSONObject("rate_limits")
        if (crl != null) {
            for ((key, name) in listOf("primary" to "Short limit", "secondary" to "Weekly limit")) {
                val w = crl.optJSONObject(key) ?: continue
                val p = w.optDouble("used_percent", Double.NaN)
                if (p.isNaN()) continue
                val reset = w.optDouble("resets_at", w.optDouble("reset_at", 0.0))
                cx += Row(name, p / 100, "${pct(p)} ${resetsIn(reset)}".trim())
            }
            val credits = crl.optJSONObject("credits")
            val reached = crl.optString("rate_limit_reached_type", "")
            when {
                reached.contains("credits_depleted") -> cx += Row("Credits", 1.0, "Out of credits")
                credits != null && credits.optBoolean("unlimited") -> cx += Row("Credits", null, "Unlimited")
                credits != null && !credits.isNull("balance") -> cx += Row("Credits", null, "Balance ${credits.opt("balance")}")
                reached.isNotEmpty() && reached != "null" -> cx += Row("Limit", 1.0, reached.replace('_', ' '))
            }
            cx += Row("Reported", null, ago(codex.optLong("at")))
        } else cx += Row("No data", null, codex?.optString("error") ?: "")
        out += "Codex" to cx

        val mary = r.optJSONObject("mary")
        val mr = mutableListOf<Row>()
        if (mary != null && !mary.has("error")) {
            val cpus = mary.optInt("cpus", 1).coerceAtLeast(1)
            val load = mary.optJSONArray("load")?.optDouble(0, 0.0) ?: 0.0
            mr += Row("CPU", load / cpus, "load ${String.format("%.2f", load)} on $cpus cores")
            mary.optJSONObject("mem")?.let { m ->
                val u = m.optDouble("used"); val t = m.optDouble("total")
                mr += Row("Memory", u / t, "${bytes(u)} of ${bytes(t)}")
            }
            mary.optJSONObject("disk")?.let { d ->
                val u = d.optDouble("used"); val t = d.optDouble("total")
                mr += Row("Disk", u / t, "${bytes(u)} of ${bytes(t)}")
            }
            mary.optJSONObject("bandwidth")?.let { b ->
                val u = b.optDouble("used"); val t = b.optDouble("limit")
                mr += Row("Bandwidth", u / t, "${bytes(u)} of ${bytes(t)} this month")
            }
        } else mr += Row("No data", null, mary?.optString("error") ?: "")
        out += "Server" to mr

        val relay = mary?.optJSONObject("relay")
        val limit = mary?.optJSONObject("bandwidth")?.optDouble("limit") ?: 0.0
        if (relay != null) {
            val b = relay.optDouble("bytes")
            out += "PCLink relay" to listOf(Row("Traffic", if (limit > 0) b / limit else null, "${bytes(b)} this month"))
        }
        return out
    }

    private fun draw(ctx: Context, report: JSONObject?, note: String?) {
        val ids = ids(ctx)
        if (ids.isEmpty()) return
        val dm = ctx.resources.displayMetrics
        val o = AppWidgetManager.getInstance(ctx).getAppWidgetOptions(ids[0])
        val d = dm.density
        var w = (o.getInt(AppWidgetManager.OPTION_APPWIDGET_MIN_WIDTH).takeIf { it > 0 } ?: 360) * d
        var h = (o.getInt(AppWidgetManager.OPTION_APPWIDGET_MAX_HEIGHT).takeIf { it > 0 } ?: 640) * d
        // Stay well inside the widget bitmap limit.
        val k = minOf(1f, 900f / w)
        w *= k; h *= k
        val s = d * k // px per dp in the bitmap
        val bmp = Bitmap.createBitmap(w.toInt().coerceAtLeast(100), h.toInt().coerceAtLeast(100), Bitmap.Config.ARGB_8888)
        val c = Canvas(bmp)
        c.drawColor(Color.rgb(20, 14, 38))
        val text = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE; textSize = 15 * s }
        val muted = Paint(text).apply { color = Color.rgb(185, 172, 223); textSize = 12 * s }
        val head = Paint(text).apply { typeface = Typeface.DEFAULT_BOLD; textSize = 17 * s }
        val title = Paint(head).apply { textSize = 22 * s }
        val track = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.rgb(55, 42, 95) }
        val fill = Paint(Paint.ANTI_ALIAS_FLAG)
        val pad = 16 * s
        var y = pad + 22 * s
        c.drawText("Usage vs limits", pad, y, title)
        y += 18 * s
        c.drawText(note ?: "Updated ${ago(report?.optLong("at") ?: 0)}", pad, y, muted)
        y += 14 * s
        for ((name, rows) in sections(report)) {
            y += 22 * s
            if (y > h - pad) break
            c.drawText(name, pad, y, head)
            for (r in rows) {
                y += 20 * s
                c.drawText(r.label, pad, y, text)
                val dw = muted.measureText(r.detail)
                c.drawText(r.detail, w - pad - dw, y, muted)
                r.fraction?.let { f ->
                    y += 8 * s
                    val bar = RectF(pad, y, w - pad, y + 8 * s)
                    c.drawRoundRect(bar, 4 * s, 4 * s, track)
                    val ff = f.coerceIn(0.0, 1.0).toFloat()
                    fill.color = when { ff >= 0.9f -> Color.rgb(255, 90, 110); ff >= 0.7f -> Color.rgb(255, 190, 80); else -> Color.rgb(90, 220, 150) }
                    if (ff > 0) c.drawRoundRect(RectF(pad, y, pad + (w - 2 * pad) * ff, y + 8 * s), 4 * s, 4 * s, fill)
                    y += 8 * s
                }
            }
        }
        val views = RemoteViews(ctx.packageName, R.layout.widget_screen).apply {
            setImageViewBitmap(R.id.widget_image, bmp)
            setViewVisibility(R.id.widget_status, View.GONE)
        }
        AppWidgetManager.getInstance(ctx).updateAppWidget(ComponentName(ctx, UsageWidgetProvider::class.java), views)
    }
}
