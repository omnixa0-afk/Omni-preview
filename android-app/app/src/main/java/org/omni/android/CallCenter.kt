package org.omni.android

import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.MediaPlayer
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.PowerManager
import android.os.VibrationAttributes
import android.os.VibrationEffect
import android.os.Vibrator
import android.telecom.DisconnectCause
import androidx.core.telecom.CallAttributesCompat
import androidx.core.telecom.CallControlScope
import androidx.core.telecom.CallEndpointCompat
import androidx.core.telecom.CallsManager
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.omni.android.core.*

/** The call as the screen shows it. */
data class CallView(
    val call: Call,
    val avatar: AvatarSource? = null,
    /** Whose colour the avatar without a photo has. */
    val seed: String? = null,
    /** A group call's people, by their key. */
    val members: Map<String, Member> = emptyMap(),
    val media: MediaState = MediaState(),
    /** Whether we may control the screen they show. */
    val control: ControlState = ControlState(),
    val camera: Boolean = false,
    val front: Boolean = true,
    /** Where the sound goes, and where it can go; Android names them. */
    val routes: List<Route> = emptyList(),
    val route: Route? = null,
    /** On hold: the phone's own call took the sound. */
    val held: Boolean = false,
    /** The call is over: how it ended. The screen says it and closes. */
    val ended: String? = null,
)

data class Route(val kind: Kind, val name: String, internal val endpoint: CallEndpointCompat) {
    enum class Kind { EARPIECE, SPEAKER, HEADSET, BLUETOOTH, OTHER }
}

/** The id of a call that still waits for a link: the core does not know it. */
private const val DIALING = ""
private const val LINK_WAIT_MS = 15_000L

/**
 * The calls of the profile. The core says what goes on; here the phone follows it: the ring, the
 * notification, Android's own list of calls (which gives the sound its route), and the media, which
 * runs only in an answered call. Everything here runs on Main.
 */
