package org.omni.android.ui

import android.annotation.SuppressLint
import android.content.Context
import android.os.ParcelFileDescriptor
import android.util.Rational
import android.view.Surface
import androidx.camera.core.CameraSelector
import androidx.camera.core.MirrorMode
import androidx.camera.core.Preview
import androidx.camera.core.UseCaseGroup
import androidx.camera.core.ViewPort
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.lifecycle.awaitInstance
import androidx.camera.video.ExperimentalPersistentRecording
import androidx.camera.video.FallbackStrategy
import androidx.camera.video.FileDescriptorOutputOptions
import androidx.camera.video.Quality
import androidx.camera.video.QualitySelector
import androidx.camera.video.Recorder
import androidx.camera.video.Recording
import androidx.camera.video.VideoCapture
import androidx.camera.video.VideoRecordEvent
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.layout.positionInWindow
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.*
import androidx.compose.ui.window.Popup
import androidx.compose.ui.window.PopupPositionProvider
import androidx.compose.ui.window.PopupProperties
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import org.omni.android.R
import org.omni.android.core.*

private const val LONGEST_MS = 60_000L
private const val LARGEST = 31L * 1024 * 1024

/**
 * A round video message being recorded: [open] from the press until it has gone. The recording starts when
 * the camera is ready and goes on through a change of camera; it ends as a whole MP4 or as nothing.
 */
@Stable
internal class CircleTake(private val context: Context, private val notice: (String) -> Unit) {
    var open by mutableStateOf(false)
        private set
    var elapsed by mutableLongStateOf(0L)
        private set
    /** Whole, and not sent yet. */
    var draft by mutableStateOf<ParcelFileDescriptor?>(null)
        private set
    private var whole: () -> Unit = {}
    private var take: Recording? = null

    fun open(whole: () -> Unit) {
        this.whole = whole
        elapsed = 0
        open = true
    }

    @androidx.annotation.OptIn(ExperimentalPersistentRecording::class)
    @SuppressLint("MissingPermission") // Asked for before the recorder opens.
    fun start(output: VideoCapture<Recorder>) {
        if (!open || take != null || draft != null) return
        val target = temporaryMedia(context)
        lateinit var mine: Recording
        mine = output.output.prepareRecording(context, FileDescriptorOutputOptions.Builder(target)
            .setDurationLimitMillis(LONGEST_MS).setFileSizeLimit(LARGEST).build())
            .withAudioEnabled().asPersistentRecording().start(ContextCompat.getMainExecutor(context)) { event ->
                val current = take === mine
                val length = event.recordingStats.recordedDurationNanos / 1_000_000
                if (current) elapsed = length
                if (event !is VideoRecordEvent.Finalize) return@start
                val good = event.error in listOf(VideoRecordEvent.Finalize.ERROR_NONE,
                    VideoRecordEvent.Finalize.ERROR_DURATION_LIMIT_REACHED, VideoRecordEvent.Finalize.ERROR_FILE_SIZE_LIMIT_REACHED)
                if (!current) return@start target.close() // Thrown away.
                take = null
                if (good && length >= 500) {
                    draft = target
                    return@start whole()
                }
                target.close()
                Trace.line("android/circle", "recording ended: error=${event.error} ms=$length")
                if (length < 500) notice(tr("Слишком короткая запись")) else notice(tr("Не удалось записать видео"))
                close()
            }
        take = mine
    }

    /** Ends the recording; [open]'s callback gets the whole file. */
    fun finish() {
        take?.stop() ?: run {
            notice(tr("Слишком короткая запись"))
            close()
        }
    }

    /** Throws away what is recorded; after a send — only what is left of it here. */
    fun close() {
        val dropped = take
        take = null
        dropped?.stop()
        draft?.close()
        draft = null
        open = false
    }
}

