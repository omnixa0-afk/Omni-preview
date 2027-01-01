package org.omni.android

import org.omni.android.core.tr
import android.app.Application
import android.content.Intent
import android.net.Uri
import android.net.ConnectivityManager
import android.net.Network
import android.os.Handler
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.omni.android.core.NativeBridge
import org.omni.android.core.OmniCore
import org.omni.android.core.Trace
import java.io.File

/** One profile, shared by the activity and delivery service. State transitions run on Main. */
class OmniApplication : Application() {
    val core by lazy { OmniCore(this) }
    val operations = Mutex()
    val notices by lazy { DeliveryNotifications(this) }
    val calls by lazy { CallCenter(this) }
    val updates by lazy { org.omni.android.core.Updates(this, scope) }
    /** Whether something is written and not sent; asked before Omni restarts by itself. */
    var unsent: () -> Boolean = { false }
    val enabled = MutableStateFlow(false)
    val internet = MutableStateFlow(true)
    val switching = MutableStateFlow(false)
    val tracing = MutableStateFlow(false)
    private val lan by lazy { org.omni.android.core.LanListening(this) }
    /** «Что видно в уведомлении» as the core keeps it for the profile; null until read. */
    val preview = MutableStateFlow<String?>(null)
    /** The general message sound as the core keeps it; null until read. */
    val sound = MutableStateFlow<String?>(null)
    private val traceFile by lazy { File(File(noBackupFilesDir, "logs"), "trace.log") }
    private val prefs by lazy { getSharedPreferences("delivery", MODE_PRIVATE) }
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val listening = MutableStateFlow(false)
    private var listener: Job? = null
    private val shown = MutableStateFlow(false)
    private var dataWatcher: Job? = null
    /** Goes up when something the screens show changed in the core; followed while the app is on screen. */
    val data = MutableStateFlow(0L)
    private var park: Job? = null
    var visible = false
        private set
    var parked = false
    /** How many [finish] blocks run. */
    private var unfinished = 0
    private var service = false
    private var connected = false
    /** On the screen, or in a call: the network is wanted now, whichever window is on top. */
    private val awake get() = visible || calls.inCall
    private val receiving get() = enabled.value && service && connected
    private val connectivity by lazy { getSystemService(ConnectivityManager::class.java) }
    private var route: Network? = null
    private var watchingRoute = false
    private var rebind: Job? = null
    private val routes = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            if (!watchingRoute || route == network) return
            route = network
            Trace.line("android/route", "default network changed")
            // No mesh restart: a restart takes a new port, so every contact's remembered address dies
            // and every link drops, on each of Android's many reports of one change. The socket
            // listens on every address; the core follows the adapters and only needs to look now.
            rebind?.cancel()
            lan.moved()
            rebind = scope.launch {
                delay(400)
                operations.withLock {
                    if (route == network && (awake || receiving) && !parked) {
                        try {
                            core.startMesh(internet.value)
                            core.networkMoved()
                        } catch (e: IllegalStateException) {
                            if (e is CancellationException) throw e
                            if (receiving) reconcile()
                        }
                    }
                }
            }
        }
        override fun onLost(network: Network) {
            if (route != network) return
            route = null
            Trace.line("android/route", "default network lost")
            rebind?.cancel()
        }
    }

    private fun watchRoute() {
        val needed = awake || receiving
        if (needed == watchingRoute) return
        if (needed) {
            // Ignore the initial callback only when we already have this route.
            route = connectivity.activeNetwork
            connectivity.registerDefaultNetworkCallback(routes, Handler(mainLooper))
            watchingRoute = true
        } else {
            watchingRoute = false
            connectivity.unregisterNetworkCallback(routes)
            route = null
            rebind?.cancel()
        }
    }

    override fun onCreate() {
        super.onCreate()
        // The core's temporary files (opening a backup among them) go to TMPDIR; Android sets none,
        // and Rust's fallback, /data/local/tmp, is closed to apps.
        android.system.Os.setenv("TMPDIR", cacheDir.absolutePath, true)
        if (Application.getProcessName() != packageName) return
        org.omni.android.core.Loc.refresh(this)
        scope.launch(Dispatchers.IO) { org.omni.android.core.PhotoFiles.clear(this@OmniApplication) }
        enabled.value = prefs.getBoolean("active", false)
        internet.value = prefs.getBoolean("internet", true)
        if (prefs.getBoolean("trace", false)) setTracing(true)
    }

    /** Whether a call must not say whose it is: «Ничего» chosen, or the setting cannot be read. */
    suspend fun hidesCaller(): Boolean {
        if (preview.value == null) try { preview.value = core.notificationPreview() } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
        }
        return hidden
    }
    val hidden get() = preview.value.let { it == null || it == "nothing" }

    /** Runs [block] to its end though the screen it was asked for on is gone; the core stays open for it. */
    fun finish(block: suspend () -> Unit) {
        scope.launch {
            unfinished++
            try { block() } finally { if (--unfinished == 0 && !visible) activity(false) }
        }
    }

    /** A restart now would cut something off. */
    fun busy() = calls.inCall || unfinished > 0 || unsent()

    fun readPreview() {
        scope.launch {
            try { preview.value = core.notificationPreview() } catch (_: IllegalStateException) { preview.value = null }
            try { sound.value = core.messageSound() } catch (_: IllegalStateException) { sound.value = null }
        }
    }

    fun setSound(value: String) {
        val before = sound.value
        sound.value = value
        scope.launch {
            try {
                core.setMessageSound(value)
            } catch (_: IllegalStateException) {
                sound.value = before
                android.widget.Toast.makeText(this@OmniApplication, tr("Не удалось изменить звук"), android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }

    fun setPreview(value: String) {
        val before = preview.value
        preview.value = value
        scope.launch {
            try {
                core.setNotificationPreview(value)
            } catch (_: IllegalStateException) {
                preview.value = before
                android.widget.Toast.makeText(this@OmniApplication, tr("Не удалось изменить уведомления"), android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }

    /** Loading the core library takes a while, so the switch applies off the main thread. */
    fun setTracing(value: Boolean) {
        tracing.value = value
        prefs.edit().putBoolean("trace", value).apply()
        scope.launch {
            val applied = withContext(Dispatchers.IO) {
                try {
                    Trace.target(if (value) traceFile.also { it.parentFile?.mkdirs() }.absolutePath else null)
                    true
                } catch (_: LinkageError) {
                    false
                }
            }
            if (!applied && value) {
                tracing.value = false
                prefs.edit().putBoolean("trace", false).apply()
            }
        }
    }

    /**
     * Copy the log to [uri]: the rotated part first, then the current file. Runs in the
     * application scope, so leaving Settings does not cut the copy short.
     */
    fun saveTrace(uri: Uri) {
        scope.launch {
            val parts = listOf(File(traceFile.path + ".1"), traceFile).filter { it.isFile && it.length() > 0 }
            val text = try {
                withContext(Dispatchers.IO) {
                    checkNotNull(contentResolver.openOutputStream(uri, "wt")).use { out ->
                        parts.forEach { file -> file.inputStream().use { it.copyTo(out) } }
                    }
                }
                if (parts.isEmpty()) tr("Журнал пуст. Включите его и повторите") else tr("Журнал сохранён")
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                tr("Не удалось сохранить журнал")
            }
            android.widget.Toast.makeText(this@OmniApplication, text, android.widget.Toast.LENGTH_SHORT).show()
        }
    }

    fun setInternet(value: Boolean) {
        if (switching.value || internet.value == value) return
        switching.value = true
        scope.launch {
            try {
                operations.withLock {
                    core.startMesh(value)
                    internet.value = value
                    prefs.edit().putBoolean("internet", value).apply()
                    watchRoute()
                }
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                android.widget.Toast.makeText(this@OmniApplication, e.message, android.widget.Toast.LENGTH_LONG).show()
            } finally {
                switching.value = false
            }
        }
    }

    /** The person's own switch: once off, only they turn background delivery on again. */
    fun chooseDelivery(value: Boolean) {
        prefs.edit().putBoolean("switched_off", !value).apply()
        setDelivery(value)
    }

    /** Signed in and on the screen: background delivery is on unless the person switched it off. */
    fun deliverIfWanted() {
        if (!enabled.value && !prefs.getBoolean("switched_off", false) && notices.allowed()) setDelivery(true)
    }

    /** After a restart of the phone or an update of Omni. */
    fun resumeDelivery() {
        if (!enabled.value || service || !notices.allowed()) return
        try {
            startForegroundService(Intent(this, DeliveryService::class.java))
        } catch (e: RuntimeException) {
            Trace.line("android/delivery", "not resumed: ${e.javaClass.simpleName}")
        }
    }

    fun setDelivery(value: Boolean) {
        val requested = value && notices.allowed()
        enabled.value = requested
        prefs.edit().putBoolean("active", requested).apply()
        val intent = Intent(this, DeliveryService::class.java)
        if (!requested) {
            listening.value = false
            stopService(intent)
            notices.clearMessages()
        } else if (!service && visible) {
            try {
                startForegroundService(intent)
            } catch (_: RuntimeException) {
                failed()
            }
        }
    }

    fun failed() {
        setDelivery(false)
        android.widget.Toast.makeText(this, tr("Фоновая доставка недоступна"), android.widget.Toast.LENGTH_SHORT).show()
    }

    fun activity(show: Boolean) {
        visible = show
        shown.value = show
        if (show) watchData()
        lan.visible(awake)
        updates.visible(show)
        Trace.line("android/visible", if (show) "shown" else "hidden delivery=$receiving")
        watchRoute()
        park?.cancel()
        if (show) {
            if (enabled.value) setDelivery(true)
        } else if (receiving || calls.inCall) {
            reconcile()
        } else {
            // Keep the endpoint for a short trip to DocumentsUI or the clipboard.
            park = scope.launch {
                delay(15_000)
                reconcile()
            }
        }
    }

    /** A call began, perhaps with the app hidden: the phone listens as it does on the screen. */
    fun callBegan() = activity(visible)

    /** A call is over: with the app hidden and no delivery in the background the core closes now. */
    fun callOver() {
        if (!visible) activity(false)
    }

    fun serviceState(running: Boolean, online: Boolean) {
        service = running
        connected = online
        watchRoute()
        reconcile()
    }

    private fun reconcile() {
        scope.launch {
            operations.withLock {
                try {
                    if (receiving) {
                        Trace.line("android/core", "keep for background delivery")
                        val profile = core.open()
                        parked = false
                        if (profile == null) {
                            setDelivery(false)
                            return@withLock
                        }
                        core.background(!awake)
                        if (!listening.value) {
                            // Ignore the backlog from foreground-only sessions.
                            if (visible) core.takeNotes()
                            listening.value = true
                            watch()
                        }
                        calls.watch()
                        core.startMesh(internet.value)
                    } else if (!visible && (calls.inCall || unfinished > 0)) {
                        // The call keeps the core, [callOver] closes it; so does what is being sent, see [finish].
                        listening.value = false
                    } else {
                        listening.value = false
                        if (!visible) {
                            Trace.line("android/core", "park: app hidden, background delivery off")
                            parked = true
                            core.close()
                        }
                    }
                } catch (e: IllegalStateException) {
                    if (e is CancellationException) throw e
                    if (receiving) failed()
                }
            }
        }
    }

    private fun watchData() {
        if (dataWatcher?.isActive == true) return
        // A blocking native wait, as [watch] has: hidden, one wait is left in flight and wakes for nothing.
        dataWatcher = scope.launch(Dispatchers.IO) {
            while (isActive) {
                shown.first { it }
                val next = NativeBridge.waitData(data.value, 60_000)
                if (next == data.value) continue
                data.value = next
                delay(100) // a burst of writes is one change
            }
        }
    }

    private fun watch() {
        if (listener?.isActive == true) return
        // One blocking native wait, independent of the handle lock. A stopped service
        // leaves at most one in-flight wait, which has no database or network activity.
        listener = scope.launch {
            var revision = -1L
            while (isActive) {
                listening.first { it }
                val next = withContext(Dispatchers.IO) { NativeBridge.waitNotes(revision, 60_000) }
                if (next == revision) continue
                revision = next
                if (!listening.value) continue
                try {
                    operations.withLock {
                        if (!listening.value) return@withLock
                        val notes = core.takeNotes()
                        if (!visible && receiving) {
                            if (!notices.allowed()) setDelivery(false)
                            else notes.distinctBy { it.key }.forEach { notices.message(it) }
                        }
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (_: RuntimeException) {
                    if (listening.value) failed()
                }
            }
        }
    }
}
