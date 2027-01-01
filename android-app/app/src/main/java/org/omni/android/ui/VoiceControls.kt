package org.omni.android.ui

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.MediaDataSource
import android.media.MediaPlayer
import android.media.MediaRecorder
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.widget.Toast
import android.util.Base64
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.res.painterResource
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.*
import org.omni.android.R
import org.omni.android.core.*

internal fun duration(ms: Int): String = "%d:%02d".format(ms / 60000, ms / 1000 % 60)

private class StreamSource(private val file: MediaFile) : MediaDataSource() {
    override fun getSize() = file.size
    override fun readAt(position: Long, buffer: ByteArray, offset: Int, size: Int) =
        if (size == 0) 0 else file.read(position, buffer, offset, size)
    override fun close() = file.close()
}

internal class ChatAudio(
    private val app: Context,
    private val actions: UiActions,
) {
    // Its own, not the screen's: a turn of the phone makes the screen anew, the recording goes on.
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    var recording by mutableStateOf(false)
        private set
    var draft by mutableStateOf<ParcelFileDescriptor?>(null)
        private set
    var elapsed by mutableIntStateOf(0)
        private set
    var playing by mutableStateOf<String?>(null)
        private set
    var position by mutableIntStateOf(0)
        private set
    var paused by mutableStateOf(false)
        private set
    /** The loudest of each tenth of a second, as the microphone heard it. */
    val levels = mutableStateListOf<Int>()
    /** The round video message playing in the chat: one sound at a time. */
    var circle by mutableStateOf<String?>(null)
        private set
    private var capture: Job? = null
    private var playback: Job? = null
    private var player: MediaPlayer? = null
    private var finish = false
    private var sending = false
    private val manager = app.getSystemService(AudioManager::class.java)
    private val attrs = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA)
        .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build()
    private val focus = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
        .setAudioAttributes(attrs).setOnAudioFocusChangeListener { if (it < 0) stopPlayer() }.build()

    fun notice(message: String) = Toast.makeText(app, message, Toast.LENGTH_SHORT).show()

    fun playCircle(id: String?) {
        stopPlayer()
        if (!recording) circle = id
    }

    fun record() {
        if (recording || draft != null || capture?.isActive == true) return
        stopPlayer()
        finish = false
        sending = false
        elapsed = 0
        levels.clear()
        recording = true
        capture = scope.launch {
            var file: ParcelFileDescriptor? = null
            var mic: MediaRecorder? = null
            try {
                withContext(Dispatchers.IO) {
                    val descriptor = temporaryMedia(app)
                    file = descriptor
                    mic = voiceRecorder(app, descriptor)
                    mic!!.start()
                }
                val start = SystemClock.elapsedRealtime()
                while (!finish && elapsed < 899000) {
                    delay(100)
                    elapsed = (SystemClock.elapsedRealtime() - start).toInt()
                    levels += mic!!.maxAmplitude
                }
                withContext(Dispatchers.IO) { mic!!.stop() }
                check(elapsed >= 500 && checkNotNull(file).statSize > 0)
                draft = file
                file = null
                if (sending) send()
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                notice(if (finish && elapsed < 500) tr("Слишком короткая запись") else tr("Не удалось записать звук"))
            } finally {
                mic?.release()
                file?.close()
                recording = false
            }
        }
    }

    /** Ends the recording; sent at once, or kept to be heard first. */
    fun finishRecording(send: Boolean) {
        sending = send
        finish = true
    }

    /** The shape drawn in the bubble: 64 bars, loud against the recording's own loudest, as on the desktop. */
    fun waveform(): ByteArray {
        if (levels.isEmpty()) return ByteArray(0)
        val peaks = IntArray(minOf(64, levels.size))
        levels.forEachIndexed { at, level -> (at * peaks.size / levels.size).let { peaks[it] = maxOf(peaks[it], level) } }
        // The floor: silence draws low, not as loud as speech.
        val top = maxOf(peaks.max(), 650).toFloat()
        return ByteArray(peaks.size) { (255 * kotlin.math.sqrt(peaks[it] / top)).toInt().coerceIn(0, 255).toByte() }
    }

    fun stopPlayer() {
        playback?.cancel()
        playback = null
        player?.release()
        player = null
        if (playing != null) manager.abandonAudioFocusRequest(focus)
        playing = null
        paused = false
        position = 0
        circle = null
    }

    fun seek(part: Float, length: Int) {
        val active = player ?: return
        try {
            active.seekTo((part * length).toInt())
            position = active.currentPosition
        } catch (_: IllegalStateException) { stopPlayer() }
    }

    fun seekOrPlay(id: String, part: Float, length: Int) = if (playing == id) seek(part, length) else toggle(id)

    /** The chat is not in front any more: what was recorded so far waits as a draft. */
    fun background() {
        if (recording && !finish) finishRecording(send = false)
        stopPlayer()
    }

    fun discard() {
        capture?.cancel()
        stopPlayer()
        draft?.close()
        draft = null
    }

    fun send() {
        stopPlayer()
        draft?.let { actions.sendVoice(it, waveform(), ::discard) }
    }

    fun toggle(id: String) {
        if (recording) return
        if (id == playing) {
            val active = player ?: return
            try {
                if (paused) active.start() else active.pause()
                paused = !paused
            } catch (_: IllegalStateException) { stopPlayer() }
            return
        }
        stopPlayer()
        playing = id
        playback = scope.launch {
            var local: MediaPlayer? = null
            var source: MediaFile? = null
            try {
                if (id != DRAFT) source = checkNotNull(actions.openMedia(id))
                withContext(Dispatchers.IO) {
                    val p = MediaPlayer()
                    local = p
                    p.setAudioAttributes(attrs)
                    if (source != null) p.setDataSource(StreamSource(source))
                    else checkNotNull(draft).dup().use {
                        it.rewind()
                        p.setDataSource(it.fileDescriptor)
                    }
                    p.prepare()
                }
                val p = checkNotNull(local)
                check(manager.requestAudioFocus(focus) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED)
                player = p
                local = null
                p.setOnCompletionListener { if (it === player) stopPlayer() }
                p.setOnErrorListener { failed, _, _ ->
                    if (failed === player) stopPlayer()
                    true
                }
                p.start()
                while (isActive) {
                    if (!paused) position = p.currentPosition
                    delay(if (paused) 200 else 50)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                stopPlayer()
                notice(tr("Не удалось воспроизвести запись"))
            } finally {
                local?.release()
                source?.close()
            }
        }
    }

    companion object {
        const val DRAFT = "draft"
        /** Handed from the screen a turn of the phone closes to the one it opens, with its chat. */
        private var kept: Pair<String?, ChatAudio>? = null

        fun of(chat: String?, app: Context, actions: UiActions): ChatAudio {
            val (from, audio) = kept ?: return ChatAudio(app, actions)
            kept = null
            if (from == chat && audio.actions === actions) return audio
            audio.discard()
            return ChatAudio(app, actions)
        }

        fun keep(chat: String?, audio: ChatAudio) {
            kept?.second?.discard()
            kept = chat to audio
        }
    }
}

