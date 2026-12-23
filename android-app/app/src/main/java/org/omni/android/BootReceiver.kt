package org.omni.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** The phone was restarted, or Omni updated: background delivery goes on without opening the app. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_BOOT_COMPLETED || intent.action == Intent.ACTION_MY_PACKAGE_REPLACED)
            (context.applicationContext as OmniApplication).resumeDelivery()
    }
}
