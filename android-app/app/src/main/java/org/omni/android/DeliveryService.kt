package org.omni.android

import org.omni.android.core.tr
import android.app.*
import android.content.Context
import android.content.Intent
import android.net.*
import android.os.Handler
import android.os.Looper
import java.security.MessageDigest
import java.util.UUID
import kotlinx.coroutines.*
import org.omni.android.core.Note
import org.omni.android.core.Trace

class DeliveryService : Service() {
    private val session get() = application as OmniApplication
    private val connectivity by lazy { getSystemService(ConnectivityManager::class.java) }
    private val networks = mutableMapOf<Network, Boolean>()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var last: Pair<Boolean, Boolean>? = null
    private var registered = false
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            if (!registered) return
            networks[network] = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
            update()
        }
        override fun onLost(network: Network) {
            if (registered && networks.remove(network) != null) update()
        }
    }

    override fun onBind(intent: Intent?) = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!session.enabled.value || !session.notices.allowed()) {
            session.setDelivery(false)
            stopSelf()
            return START_NOT_STICKY
        }
        if (registered) return START_STICKY
        try {
            startForeground(STATUS_ID, session.notices.status(false))
            // Passive observation: no requestNetwork, periodic scans or Wi-Fi/wake locks.
            val request = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
                .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
                .addTransportType(NetworkCapabilities.TRANSPORT_VPN)
                .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                .build()
            connectivity.registerNetworkCallback(request, callback, Handler(Looper.getMainLooper()))
            registered = true
            scope.launch { session.internet.collect { update() } }
        } catch (_: RuntimeException) {
            session.failed()
            stopSelf()
            return START_NOT_STICKY
        }
        return START_STICKY
    }

    private fun update() {
        val internet = session.internet.value
        val online = networks.values.any { it || internet }
        if (last == Pair(online, internet)) return
        last = Pair(online, internet)
        Trace.line("android/delivery", "online=$online internet=$internet")
        session.serviceState(true, online)
        getSystemService(NotificationManager::class.java).notify(STATUS_ID, session.notices.status(online))
    }

    override fun onDestroy() {
        scope.cancel()
        if (registered) {
            registered = false
            connectivity.unregisterNetworkCallback(callback)
        }
        session.serviceState(false, false)
        super.onDestroy()
    }

    companion object {
        const val STATUS_ID = 11
    }
}

class DeliveryNotifications(private val app: Context) {
    private val manager = app.getSystemService(NotificationManager::class.java)
    private val routes = app.getSharedPreferences("notification-routes", Context.MODE_PRIVATE)
    private val flags = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT

    init {
        manager.createNotificationChannels(listOf(
            NotificationChannel(STATUS, tr("Фоновая доставка"), NotificationManager.IMPORTANCE_LOW).apply {
                setShowBadge(false)
                setSound(null, null)
            },
            // A channel's sound is fixed when it is created: the Omni sound needs a new channel id.
            NotificationChannel(MESSAGES, tr("Сообщения"), NotificationManager.IMPORTANCE_HIGH).apply {
                setSound(
                    android.net.Uri.parse("android.resource://${app.packageName}/${R.raw.message_barkhat}"),
                    NotificationSounds.attributes,
                )
            },
            NotificationChannel(QUIET, tr("Без звука"), NotificationManager.IMPORTANCE_LOW).apply {
                setSound(null, null)
            },
        ))
        manager.deleteNotificationChannel(OLD_MESSAGES)
    }

    /**
     * The channel of a message sound. Android fixes a channel's sound when it is made, so each Omni
     * sound has its own channel, made the first time it plays; null (silent) — the quiet one.
     */
    private fun channel(sound: String?): String {
        if (sound == null) return QUIET
        if (sound == NotificationSounds.DEFAULT) return MESSAGES
        val uri = NotificationSounds.uri(app, sound) ?: return MESSAGES
        val id = "messages-$sound"
        if (manager.getNotificationChannel(id) == null) {
            manager.createNotificationChannel(
                NotificationChannel(id, tr("Сообщения: {0}", NotificationSounds.name(sound)), NotificationManager.IMPORTANCE_HIGH).apply {
                    setSound(uri, NotificationSounds.attributes)
                },
            )
        }
        return id
    }

    fun allowed() = manager.areNotificationsEnabled() &&
        manager.getNotificationChannel(MESSAGES)?.importance != NotificationManager.IMPORTANCE_NONE

    private fun open(token: String? = null): PendingIntent {
        val intent = Intent(app, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            .setIdentifier(token)
        return PendingIntent.getActivity(app, 0, intent, flags)
    }

    /** Android shows one line for an app that keeps its links in the background. It can be hidden there, and only there:
     *  the channel switched off takes the line away, and the service goes on. */
    fun status(online: Boolean): Notification {
        val hide = Intent(android.provider.Settings.ACTION_CHANNEL_NOTIFICATION_SETTINGS)
            .putExtra(android.provider.Settings.EXTRA_APP_PACKAGE, app.packageName)
            .putExtra(android.provider.Settings.EXTRA_CHANNEL_ID, STATUS)
        return Notification.Builder(app, STATUS)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(if (online) tr("Omni на связи") else tr("Omni ждёт сеть"))
            .setContentIntent(open())
            .setOngoing(true).setOnlyAlertOnce(true).setShowWhen(false)
            .setCategory(Notification.CATEGORY_SERVICE)
            .addAction(Notification.Action.Builder(null, tr("Скрыть"), PendingIntent.getActivity(app, 1, hide, flags)).build())
            .build()
    }

    private fun tag(key: String) = MessageDigest.getInstance("SHA-256").digest(key.encodeToByteArray())
        .joinToString("") { "%02x".format(it) }

    fun message(note: Note) {
        val tag = tag(note.key)
        val token = routes.getString(tag, null) ?: UUID.randomUUID().toString().also {
            routes.edit().putString(tag, it).apply()
        }
        // The intent carries no message, name or Omni-ID; the name and text come from the core, which
        // already applied «Что видно в уведомлении». A secure lock screen that hides sensitive content
        // (Android's own setting) shows only the public version, «Новое сообщение».
        val channel = channel(note.sound)
        val hidden = Notification.Builder(app, channel)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle("Omni").setContentText(tr("Новое сообщение"))
            .build()
        val notification = Notification.Builder(app, channel)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(note.title)
            .setContentText(note.text ?: tr("Новое сообщение"))
            .setStyle(Notification.BigTextStyle().bigText(note.text ?: tr("Новое сообщение")))
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setPublicVersion(hidden)
            .setCategory(Notification.CATEGORY_MESSAGE)
            .setContentIntent(open(token)).setAutoCancel(true)
            .build()
        manager.notify(tag, MESSAGE_ID, notification)
    }

    fun matches(key: String, token: String) = token == routes.getString(tag(key), null)

    fun clear(key: String) {
        val tag = tag(key)
        if (routes.contains(tag)) {
            manager.cancel(tag, MESSAGE_ID)
            routes.edit().remove(tag).apply()
        }
    }

    fun clearMessages() {
        routes.all.keys.forEach { manager.cancel(it, MESSAGE_ID) }
        routes.edit().clear().apply()
    }

    companion object {
        private const val STATUS = "delivery"
        private const val MESSAGES = "messages-omni"
        private const val OLD_MESSAGES = "messages"
        private const val QUIET = "quiet"
        private const val MESSAGE_ID = 12
    }
}