@Composable
internal fun rememberAudio(chat: String?, actions: UiActions): ChatAudio {
    val app = LocalContext.current.applicationContext
    val activity = LocalActivity.current
    val audio = remember(actions) { ChatAudio.of(chat, app, actions) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    DisposableEffect(audio, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP && activity?.isChangingConfigurations != true) audio.background()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            if (activity?.isChangingConfigurations == true) ChatAudio.keep(chat, audio) else audio.discard()
        }
    }
    // A locked recording has no finger on the screen: it went off, and the recording with it.
    if (audio.recording) KeepOn()
    return audio
}

/** Bars of a voice message; what has been heard is drawn full. */
@Composable
internal fun Bars(values: List<Float>, done: Float, modifier: Modifier) {
    val color = MaterialTheme.colorScheme.primary
    Canvas(modifier) {
        val step = 4.dp.toPx()
        val wide = 2.5.dp.toPx()
        val count = (size.width / step).toInt().coerceAtLeast(1)
        repeat(count) { bar ->
            val value = if (values.isEmpty()) 0f else values[bar * values.size / count]
            val height = maxOf(wide, value * size.height)
            drawRoundRect(if ((bar + .5f) / count <= done) color else color.copy(alpha = .35f),
                Offset(bar * step, (size.height - height) / 2), Size(wide, height), CornerRadius(wide / 2))
        }
    }
}

@Composable
internal fun VoicePlayer(audio: ChatAudio, id: String, length: Int, waveform: String?, modifier: Modifier = Modifier,
                         tail: @Composable () -> Unit = {}) {
    val active = audio.playing == id
    val position = if (active) audio.position else 0
    val bytes = remember(waveform) {
        try { waveform?.let { Base64.decode(it, Base64.DEFAULT) } ?: ByteArray(0) } catch (_: IllegalArgumentException) { ByteArray(0) }
    }
    VoicePlayer(audio, id, length, bytes, position, modifier, tail)
}

@Composable
private fun VoicePlayer(audio: ChatAudio, id: String, length: Int, waveform: ByteArray, position: Int, modifier: Modifier,
                        tail: @Composable () -> Unit = {}) {
    val active = audio.playing == id
    val values = remember(waveform) { waveform.map { (it.toInt() and 0xff) / 255f } }
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        FilledIconButton(onClick = { audio.toggle(id) }, enabled = !audio.recording, modifier = Modifier.size(44.dp)) {
            if (active && !audio.paused) Icon(painterResource(R.drawable.ic_pause), tr("Пауза"))
            else Icon(Icons.Default.PlayArrow, tr("Воспроизвести"))
        }
        Column(Modifier.weight(1f).padding(start = 10.dp, end = 4.dp)) {
            Bars(values, position.toFloat() / length.coerceAtLeast(1), Modifier.fillMaxWidth().height(26.dp)
                .pointerInput(id, length) { detectTapGestures { audio.seekOrPlay(id, it.x / size.width, length) } })
            Row(Modifier.fillMaxWidth(), Arrangement.SpaceBetween, Alignment.CenterVertically) {
                Text(duration(if (active) position else length), style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                tail()
            }
        }
    }
}

/** A recording kept to be heard before it goes. */
@Composable
internal fun VoiceDraft(audio: ChatAudio, busy: Boolean) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        IconButton(onClick = audio::discard, enabled = !busy) {
            Icon(Icons.Default.Delete, tr("Удалить запись"), tint = MaterialTheme.colorScheme.error)
        }
        val shape = remember(audio.draft) { audio.waveform() }
        VoicePlayer(audio, ChatAudio.DRAFT, audio.elapsed, shape,
            if (audio.playing == ChatAudio.DRAFT) audio.position else 0, Modifier.weight(1f))
        FilledIconButton(onClick = audio::send, enabled = !busy, modifier = Modifier.size(44.dp)) {
            Icon(Icons.AutoMirrored.Filled.Send, tr("Отправить"))
        }
    }
}