class CallCenter(private val app: OmniApplication) {
    val view = MutableStateFlow<CallView?>(null)
    /** Calls going on in groups. */
    val groups = MutableStateFlow<List<GroupCall>>(emptyList())
    var media: CallMedia? = null
        private set
    private val core get() = app.core
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val changes = Mutex()
    private val notices = CallNotices(app)
    private val ringer = Ringer(app)
    private var watcher: Job? = null
    private var telecom: Telecom? = null
    private var over: Job? = null
    /** The call the person ended or declined here: the core may name it once more. */
    private var left: String? = null
    private var wantsCamera = false
    private val awake by lazy {
        app.getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK, "omni:call").apply { setReferenceCounted(false) }
    }
    @Suppress("DEPRECATION")
    private val wifi by lazy {
        app.getSystemService(WifiManager::class.java).createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "omni:call")
            .apply { setReferenceCounted(false) }
    }
    val inCall get() = view.value?.let { it.ended == null } == true

    /** Follow the core's calls; once it is open. */
    fun watch() {
        if (watcher?.isActive == true) return
        scope.launch {
            view.map { now ->
                now != null && now.ended == null && !now.call.rings && now.route?.kind == Route.Kind.EARPIECE &&
                    !now.camera && !now.media.remoteVideo
            }.distinctUntilChanged().collect(::near)
        }
        watcher = scope.launch {
            var seen = 0L
            while (isActive) {
                val busy = inCall || groups.value.any { it.ringing }
                val next = withContext(Dispatchers.IO) { NativeBridge.waitCalls(seen, if (busy) 1_000 else 60_000) }
                if (next == seen && !busy) continue
                seen = next
                refresh()
            }
        }
    }

    suspend fun refresh() = changes.withLock {
        val news = try { core.calls() } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            return@withLock
        }
        groups.value = news?.groups.orEmpty()
        val call = news?.call?.takeIf { it.id != left }
        if (news?.call == null) left = null
        val shown = view.value?.takeIf { it.ended == null }
        when {
            // Still waiting for the link: the core has no call yet.
            call == null && shown?.call?.id == DIALING -> Unit
            call == null -> if (shown != null) finish(news?.ended)
            shown?.call?.id != call.id -> {
                if (shown != null && shown.call.id != DIALING) finish(null)
                begin(call)
            }
            call != shown.call -> update(call)
        }
        if (call != null && call.groupId == null && call.phase == CallPhase.ACTIVE) {
            val control = try { core.controlState() } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                return@withLock
            }
            view.value?.takeIf { it.ended == null && it.control != control }?.let { view.value = it.copy(control = control) }
        }
    }

    private suspend fun begin(call: Call) {
        over?.cancel()
        Trace.line("android/call", "begin phase=${call.phase} group=${call.groupId != null}")
        // Read before anything shows the name.
        app.hidesCaller()
        view.value = CallView(call, camera = wantsCamera)
        app.callBegan()
        scope.launch { describe(call) }
        // Control of a computer is no conversation: no place in the phone's list of calls, no ear to hold it to.
        if (call.control == null) telecom = Telecom(call).also { it.start() }
        // Asked once and kept: an answer must not wait for the codecs to be tried.
        scope.launch(Dispatchers.IO) { CallMedia.probe(app) }
        if (call.rings) {
            notices.ring(call, app.hidden, quiet = app.visible)
            if (app.visible) open()
        } else serve()
        follow(call)
    }

    /** Whose call it is, as the chats name them. */
    private suspend fun describe(call: Call) {
        try {
            val members = call.groupId?.let { group -> core.members(group).associateBy { it.pub } }.orEmpty()
            val contact = if (call.groupId == null) core.contacts().find { it.id == call.contactId || it.dialogKey == call.key } else null
            val now = view.value ?: return
            if (now.call.id == call.id) view.value = now.copy(members = members, avatar = contact?.avatar, seed = call.groupId ?: contact?.seed)
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
        }
    }

    private suspend fun update(call: Call) {
        val before = view.value ?: return
        view.value = before.copy(call = call)
        if (before.call.phase != call.phase) Trace.line("android/call", "phase=${call.phase}")
        if (call.people.any { it.pub !in before.members }) scope.launch { describe(call) }
        if (before.call.rings && !call.rings) {
            notices.quiet()
            serve()
        }
        follow(call)
    }

    private suspend fun follow(call: Call) {
        if (call.control == null) ringer.follow(call, core)
        if (call.phase == CallPhase.ACTIVE) {
            telecom?.answered()
            if (media == null) raise(call)
        }
    }

    private suspend fun raise(call: Call) {
        val media = CallMedia(app, core, call.key, call.control != null)
        this.media = media
        try {
            media.start(call.muted)
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            this.media = null
            say(e.message)
            scope.launch { end() }
            return
        }
        wifi.acquire()
        scope.launch {
            combine(media.state, media.front) { state, front -> state to front }.collect { (state, front) ->
                val now = view.value ?: return@collect
                if (state.degrade != null && state.degrade != now.media.degrade) say(degraded(state.degrade))
                view.value = now.copy(media = state, front = front, camera = if (state.degrade == "camera_unavailable") false else now.camera)
            }
        }.also { job -> scope.launch { view.first { it?.call?.id != call.id || it.ended != null }; job.cancel() } }
        if (wantsCamera) media.video(true)
        // On its own: it reads the calls anew, under the lock this runs in.
        if (call.groupId != null) act { tell() }
    }

    private fun degraded(key: String) = when (key) {
        "camera_unavailable" -> tr("Камера недоступна — звонок продолжается со звуком.")
        "microphone_closed" -> tr("Микрофон не выключился, поэтому его закрыли.")
        else -> null
    }

    private suspend fun finish(outcome: String?) {
        val shown = view.value?.takeIf { it.ended == null } ?: return
        Trace.line("android/call", "end outcome=$outcome")
        view.value = shown.copy(ended = when (outcome) {
            "declined" -> if (shown.call.control != null) tr("На компьютере отказали в подключении.") else tr("Отклонён")
            "busy" -> tr("Занято")
            "missed" -> if (shown.call.control != null) tr("На компьютере не ответили.") else if (shown.call.incoming) tr("Пропущен") else tr("Нет ответа")
            "connection_lost" -> tr("Соединение потеряно")
            "failed" -> tr("Ошибка звонка")
            "offline" -> tr("Сейчас не в сети")
            else -> if (shown.call.control != null) tr("Сеанс управления завершён.") else if (shown.call.rings) tr("Пропущен") else tr("Звонок завершён")
        }, camera = false, control = ControlState())
        wantsCamera = false
        ringer.stop()
        notices.quiet()
        if (wifi.isHeld) wifi.release()
        telecom?.end(outcome)
        telecom = null
        app.stopService(Intent(app, CallService::class.java))
        val stopping = media
        media = null
        stopping?.stop()
        over = scope.launch {
            delay(1_500)
            view.value = null
            app.callOver()
        }
    }

    fun place(key: String, video: Boolean) = act {
        if (inCall) {
            open()
            return@act
        }
        wantsCamera = video
        app.operations.withLock { core.startMesh(app.internet.value) }
        if (!key.startsWith(GROUP_PREFIX) && !reached(key, video)) return@act
        begin { core.placeCall(key) }
    }

    /** A session with [computer] of the [contact]. */
    fun control(contact: Contact, computer: String) = act {
        if (inCall) {
            open()
            return@act
        }
        wantsCamera = false
        app.operations.withLock { core.startMesh(app.internet.value) }
        val there: suspend () -> Boolean = { core.computers(contact.id).any { it.id == computer && it.online } }
        if (reached(contact, video = false, control = "", there)) begin { core.askControl(contact.id, computer, contact.name) }
    }

    private suspend fun begin(ask: suspend () -> Unit) {
        try {
            ask()
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            wantsCamera = false
            val waited = view.value?.call?.takeIf { it.id == DIALING } ?: throw e
            // A computer refuses for reasons of its own, and the core names them.
            if (waited.control != null) say(e.message)
            changes.withLock { finish(if (waited.control != null) null else "offline") }
            return
        }
        refresh()
        open()
    }

    /** An app just opened has no link to anyone yet: the call waits for it on its screen, not in an error. */
    private suspend fun reached(key: String, video: Boolean): Boolean {
        val contact = core.contacts().find { it.dialogKey == key } ?: return true
        val account = contact.accountId ?: return true
        return reached(contact, video, control = null) { core.reaches(account) }
    }

    private suspend fun reached(contact: Contact, video: Boolean, control: String?, there: suspend () -> Boolean): Boolean {
        if (there()) return true
        over?.cancel()
        view.value = CallView(Call(DIALING, contact.dialogKey.orEmpty(), contact.name, CallPhase.OUTGOING, false, false, null, null, control = control), contact.avatar, camera = video)
        open()
        val found = withTimeoutOrNull(LINK_WAIT_MS) {
            while (view.value?.let { it.call.id == DIALING && it.ended == null } == true && !there()) delay(300)
            true
        } == true
        if (view.value?.let { it.call.id == DIALING && it.ended == null } != true) return false
        if (!found) changes.withLock { finish("offline") }
        return found
    }

    /** The microphone is allowed already: the screen asks before it answers. */
    fun answer(video: Boolean = false) = act {
        val call = view.value?.call?.takeIf { it.rings } ?: return@act
        wantsCamera = video
        if (video) view.value = view.value?.copy(camera = true)
        ringer.stop()
        core.acceptCall(call)
        refresh()
    }

    fun end() = act {
        val call = view.value?.takeIf { it.ended == null }?.call ?: return@act
        if (call.id == DIALING) return@act changes.withLock { finish(null) }
        left = call.id
        ringer.stop()
        try {
            core.endCall(call)
        } finally {
            // Whatever the core answered, the person hung up: the microphone closes now.
            changes.withLock { finish(if (call.rings) "declined" else null) }
        }
        refresh()
    }

    fun mute(on: Boolean) = act {
        val now = view.value ?: return@act
        view.value = now.copy(call = now.call.copy(muted = on))
        media?.mute(on || now.held)
        tell()
    }

    fun camera(on: Boolean) = act {
        val now = view.value ?: return@act
        wantsCamera = on
        view.value = now.copy(camera = on)
        serve()
        media?.video(on)
        // A picture is looked at, not held to the ear.
        if (on && now.route?.kind == Route.Kind.EARPIECE) now.routes.find { it.kind == Route.Kind.SPEAKER }?.let(::route)
        tell()
    }

    fun turnCamera() { media?.let { it.front.value = !it.front.value } }

    fun route(route: Route) { telecom?.route(route) }

    private suspend fun tell() {
        val now = view.value ?: return
        core.tellCallState(now.call, now.call.muted, now.camera)
        refresh()
    }

    /** The screen goes dark at the ear, only while the sound is there and no picture is shown. */
    @android.annotation.SuppressLint("WakelockTimeout") // Held while the call is at the ear; [finish] lets go.
    private fun near(on: Boolean) {
        if (on) awake.acquire() else if (awake.isHeld) awake.release()
    }

    fun open() = app.startActivity(CallActivity.intent(app))

    private fun say(text: String?) {
        if (text != null) android.widget.Toast.makeText(app, tr(text), android.widget.Toast.LENGTH_LONG).show()
    }

    private fun act(block: suspend () -> Unit) {
        scope.launch {
            try { block() } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                say(e.message)
            }
        }
    }

    /** The service that keeps the microphone (and the camera) in the background; started with the app in front. */
    private fun serve() {
        try {
            app.startForegroundService(Intent(app, CallService::class.java))
        } catch (e: RuntimeException) {
            Trace.line("android/call", "service did not start: ${e.javaClass.simpleName}")
        }
    }

    /** Android's own account of the call: where the sound goes, a call of the phone's own beside it, a car's buttons. */
    private inner class Telecom(private val call: Call) {
        private var control: CallControlScope? = null
        private var job: Job? = null
        private val answered = CompletableDeferred<Unit>()
        private val done = CompletableDeferred<DisconnectCause>()

        fun start() {
            job = scope.launch {
                try {
                    val manager = CallsManager(app)
                    manager.registerAppWithTelecom(CallsManager.CAPABILITY_BASELINE or CallsManager.CAPABILITY_SUPPORTS_VIDEO_CALLING)
                    val name = if (app.hidden) "Omni" else call.name
                    val attributes = CallAttributesCompat(name, Uri.fromParts("omni", "call", null),
                        if (call.incoming) CallAttributesCompat.DIRECTION_INCOMING else CallAttributesCompat.DIRECTION_OUTGOING,
                        if (wantsCamera) CallAttributesCompat.CALL_TYPE_VIDEO_CALL else CallAttributesCompat.CALL_TYPE_AUDIO_CALL)
                    manager.addCall(attributes, onAnswer = { answer() }, onDisconnect = { if (view.value?.call?.id == call.id) end() },
                        onSetActive = { hold(false) }, onSetInactive = { hold(true) }) {
                        control = this
                        launch { run() }
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    // Without Android's list the call still talks: the sound follows the phone's own choice.
                    Trace.line("android/call", "telecom refused: ${e.javaClass.simpleName} ${e.message}")
                    app.getSystemService(AudioManager::class.java).mode = AudioManager.MODE_IN_COMMUNICATION
                    done.await()
                    app.getSystemService(AudioManager::class.java).mode = AudioManager.MODE_NORMAL
                }
            }
        }

        private suspend fun CallControlScope.run() {
            launch { availableEndpoints.collect { ends -> show { it.copy(routes = ends.map(::route)) } } }
            launch { currentCallEndpoint.collect { end -> show { it.copy(route = route(end)) } } }
            launch {
                answered.await()
                if (call.incoming) answer(if (wantsCamera) CallAttributesCompat.CALL_TYPE_VIDEO_CALL else CallAttributesCompat.CALL_TYPE_AUDIO_CALL)
                else setActive()
            }
            launch { disconnect(done.await()) }
        }

        private fun show(change: (CallView) -> CallView) {
            val now = view.value ?: return
            if (now.call.id == call.id && now.ended == null) view.value = change(now)
        }

        private fun route(end: CallEndpointCompat) = Route(when (end.type) {
            CallEndpointCompat.TYPE_EARPIECE -> Route.Kind.EARPIECE
            CallEndpointCompat.TYPE_SPEAKER -> Route.Kind.SPEAKER
            CallEndpointCompat.TYPE_WIRED_HEADSET -> Route.Kind.HEADSET
            CallEndpointCompat.TYPE_BLUETOOTH -> Route.Kind.BLUETOOTH
            else -> Route.Kind.OTHER
        }, end.name.toString(), end)

        private fun hold(on: Boolean) {
            val now = view.value ?: return
            show { it.copy(held = on) }
            media?.mute(on || now.call.muted)
        }

        fun answered() { answered.complete(Unit) }

        fun route(route: Route) {
            control?.launch { control?.requestEndpointChange(route.endpoint) }
        }

        fun end(outcome: String?) {
            done.complete(DisconnectCause(when (outcome) {
                "missed" -> DisconnectCause.MISSED
                "declined" -> DisconnectCause.REJECTED
                "connection_lost", "failed" -> DisconnectCause.ERROR
                null -> DisconnectCause.LOCAL
                else -> DisconnectCause.REMOTE
            }))
            // Android may never answer; the next call must not find this one's list entry.
            job?.let { job -> scope.launch { delay(3_000); job.cancel() } }
        }
    }
}

