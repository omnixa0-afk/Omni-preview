package org.omni.android.ui

import android.content.Context
import android.net.Uri
import androidx.annotation.OptIn
import androidx.compose.foundation.AndroidEmbeddedExternalSurface
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.BaseDataSource
import androidx.media3.datasource.DataSpec
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import kotlin.math.abs
import kotlinx.coroutines.delay
import org.omni.android.R
import org.omni.android.core.*

/** The player's reads, answered by the core: a file still downloading is waited for where it is read. */
@OptIn(UnstableApi::class)
private class CoreSource(private val file: MediaFile) : BaseDataSource(false) {
    private var at = 0L
    private var left = 0L
    private var uri: Uri? = null

    override fun open(spec: DataSpec): Long {
        transferInitializing(spec)
        uri = spec.uri
        at = spec.position
        left = if (spec.length == C.LENGTH_UNSET.toLong()) file.size - at else spec.length
        transferStarted(spec)
        return left
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) return 0
        if (left <= 0) return C.RESULT_END_OF_INPUT
        val count = file.read(at, buffer, offset, minOf(left, length.toLong()).toInt())
        if (count < 0) return C.RESULT_END_OF_INPUT
        at += count
        left -= count
        bytesTransferred(count)
        return count
    }

    override fun getUri() = uri
    override fun close() {
        if (uri != null) transferEnded()
        uri = null
    }
}

/** A message's video being played; its state for the screen. */
@Stable
internal class Playback(private val player: ExoPlayer) : Player.Listener {
    var playing by mutableStateOf(false)
        private set
    var waiting by mutableStateOf(true)
        private set
    var ended by mutableStateOf(false)
        private set
    var failed by mutableStateOf(false)
        private set
    var ratio by mutableFloatStateOf(0f)
        private set
    var length by mutableLongStateOf(0L)
        private set
    val position get() = player.currentPosition
    val raw: ExoPlayer get() = player

    init { player.addListener(this) }

    override fun onEvents(source: Player, events: Player.Events) {
        playing = player.playWhenReady && player.playbackState != Player.STATE_ENDED
        waiting = player.playbackState == Player.STATE_BUFFERING
        ended = player.playbackState == Player.STATE_ENDED
        if (player.duration > 0) length = player.duration
    }

    override fun onVideoSizeChanged(size: VideoSize) {
        if (size.width > 0 && size.height > 0) ratio = size.width * size.pixelWidthHeightRatio / size.height
    }

    override fun onPlayerError(error: PlaybackException) {
        Trace.line("android/video", "playback failed: ${error.errorCodeName}")
        failed = true
    }

    fun toggle() {
        if (ended) player.seekTo(0)
        player.playWhenReady = !playing
    }

    fun seek(to: Long) = player.seekTo(to)
    fun pause() { player.playWhenReady = false }
}

/** Opens the message's file and plays it while shown; null until it is open. */
@OptIn(UnstableApi::class)
@Composable
private fun rememberPlayback(id: String, actions: UiActions, failed: () -> Unit): Playback? {
    val context: Context = LocalContext.current.applicationContext
    var playback by remember(id) { mutableStateOf<Playback?>(null) }
    LaunchedEffect(id) {
        val file = actions.openMedia(id) ?: return@LaunchedEffect failed()
        val player = ExoPlayer.Builder(context).build()
        try {
            player.setAudioAttributes(AudioAttributes.Builder().setUsage(C.USAGE_MEDIA)
                .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(), true)
            player.setHandleAudioBecomingNoisy(true)
            player.setMediaSource(ProgressiveMediaSource.Factory { CoreSource(file) }
                .createMediaSource(MediaItem.fromUri("omni://media")))
            playback = Playback(player)
            player.prepare()
            player.playWhenReady = true
            kotlinx.coroutines.awaitCancellation()
        } finally {
            playback = null
            // Closed first: a read waiting for the download would hold the release.
            file.close()
            player.release()
        }
    }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { playback?.pause() }
    return playback
}

@Composable
private fun Surface(playback: Playback, modifier: Modifier) {
    AndroidEmbeddedExternalSurface(modifier) {
        onSurface { surface, _, _ ->
            playback.raw.setVideoSurface(surface)
            surface.onDestroyed { playback.raw.clearVideoSurface(surface) }
        }
    }
}

/** A video in the viewer: plays at once, a tap shows or hides the controls. */
@Composable
internal fun VideoPlayer(message: Message, actions: UiActions, active: Boolean, bars: Boolean, setBars: (Boolean) -> Unit) {
    val file = message.attachment ?: return
    var failed by remember { mutableStateOf(false) }
    Box(Modifier.fillMaxSize().pointerInput(bars) { detectTapGestures { setBars(!bars) } }, contentAlignment = Alignment.Center) {
        val shape = if (file.width > 0 && file.height > 0) file.width.toFloat() / file.height else 1.6f
        // The page beside this one shows its frame, and does not play.
        val playback = if (active && !failed) rememberPlayback(message.id, actions) { failed = true } else null
        val ratio = playback?.ratio?.takeIf { it > 0f } ?: shape
        PictureTile(message.id, file, actions, Modifier.aspectRatio(ratio))
        if (playback != null) Surface(playback, Modifier.aspectRatio(ratio))
        if (failed || playback?.failed == true) {
            Text(tr("Не удалось воспроизвести видео"), Modifier.background(Color.Black.copy(alpha = .6f), CircleShape)
                .padding(horizontal = 16.dp, vertical = 8.dp), color = Color.White)
            return@Box
        }
        if (playback == null) return@Box
        if (playback.waiting && playback.playing) CircularProgressIndicator(color = Color.White)
        LaunchedEffect(playback.playing, bars) {
            if (playback.playing && bars) {
                delay(3500)
                setBars(false)
            }
        }
        if (bars || !playback.playing) {
            if (!playback.waiting || !playback.playing) FilledIconButton(playback::toggle, Modifier.size(64.dp),
                colors = IconButtonDefaults.filledIconButtonColors(Color.Black.copy(alpha = .5f), Color.White)) {
                if (playback.playing) Icon(painterResource(R.drawable.ic_pause), tr("Пауза"), Modifier.size(36.dp))
                else Icon(Icons.Default.PlayArrow, tr("Воспроизвести"), Modifier.size(36.dp))
            }
            SeekBar(playback, file.duration.toLong(), Modifier.align(Alignment.BottomCenter))
        }
    }
}