/** The round picture over the messages while [take] records. Lets the finger on the button through. */
@Composable
internal fun CircleView(recording: org.omni.android.ui.Recording, notice: (String) -> Unit) {
    val take = recording.circle
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    var front by rememberSaveable { mutableStateOf(true) }
    var both by remember { mutableStateOf(false) }
    var ready by remember { mutableStateOf(false) }
    val view = remember {
        PreviewView(context).apply {
            // A surface view would not be cut to the circle.
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
    }
    val output = remember {
        VideoCapture.Builder(Recorder.Builder().setQualitySelector(QualitySelector.from(Quality.SD,
            FallbackStrategy.lowerQualityOrHigherThan(Quality.SD))).setTargetVideoEncodingBitRate(1_200_000).build())
            .setMirrorMode(MirrorMode.MIRROR_MODE_ON_FRONT_ONLY).build()
    }
    LifecycleEventEffect(Lifecycle.Event.ON_STOP) { take.close() }
    KeepOn()
    LaunchedEffect(front) {
        ready = false
        val provider = ProcessCameraProvider.awaitInstance(context)
        try {
            both = provider.hasCamera(CameraSelector.DEFAULT_FRONT_CAMERA) && provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA)
            val camera = if (front && provider.hasCamera(CameraSelector.DEFAULT_FRONT_CAMERA)) CameraSelector.DEFAULT_FRONT_CAMERA
                else CameraSelector.DEFAULT_BACK_CAMERA
            val preview = Preview.Builder().build().apply { surfaceProvider = view.surfaceProvider }
            // The square is cut by the camera's own pipeline: the file is square, as a round one must be.
            val square = ViewPort.Builder(Rational(1, 1), view.display?.rotation ?: Surface.ROTATION_0).build()
            provider.unbindAll()
            provider.bindToLifecycle(owner, camera, UseCaseGroup.Builder().setViewPort(square)
                .addUseCase(preview).addUseCase(output).build())
            take.start(output)
            ready = true
            kotlinx.coroutines.awaitCancellation()
        } catch (e: kotlinx.coroutines.CancellationException) {
            throw e
        } catch (e: Exception) {
            Trace.line("android/circle", "camera did not open: ${e.javaClass.simpleName} ${e.message}")
            notice(tr("Не удалось открыть камеру"))
            take.close()
        } finally {
            provider.unbindAll()
        }
    }
    // Everything above the composer: the button under the finger stays in the chat's own window.
    val above = remember {
        object : PopupPositionProvider {
            override fun calculatePosition(anchorBounds: IntRect, windowSize: IntSize, layoutDirection: LayoutDirection, popupContentSize: IntSize) =
                IntOffset(0, anchorBounds.top - popupContentSize.height)
        }
    }
    var top by remember { mutableIntStateOf(0) }
    val appear = rememberAppear()
    Box(Modifier.fillMaxWidth().onGloballyPositioned { top = it.positionInWindow().y.toInt() }) {
        if (top > 0) Popup(above, properties = PopupProperties(focusable = false, clippingEnabled = false)) {
            Box(Modifier.fillMaxWidth().height(with(LocalDensity.current) { top.toDp() })
                .drawBehind { drawRect(Color.Black, alpha = .8f * appear.value.coerceIn(0f, 1f)) }, contentAlignment = Alignment.Center) {
                Box(Modifier.graphicsLayer {
                    scaleX = .5f + appear.value / 2
                    scaleY = scaleX
                    alpha = appear.value.coerceIn(0f, 1f)
                }.padding(24.dp).widthIn(max = 340.dp).aspectRatio(1f), contentAlignment = Alignment.Center) {
                    AndroidView({ view }, Modifier.fillMaxSize().padding(8.dp).clip(CircleShape))
                    if (!ready || take.draft != null) CircularProgressIndicator(color = Color.White)
                    CircularProgressIndicator({ take.elapsed.toFloat() / LONGEST_MS }, Modifier.fillMaxSize(),
                        color = MaterialTheme.colorScheme.error, trackColor = Color.White.copy(alpha = .15f), strokeWidth = 4.dp)
                }
                if (both && take.draft == null) FilledTonalIconButton({ front = !front }, Modifier.align(Alignment.BottomStart).padding(16.dp).size(48.dp)) {
                    Icon(painterResource(R.drawable.ic_camera_switch), tr("Другая камера"))
                }
                if (!recording.locked) LockHint(recording, Modifier.align(Alignment.BottomEnd).padding(end = 12.dp))
            }
        }
    }
}
