package org.omni.android.core

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Handler
import android.os.Looper
import android.os.SystemClock

/**
 * Wi-Fi drops multicast unless an app holds a lock, and without it the phone never hears the
 * contacts on its own network announce themselves. The lock costs battery, so it is held while the
 * app is on screen, and in the background only for a minute after each change of network — when a
 * contact on the new network is to be found. Main thread only.
 */
internal class LanListening(context: Context) {
    private val wifi = context.applicationContext.getSystemService(WifiManager::class.java)
    private val handler = Handler(Looper.getMainLooper())
    private var lock: WifiManager.MulticastLock? = null
    private var shown = false
    private var movedUntil = 0L
    private val recheck = Runnable { apply() }

    fun visible(value: Boolean) {
        shown = value
        apply()
    }

    fun moved() {
        movedUntil = SystemClock.elapsedRealtime() + AFTER_MOVE_MS
        handler.removeCallbacks(recheck)
        handler.postDelayed(recheck, AFTER_MOVE_MS)
        apply()
    }

    private fun apply() {
        val wanted = shown || SystemClock.elapsedRealtime() < movedUntil
        val held = lock
        if (wanted && held == null) {
            val created = wifi?.createMulticastLock("Omni LAN")?.apply { setReferenceCounted(false) } ?: return
            try {
                created.acquire()
                lock = created
                Trace.line("android/lan", "listening")
            } catch (_: SecurityException) {
                // Without the permission the contacts are still found by their known addresses.
            }
        } else if (!wanted && held != null) {
            if (held.isHeld) held.release()
            lock = null
            Trace.line("android/lan", "not listening")
        }
    }

    private companion object {
        const val AFTER_MOVE_MS = 60_000L
    }
}
