package org.omni.android.ui

import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.view.Choreographer
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.viewinterop.AndroidView
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.omni.android.CallCenter
import org.omni.android.CallMedia
import org.omni.android.Lease
import org.omni.android.core.Trace
import org.omni.android.core.NativeBridge

/**
 * Draws one sender's pictures into a surface, on a thread of its own: a decoder stuck in a driver costs
 * this picture alone, never the screen.
 */
private class Presenter(
    private val media: CallMedia, private val tag: ByteArray?, private val surface: Surface, private val size: (IntSize) -> Unit,
) : Choreographer.FrameCallback {
    private val thread = HandlerThread("omni-video", Process.THREAD_PRIORITY_DISPLAY).apply { start() }
    private val handler = Handler(thread.looper)
    private val gone = CountDownLatch(1)
    private var lease = 0L
    private var shown = 0L
    private var told = ""
    @Volatile private var stopped = false

    init { handler.post { Choreographer.getInstance().postFrameCallback(this) } }

    override fun doFrame(now: Long) {
        if (stopped) return
        if (lease == 0L && media.live != 0L) {
            lease = NativeBridge.receiverLease(media.live, tag)
            if (lease != 0L) {
                val code = NativeBridge.attachSurface(lease, surface)
                tell("attach", code)
                if (code != Lease.OK) letGo()
            }
        }
        if (lease == 0L) return Choreographer.getInstance().postFrameCallbackDelayed(this, 100)
        val code = NativeBridge.renderFrame(lease)
        if (code and 255 != Lease.SKIPPED) tell("draw", code and 255)
        if (code and 256 != 0) {
            val picture = NativeBridge.pictureSize(lease)
            if (picture != 0L && picture != shown) {
                shown = picture
                size(IntSize((picture shr 32).toInt(), picture.toInt()))
            }
        }
        if ((code and 255) == Lease.RETIRED || (code and 255) == Lease.UNKNOWN) letGo()
        Choreographer.getInstance().postFrameCallback(this)
    }

    /** Only what changes: a picture is drawn dozens of times a second. */
    private fun tell(what: String, code: Int) {
        val line = "$what code=$code"
        if (line == told) return
        told = line
        Trace.line("android/picture", line)
    }

    private fun letGo() {
        if (lease == 0L) return
        NativeBridge.attachSurface(lease, null)
        NativeBridge.releaseLease(lease)
        lease = 0
    }

    /** Back from here nothing draws into the surface, unless the decoder is stuck: then it holds the surface itself. */
    fun stop() {
        stopped = true
        handler.post {
            letGo()
            thread.quitSafely()
            gone.countDown()
        }
        gone.await(1, TimeUnit.SECONDS)
    }
}

/** Someone's picture ([tag]: whose, in a group call), whole; [fill] — to the edges when it stands as the screen does. */
@Composable
internal fun RemotePicture(media: CallMedia, tag: String?, fill: Boolean, modifier: Modifier = Modifier) {
    var picture by remember(media, tag) { mutableStateOf(IntSize.Zero) }
    BoxWithConstraints(modifier.clipToBounds(), contentAlignment = Alignment.Center) {
        val aspect = if (picture.width > 0 && picture.height > 0) picture.width.toFloat() / picture.height else 9f / 16
        val room = maxWidth / maxHeight
        val cover = fill && (aspect < 1) == (room < 1)
        val wide = (aspect > room) != cover
        val width = if (wide) maxWidth else maxHeight * aspect
        val height = if (wide) maxWidth / aspect else maxHeight
        key(media, tag) {
            RemoteSurface(media, tag, sharp = false, Modifier.requiredSize(width, height)) { size ->
                picture = size
                if (tag == null) media.pictureSize = size
            }
        }
    }
}

/** The picture itself, as large as it is laid out. [sharp]: it is kept in its own pixels, for looking close. */
@Composable
internal fun RemoteSurface(media: CallMedia, tag: String?, sharp: Boolean, modifier: Modifier, sized: (IntSize) -> Unit) {
    val told by rememberUpdatedState(sized)
    AndroidView({ context ->
        SurfaceView(context).apply {
            holder.addCallback(object : SurfaceHolder.Callback {
                private var presenter: Presenter? = null
                override fun surfaceCreated(holder: SurfaceHolder) {
                    presenter = Presenter(media, tag?.encodeToByteArray(), holder.surface) { size ->
                        post {
                            if (sharp) holder.setFixedSize(size.width, size.height)
                            told(size)
                        }
                    }
                }
                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
                override fun surfaceDestroyed(holder: SurfaceHolder) {
                    presenter?.stop()
                    presenter = null
                }
            })
        }
    }, modifier)
}

/** What our camera sees; the front one as in a mirror. */
@Composable
internal fun OwnPicture(calls: CallCenter, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val view = remember {
        PreviewView(context).apply {
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
    }
    val media = calls.media
    DisposableEffect(media) {
        media?.preview(view.surfaceProvider)
        onDispose { media?.preview(null) }
    }
    AndroidView({ view }, modifier.clipToBounds())
}