/** The ring of a call that comes, and the tone of one that waits for an answer. */
private class Ringer(private val app: Context) {
    private var player: MediaPlayer? = null
    private var playing: String? = null
    private val vibrator = app.getSystemService(Vibrator::class.java)

    suspend fun follow(call: Call, core: OmniCore) {
        val waits = call.phase == CallPhase.OUTGOING || call.groupId != null && !call.rings && call.people.size < 2
        val kind = if (call.rings) "ring" else if (waits) "tone" else null
        if (kind == playing) return
        stop()
        if (kind == null) return
        playing = kind
        val sounds = try { core.callSounds() } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            null
        }
        if (playing != kind) return
        if (call.rings) vibrate()
        if (sounds?.on == false) return
        val group = call.groupId != null
        val sound = if (call.rings) sounds?.let { if (group) it.groupIncoming else it.incoming } ?: "incoming-puls"
            else sounds?.let { if (group) it.groupOutgoing else it.outgoing } ?: "outgoing-puls"
        if (sound == NotificationSounds.NONE) return
        player = NotificationSounds.loop(app, sound, AudioAttributes.Builder()
            .setUsage(if (call.rings) AudioAttributes.USAGE_NOTIFICATION_RINGTONE else AudioAttributes.USAGE_VOICE_COMMUNICATION_SIGNALLING)
            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION).build())
    }

    private fun vibrate() {
        if (app.getSystemService(AudioManager::class.java).ringerMode == AudioManager.RINGER_MODE_SILENT) return
        val pattern = VibrationEffect.createWaveform(longArrayOf(0, 700, 900), 0)
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            vibrator.vibrate(pattern, VibrationAttributes.createForUsage(VibrationAttributes.USAGE_RINGTONE))
        } else @Suppress("DEPRECATION") {
            vibrator.vibrate(pattern, AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE).build())
        }
    }

    fun stop() {
        playing = null
        vibrator.cancel()
        player?.release()
        player = null
    }
}
