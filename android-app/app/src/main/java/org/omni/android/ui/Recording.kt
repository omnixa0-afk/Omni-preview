package org.omni.android.ui

import android.Manifest
import android.content.Context
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.*
import androidx.compose.animation.core.*
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.KeyboardArrowUp
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.changedToUpIgnoreConsumed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.*
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.omni.android.R
import org.omni.android.core.tr

/** A press shorter than this switches between voice and video; a longer one records. */
private const val HOLD_MS = 200L
private val LOCK_AT = 80.dp
private val CANCEL_AT = 100.dp

/**
 * Voice and round video messages from one button, as messengers do it: a tap switches between the two,
 * holding records and letting go sends, up keeps recording without the finger, left throws it away.
 */
@Stable
internal class Recording(private val context: Context, private val audio: ChatAudio, private val actions: UiActions,
                         private val ask: (Array<String>) -> Unit) {
    private val prefs = context.getSharedPreferences("composer", 0)
    val circle = CircleTake(context.applicationContext, audio::notice)
    var video by mutableStateOf(prefs.getBoolean("video", false))
        private set
    /** The recording goes on without the finger. */
    var locked by mutableStateOf(audio.recording)
        private set
    /** Where the finger is from where it went down; never right or down. */
    var drag by mutableStateOf(Offset.Zero)
    val active get() = audio.recording || circle.open
    val elapsed get() = if (circle.open) circle.elapsed.toInt() else audio.elapsed

    fun switch() {
        video = !video
        prefs.edit().putBoolean("video", video).apply()
        audio.notice(if (video) tr("Удерживайте, чтобы записать видео") else tr("Удерживайте, чтобы записать голос"))
    }

    fun begin(hands: Boolean): Boolean {
        val needed = if (video) arrayOf(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO) else arrayOf(Manifest.permission.RECORD_AUDIO)
        if (!context.may(*needed)) {
            ask(needed)
            return false
        }
        drag = Offset.Zero
        locked = !hands
        audio.stopPlayer()
        if (video) circle.open(::send) else audio.record()
        return active
    }

    fun lock() {
        drag = Offset.Zero
        locked = true
    }

    fun cancel() {
        drag = Offset.Zero
        locked = false
        if (circle.open) circle.close() else audio.discard()
    }

    /** Ends the recording and sends it; a video that failed to go waits here to be sent again. */
    fun finish() {
        drag = Offset.Zero
        locked = true
        if (!circle.open) audio.finishRecording(send = true) else circle.draft?.let { send() } ?: circle.finish()
    }

    private fun send() {
        locked = true
        circle.draft?.let { actions.sendVideoNote(it, circle::close) }
    }
}

@Composable
internal fun rememberRecording(audio: ChatAudio, actions: UiActions): Recording {
    val context = LocalContext.current
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { given ->
        if (given.isNotEmpty() && !given.values.all { it }) audio.notice(
            if (Manifest.permission.CAMERA in given) tr("Для видеосообщений нужен доступ к камере и микрофону")
            else tr("Для голосовых нужен доступ к микрофону"))
    }
    val recording = remember(audio, actions) { Recording(context, audio, actions, permission::launch) }
    DisposableEffect(recording) { onDispose { recording.circle.close() } }
    if (recording.active) BackHandler { recording.cancel() }
    return recording
}

