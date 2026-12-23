package org.omni.android

import android.app.*
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import org.omni.android.core.*

/** Keeps the call's microphone and camera while the app is not in front. */
class CallService : Service() {
    override fun onBind(intent: Intent?) = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val session = application as OmniApplication
        val view = session.calls.view.value
        val shown = view?.takeIf { it.ended == null }
        // A started service must show itself first, even one whose call has just ended.
        val note = CallNotices(this).running(shown?.call, session.preview.value == "nothing")
        var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_PHONE_CALL
        fun allowed(name: String) = checkSelfPermission(name) == PackageManager.PERMISSION_GRANTED
        if (Build.VERSION.SDK_INT >= 30 && shown?.call?.control == null) {
            if (allowed(android.Manifest.permission.RECORD_AUDIO)) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            if (shown?.camera == true && allowed(android.Manifest.permission.CAMERA)) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        }
        try {
            startForeground(CallNotices.RUNNING, note, types)
        } catch (e: RuntimeException) {
            Trace.line("android/call", "service refused: ${e.javaClass.simpleName} ${e.message}")
            stopSelf()
        }
        if (shown == null) stopSelf()
        return START_NOT_STICKY
    }
}

/** «Отклонить» and «Завершить» on a notification. */
class CallReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) = (context.applicationContext as OmniApplication).calls.end()
}

class CallNotices(private val app: Context) {
    private val manager = app.getSystemService(NotificationManager::class.java)
    private val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT

    init {
        manager.createNotificationChannels(listOf(
            // The app rings itself: a channel's sound plays once.
            NotificationChannel(RINGS, tr("Входящие звонки"), NotificationManager.IMPORTANCE_HIGH).apply {
                setSound(null, null)
                enableVibration(false)
            },
            NotificationChannel(TALKS, tr("Идущий звонок"), NotificationManager.IMPORTANCE_DEFAULT).apply {
                setSound(null, null)
                enableVibration(false)
                setShowBadge(false)
            },
        ))
    }

    private fun screen(action: String?) = PendingIntent.getActivity(app, if (action == null) 20 else 21,
        CallActivity.intent(app).setAction(action), flags)
    private val end get() = PendingIntent.getBroadcast(app, 22, Intent(app, CallReceiver::class.java), flags)

    private fun note(channel: String, call: Call?, hidden: Boolean) = NotificationCompat.Builder(app, channel)
        .setSmallIcon(R.drawable.ic_notification).setOngoing(true).setCategory(NotificationCompat.CATEGORY_CALL)
        .setContentIntent(screen(null)).setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
        .setContentTitle(if (hidden) "Omni" else call?.name ?: "Omni")
    private fun person(call: Call?, hidden: Boolean) =
        Person.Builder().setName(if (hidden) "Omni" else call?.name ?: "Omni").setImportant(true).build()

    /** [quiet]: the call's own screen is on, no banner over it. */
    fun ring(call: Call, hidden: Boolean, quiet: Boolean) {
        val note = note(if (quiet) TALKS else RINGS, call, hidden).setPriority(NotificationCompat.PRIORITY_MAX)
            .setContentText(if (call.groupId != null) tr("Звонок в группе") else tr("Входящий звонок"))
            .setFullScreenIntent(screen(null), true)
            .setStyle(NotificationCompat.CallStyle.forIncomingCall(person(call, hidden), end, screen(CallActivity.ANSWER)))
        manager.notify(RINGING, note.build())
    }

    fun quiet() = manager.cancel(RINGING)

    fun running(call: Call?, hidden: Boolean): Notification {
        val since = call?.connectedAt
        return note(TALKS, call, hidden).setOnlyAlertOnce(true)
            .setContentText(if (call?.control != null) tr("Управление компьютером") else if (since == null) tr("Звоним") else tr("Идёт звонок"))
            .setShowWhen(since != null).setUsesChronometer(since != null).apply { if (since != null) setWhen(since) }
            .setStyle(NotificationCompat.CallStyle.forOngoingCall(person(call, hidden), end)).build()
    }

    companion object {
        private const val RINGS = "calls"
        private const val TALKS = "call"
        private const val RINGING = 31
        const val RUNNING = 32
    }
}
