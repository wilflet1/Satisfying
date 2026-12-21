package dev.pclink

import android.app.Activity
import android.os.Bundle

/**
 * Remote desktop on its own screen (the "View PC screen" button). The same
 * panel is the last page of [MainActivity] when that page is turned on.
 */
class ScreenActivity : Activity() {
    private lateinit var panel: ScreenPanel

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        panel = ScreenPanel(this)
        setContentView(panel)
    }

    override fun onResume() {
        super.onResume()
        panel.setActive(true)
    }

    override fun onPause() {
        panel.setActive(false)
        super.onPause()
    }

    override fun onDestroy() {
        panel.destroy()
        super.onDestroy()
    }
}