@Composable
private fun SeekBar(playback: Playback, known: Long, modifier: Modifier) {
    val length = playback.length.takeIf { it > 0 } ?: known.coerceAtLeast(1)
    var held by remember { mutableStateOf<Long?>(null) }
    var shown by remember { mutableLongStateOf(playback.position) }
    LaunchedEffect(playback, held == null) {
        while (held == null) withFrameMillis {
            val now = playback.position
            // After a jump the player still says the old place for a moment.
            if (playback.playing || abs(now - shown) > 250) shown = now
        }
    }
    Row(modifier.fillMaxWidth().background(Color.Black.copy(alpha = .45f)).navigationBarsPadding()
        .padding(horizontal = 14.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        val at = held ?: shown
        Text(duration(at.toInt()), color = Color.White, style = MaterialTheme.typography.labelMedium)
        Slider((at.toFloat() / length).coerceIn(0f, 1f), { held = (it * length).toLong() }, Modifier.weight(1f),
            onValueChangeFinished = {
                held?.let { shown = it; playback.seek(it) }
                held = null
            }, colors = SliderDefaults.colors(Color.White, Color.White, inactiveTrackColor = Color.White.copy(alpha = .3f)))
        Text(duration(length.toInt()), color = Color.White, style = MaterialTheme.typography.labelMedium)
    }
}

/** A round video message, played where it stands. */
@Composable
internal fun VideoNote(message: Message, act: LineActions, menu: () -> Unit) {
    val file = message.attachment ?: return
    val on = act.audio.circle == message.id
    val action = file.next(message.outgoing)
    Box(Modifier.size(220.dp).padding(4.dp).clip(CircleShape).combinedClickable(onLongClick = menu,
        onClickLabel = tr("Воспроизвести")) {
        when {
            !file.local -> if (action != null) act.actions.transfer(message.id, action)
            !on -> act.audio.playCircle(message.id)
        }
    }, contentAlignment = Alignment.Center) {
        PictureTile(message.id, file, act.actions, Modifier.fillMaxSize())
        if (on) CirclePlayer(message, act, menu)
        else {
            if (file.local) Box(Modifier.size(54.dp).background(Color.Black.copy(alpha = .45f), CircleShape), contentAlignment = Alignment.Center) {
                Icon(Icons.Default.PlayArrow, null, Modifier.size(34.dp), tint = Color.White)
            } else TransferButton(file, message.outgoing, start = { Icon(painterResource(R.drawable.ic_videocam), null) })
            Text(file.stateText().ifEmpty { duration(file.duration) }, Modifier.align(Alignment.BottomCenter).padding(bottom = 14.dp)
                .background(Color.Black.copy(alpha = .45f), CircleShape).padding(horizontal = 8.dp, vertical = 2.dp),
                color = Color.White, style = MaterialTheme.typography.labelSmall)
        }
    }
}

@Composable
private fun BoxScope.CirclePlayer(message: Message, act: LineActions, menu: () -> Unit) {
    val playback = rememberPlayback(message.id, act.actions) {
        act.audio.playCircle(null)
        act.audio.notice(tr("Не удалось воспроизвести запись"))
    }
    KeepOn()
    if (playback == null) {
        CircularProgressIndicator(color = Color.White)
        return
    }
    LaunchedEffect(playback.ended, playback.failed) {
        if (playback.failed) act.audio.notice(tr("Не удалось воспроизвести запись"))
        if (playback.ended || playback.failed) act.audio.playCircle(null)
    }
    Surface(playback, Modifier.fillMaxSize().clip(CircleShape))
    var done by remember { mutableFloatStateOf(0f) }
    LaunchedEffect(playback) {
        while (true) withFrameMillis {
            done = (playback.position.toFloat() / playback.length.coerceAtLeast(1)).coerceIn(0f, 1f)
        }
    }
    Box(Modifier.fillMaxSize().combinedClickable(onLongClick = menu, onClickLabel = tr("Пауза"), onClick = playback::toggle),
        contentAlignment = Alignment.Center) {
        if (!playback.playing) Icon(Icons.Default.PlayArrow, null, Modifier.size(54.dp)
            .background(Color.Black.copy(alpha = .45f), CircleShape).padding(10.dp), tint = Color.White)
    }
    CircularProgressIndicator({ done }, Modifier.fillMaxSize().padding(2.dp), color = Color.White,
        trackColor = Color.White.copy(alpha = .25f), strokeWidth = 3.dp)
}