/** What stands in place of the text field while something is recorded. */
@Composable
internal fun RecordingBar(recording: Recording, audio: ChatAudio, modifier: Modifier) {
    val appear = rememberAppear()
    Row(modifier.graphicsLayer {
        translationX = (1 - appear.value) * 60.dp.toPx()
        alpha = appear.value.coerceIn(0f, 1f)
    }.pointerInput(Unit) { detectTapGestures { } }.padding(start = 14.dp), verticalAlignment = Alignment.CenterVertically) {
        val blink by rememberInfiniteTransition(label = "recording").animateFloat(1f, .2f,
            infiniteRepeatable(tween(700), RepeatMode.Reverse), label = "dot")
        Box(Modifier.size(10.dp).alpha(blink).background(MaterialTheme.colorScheme.error, CircleShape))
        Text(duration(recording.elapsed), Modifier.padding(horizontal = 10.dp), style = MaterialTheme.typography.bodyLarge)
        if (!recording.locked) {
            Text("‹  " + tr("Влево — отмена"), Modifier.weight(1f).clipToBounds().graphicsLayer {
                translationX = recording.drag.x / 2
                alpha = (1 + recording.drag.x / CANCEL_AT.toPx()).coerceIn(0f, 1f)
            }, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
        } else {
            if (audio.recording) {
                Bars(audio.levels.takeLast(48).map { (it / 12000f).coerceIn(0f, 1f) }.let { List(48 - it.size) { 0f } + it }, 1f,
                    Modifier.weight(1f).height(28.dp))
                IconButton(onClick = { audio.finishRecording(send = false) }) {
                    Icon(painterResource(R.drawable.ic_pause), tr("Остановить и прослушать"))
                }
            } else Spacer(Modifier.weight(1f))
            TextButton(onClick = recording::cancel) { Text(tr("Отмена")) }
        }
    }
}

/** The one button of voice and video; while a recording is locked it sends. */
@Composable
internal fun RecordButton(recording: Recording, audio: ChatAudio, enabled: Boolean, modifier: Modifier) {
    val feel = LocalHapticFeedback.current
    val held = recording.active && !recording.locked
    val sends = recording.active && recording.locked
    var pressed by remember { mutableStateOf(false) }
    // It answers the finger at once, before it is known whether this is a tap or a recording.
    val size by animateFloatAsState(if (held) 1.35f else if (pressed) .88f else 1f,
        spring(Spring.DampingRatioMediumBouncy, Spring.StiffnessMedium), label = "size")
    val loud by animateFloatAsState(if (held && audio.recording) ((audio.levels.lastOrNull() ?: 0) / 12000f).coerceIn(0f, 1f) else 0f,
        tween(120), label = "loud")
    val back by animateFloatAsState(recording.drag.x, if (held) snap() else spring(), label = "back")
    val label = if (sends) tr("Отправить") else if (recording.video) tr("Записать видеосообщение") else tr("Записать голосовое сообщение")
    val other = if (recording.video) tr("Переключить на голос") else tr("Переключить на видео")
    // The gesture is read here, not on the button: the button follows the finger, and a distance measured on
    // something that moves with it comes out short.
    Box(modifier.pointerInput(recording, enabled) {
        if (!enabled) return@pointerInput
        awaitEachGesture {
            val down = awaitFirstDown()
            down.consume()
            pressed = true
            try {
            if (recording.active) {
                if (waitForUpOrCancellation() != null) recording.finish()
                return@awaitEachGesture
            }
            var tapped = false
            val short = withTimeoutOrNull(HOLD_MS) { tapped = waitForUpOrCancellation() != null; true }
            if (short == true) {
                if (tapped) recording.switch()
                return@awaitEachGesture
            }
            if (!recording.begin(hands = true)) return@awaitEachGesture
            feel.performHapticFeedback(HapticFeedbackType.LongPress)
            while (true) {
                val finger = awaitPointerEvent().changes.find { it.id == down.id } ?: break
                // It ended on its own (the longest allowed, or the app was left).
                if (!recording.active) break
                val moved = finger.position - down.position
                // Both before the lift: a quick swipe comes together with it.
                if (-moved.x > CANCEL_AT.toPx() && -moved.x > -moved.y) {
                    recording.cancel()
                    feel.performHapticFeedback(HapticFeedbackType.LongPress)
                    break
                }
                if (-moved.y > LOCK_AT.toPx() && -moved.y > -moved.x) {
                    recording.lock()
                    feel.performHapticFeedback(HapticFeedbackType.LongPress)
                    break
                }
                if (finger.changedToUpIgnoreConsumed()) {
                    // Taken away by the system, not lifted: nothing is sent that was not let go.
                    if (finger.isConsumed) recording.lock() else recording.finish()
                    break
                }
                finger.consume()
                recording.drag = Offset(minOf(moved.x, 0f), minOf(moved.y, 0f))
            }
            } finally { pressed = false }
        }
    }) {
        if (held && !recording.circle.open) LockHint(recording, Modifier.align(Alignment.BottomCenter))
        // The voice around the button: it is seen that the microphone hears.
        if (held) Box(Modifier.fillMaxSize().graphicsLayer {
            scaleX = size * (1.1f + loud * .6f)
            scaleY = scaleX
            translationX = back
        }.background(MaterialTheme.colorScheme.primary.copy(alpha = .25f), CircleShape))
        Surface(Modifier.fillMaxSize().graphicsLayer {
            scaleX = size
            scaleY = size
            translationX = back
        }.semantics {
            role = Role.Button
            contentDescription = label
            if (!enabled) disabled()
            // Without a finger to hold: starts at once and is sent by the next press.
            onClick { if (enabled) { if (sends) recording.finish() else recording.begin(hands = false) }; true }
            if (!recording.active) customActions = listOf(CustomAccessibilityAction(other) { recording.switch(); true })
        }, shape = CircleShape, color = MaterialTheme.colorScheme.primary) {
            Box(contentAlignment = Alignment.Center) {
                val icon = if (sends) null else if (recording.video) R.drawable.ic_circle_video else R.drawable.ic_mic
                AnimatedContent(icon, transitionSpec = {
                    (scaleIn(tween(180), .3f) + fadeIn(tween(180))) togetherWith (scaleOut(tween(140), .3f) + fadeOut(tween(140)))
                }, label = "icon") {
                    if (it == null) Icon(Icons.AutoMirrored.Filled.Send, null, Modifier.size(20.dp))
                    else Icon(painterResource(it), null, Modifier.size(20.dp))
                }
            }
        }
    }
}

/** From nothing to whole, once, with a little spring. */
@Composable
internal fun rememberAppear(): Animatable<Float, AnimationVector1D> {
    val appear = remember { Animatable(0f) }
    LaunchedEffect(Unit) { appear.animateTo(1f, spring(.7f, Spring.StiffnessMediumLow)) }
    return appear
}

/** Above the button: up keeps the recording going without the finger. */
@Composable
internal fun LockHint(recording: Recording, modifier: Modifier) {
    val bob by rememberInfiniteTransition(label = "lock").animateFloat(0f, -6f,
        infiniteRepeatable(tween(600), RepeatMode.Reverse), label = "arrow")
    val appear = rememberAppear()
    // Drawn over the messages and taking no room among them.
    Box(modifier.wrapContentHeight(Alignment.Bottom, unbounded = true)) {
        Surface(Modifier.padding(bottom = 66.dp).graphicsLayer {
            translationY = recording.drag.y / 3 + (1 - appear.value) * 40.dp.toPx()
            alpha = appear.value.coerceIn(0f, 1f)
        },
            shape = RoundedCornerShape(24.dp), color = MaterialTheme.colorScheme.surfaceContainerHigh, shadowElevation = 3.dp) {
            Column(Modifier.padding(horizontal = 8.dp, vertical = 12.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                Icon(Icons.Default.Lock, null, Modifier.size(20.dp))
                Icon(Icons.Default.KeyboardArrowUp, null, Modifier.graphicsLayer { translationY = bob.dp.toPx() })
            }
        }
    }
}
