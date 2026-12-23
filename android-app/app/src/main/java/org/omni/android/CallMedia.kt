package org.omni.android

import android.content.Context
import android.os.BatteryManager
import android.util.Size
import android.view.OrientationEventListener
import android.view.Surface
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.AspectRatioStrategy
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.lifecycle.awaitInstance
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import java.util.concurrent.Executors
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject
import org.omni.android.core.*

/** The codes of a lease on a sender or a receiver (`omni_call_media_*`). */
object Lease {
    const val OK = 0
    /** Not needed now: the sender paces what it takes. */
    const val SKIPPED = 1
    /** The session went: take a new lease. */
    const val RETIRED = 2
    const val UNKNOWN = 3
}

data class VideoSource(val width: Int, val height: Int, val generation: Long)

/** What the core says about the media of the call. */
data class MediaState(
    val pathDown: Boolean = false,
    val remoteVideo: Boolean = false,
    /** Senders of a group call whose picture comes, by tag. */
    /** Whose video we take in a group call; true while their picture is on the screen. */
    val senders: Map<String, Boolean> = emptyMap(),
    val camera: Boolean = false,
    val microphoneSilent: Boolean = false,
    val degrade: String? = null,
    val senderEpoch: Long = 0,
    val wanted: VideoSource? = null,
)

/**
 * [session]: control of a computer — its sound and picture come, nothing of ours goes.
 * A call's media, led by the core (call-media-in-core.md): it negotiates, builds the sessions and runs the
 * sound. This side opens the camera the core asks for, hands over its pictures and answers.
 */
class CallMedia(private val app: Context, private val core: OmniCore, private val key: String, private val session: Boolean) {
    val state = MutableStateFlow(MediaState())
    val front = MutableStateFlow(true)
    /** The other side's picture as it came last, in pixels. */
    var pictureSize = androidx.compose.ui.unit.IntSize.Zero
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val commands = Mutex()
    private var handle = 0L
    @Volatile private var stopped = false
    private val camera = CallCamera(app, { handle }, { state.value.senderEpoch })

    /** The core's handle while the call runs: what the pictures are drawn by. */
    val live get() = if (stopped) 0L else handle

    suspend fun start(muted: Boolean) {
        val setup = JSONObject().put("dialog_key", key).put("start_muted", muted).put("facts", facts())
        if (session) setup.put("sound", "computer_in").put("camera_not_needed", true)
        core.runLong("Не удалось начать звонок: нет звука.") { current ->
            checkNotNull(NativeBridge.startMedia(current, setup.bytes())).json()
            handle = current
        }
        scope.launch { watch() }
        scope.launch { front.collect { camera.turn(it) } }
    }

    private suspend fun facts() = withContext(Dispatchers.IO) {
        val formats = JSONArray()
        for ((width, height) in listOf(1920 to 1080, 1280 to 720, 640 to 480)) formats.put(JSONObject()
            .put("width", width).put("height", height).put("fps", 30).put("pixel_format", "nv12"))
        val charging = app.getSystemService(BatteryManager::class.java).isCharging
        JSONObject().put("camera_formats", formats).put("probe", probe(app) ?: JSONObject.NULL)
            .put("can_share_screen", false).put("on_battery", !charging).put("cpu_load", "low")
    }

    private suspend fun watch() {
        var seen = 0L
        while (!stopped) {
            val next = withContext(Dispatchers.IO) { NativeBridge.waitMedia(handle, seen, 1_000) }
            if (next == 0L) delay(250)
            if (next == 0L || next == seen) continue
            seen = next
            val text = withContext(Dispatchers.IO) { NativeBridge.mediaSnapshot(handle) } ?: continue
            val snapshot = try { text.json() as? JSONObject } catch (_: Exception) { null } ?: continue
            if (snapshot.optString("dialog_key") != key) continue
            val before = state.value
            val source = snapshot.optJSONObject("wanted_video_source")?.takeIf { it.getString("kind") == "camera" }
            val now = MediaState(
                snapshot.getBoolean("path_lost"), snapshot.getBoolean("remote_video_present"),
                snapshot.getJSONArray("group_senders").objects().filter { it.getBoolean("has_video") }
                    .associate { it.getString("tag") to !it.isNull("shown_codec") },
                snapshot.getBoolean("camera_requested"), snapshot.getBoolean("microphone_silent"), snapshot.optional("degrade"),
                snapshot.getLong("sender_epoch"),
                source?.let { VideoSource(it.getInt("width"), it.getInt("height"), it.getLong("generation")) },
            )
            state.value = now
            if (now.wanted != before.wanted) source(now.wanted)
        }
    }

    private fun source(wanted: VideoSource?) = scope.launch {
        if (wanted == null) return@launch camera.close()
        val failure = camera.open(wanted, front.value)
        if (failure == CallCamera.REPLACED) return@launch
        command(JSONObject().put("command", if (failure == null) "video_source_started" else "video_source_failed")
            .put("generation", wanted.generation).apply {
                if (failure == null) put("declared_fps", 30) else put("reason", failure)
            })
    }

    /** Our mouse and keys to the screen we are shown; from the thread of [ControlInput]. */
    fun control(at: IntArray?, events: List<ControlEvent>) {
        if (handle == 0L) return
        val request = JSONObject().put("dialog_key", key).put("events", JSONArray(events.map { it.json() }))
        if (at != null) request.put("pointer", JSONArray().put(at[0]).put(at[1]))
        // Lost with a link that breaks; the next ones carry it again.
        val failed = try { NativeBridge.sendControl(handle, request.bytes()).done(); false } catch (_: RuntimeException) { true }
        if (failed != refused) Trace.line("android/control", if (failed) "input refused" else "input goes")
        refused = failed
    }
    private var refused = false

    fun preview(provider: Preview.SurfaceProvider?) = camera.preview(provider)

    /** How close our camera is; the phone changes lenses on its own where it has several. */
    val zoom = camera.zoom

    fun zoomBy(change: Float) = camera.zoomBy(change)

    fun mute(on: Boolean) = command(JSONObject().put("command", "set_muted").put("muted", on))

    fun video(on: Boolean) = command(JSONObject().put("command", "want_video").put("want", if (on) "camera" else "none"))

    /** In the order given. */
    private fun command(request: JSONObject) {
        scope.launch {
            commands.withLock {
                if (stopped) return@withLock
                try {
                    withContext(Dispatchers.IO) { NativeBridge.mediaCommand(handle, request.bytes()).done() }
                } catch (e: IllegalStateException) {
                    if (e is CancellationException) throw e
                    Trace.line("android/call", "command ${request.getString("command")} failed")
                }
            }
        }
    }

    suspend fun stop() {
        if (stopped) return
        stopped = true
        camera.close()
        camera.release()
        withContext(Dispatchers.IO) {
            try { NativeBridge.stopMedia(handle) } catch (_: RuntimeException) { }
        }
        scope.cancel()
    }

    companion object {
        /** What this phone encodes and decodes: asked once, it takes a second or two. */
        private var probed: String? = null

        @Synchronized fun probe(app: Context): JSONObject? {
            val saved = app.getSharedPreferences("media", 0)
            val build = android.os.Build.FINGERPRINT + app.packageManager.getPackageInfo(app.packageName, 0).lastUpdateTime
            if (probed == null && saved.getString("build", null) == build) probed = saved.getString("probe", null)
            val text = probed ?: NativeBridge.mediaProbe()?.decodeToString()?.also {
                probed = it
                saved.edit().putString("build", build).putString("probe", it).apply()
            }
            return text?.let { try { JSONObject(it) } catch (_: org.json.JSONException) { null } }
        }
    }
}

/** The camera of a call: its pictures, turned upright, go to the sender; the screen shows them too. */
private class CallCamera(private val app: Context, private val handle: () -> Long, private val epoch: () -> Long) : LifecycleOwner {
    private val registry = LifecycleRegistry(this)
    override val lifecycle: Lifecycle get() = registry
    private val worker = Executors.newSingleThreadExecutor()
    private var provider: ProcessCameraProvider? = null
    private var analysis: ImageAnalysis? = null
    private var preview: Preview? = null
    private var surface: Preview.SurfaceProvider? = null
    private var opened: VideoSource? = null
    private var asked = 0
    private var lens: Camera? = null
    val zoom = MutableStateFlow(1f)
    // The worker's own.
    private var lease = 0L
    private var leaseEpoch = -1L
    private var answered = -1
    private val turning = object : OrientationEventListener(app) {
        override fun onOrientationChanged(degrees: Int) {
            if (degrees == ORIENTATION_UNKNOWN) return
            analysis?.targetRotation = when (degrees) {
                in 45..134 -> Surface.ROTATION_270
                in 135..224 -> Surface.ROTATION_180
                in 225..314 -> Surface.ROTATION_90
                else -> Surface.ROTATION_0
            }
        }
    }

    init { registry.currentState = Lifecycle.State.CREATED }

    /** Null — the camera runs; otherwise why not. */
    suspend fun open(source: VideoSource, front: Boolean): String? {
        val order = ++asked
        return try {
            val cameras = provider ?: ProcessCameraProvider.awaitInstance(app).also { provider = it }
            if (order != asked) return REPLACED
            bind(cameras, source, front)
            opened = source
            null
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            Trace.line("android/call", "camera did not open: ${e.javaClass.simpleName} ${e.message}")
            close()
            e.message ?: e.javaClass.simpleName
        }
    }

    private fun bind(cameras: ProcessCameraProvider, source: VideoSource, front: Boolean) {
        val wanted = if (front) CameraSelector.DEFAULT_FRONT_CAMERA else CameraSelector.DEFAULT_BACK_CAMERA
        val selector = if (cameras.hasCamera(wanted)) wanted
            else if (front) CameraSelector.DEFAULT_BACK_CAMERA else CameraSelector.DEFAULT_FRONT_CAMERA
        val size = ResolutionSelector.Builder()
            .setAspectRatioStrategy(AspectRatioStrategy.RATIO_16_9_FALLBACK_AUTO_STRATEGY).setResolutionStrategy(ResolutionStrategy(
            Size(source.width, source.height), ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER)).build()
        val pictures = ImageAnalysis.Builder().setResolutionSelector(size)
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            .setOutputImageRotationEnabled(true).setTargetRotation(analysis?.targetRotation ?: Surface.ROTATION_0).build()
        pictures.setAnalyzer(worker, ::push)
        // Thirty pictures a second in the dark too, where the camera would slow down on its own.
        val rate = cameras.getCameraInfo(selector).supportedFrameRateRanges.filter { it.upper == 30 }.maxByOrNull { it.lower }
        val shown = Preview.Builder().setResolutionSelector(size).apply { if (rate != null) setTargetFrameRate(rate) }.build()
        shown.surfaceProvider = surface
        cameras.unbind(*listOfNotNull(analysis, preview).toTypedArray())
        analysis = null
        preview = null
        registry.currentState = Lifecycle.State.STARTED
        lens = cameras.bindToLifecycle(this, selector, pictures, shown)
        // Another size of the same camera keeps the zoom.
        if (zoom.value != 1f) zoomBy(1f)
        analysis = pictures
        preview = shown
        turning.enable()
    }

    fun turn(front: Boolean) {
        val cameras = provider ?: return
        val source = opened ?: return
        zoom.value = 1f
        try { bind(cameras, source, front) } catch (e: Exception) {
            Trace.line("android/call", "the other camera did not open: ${e.message}")
        }
    }

    fun zoomBy(change: Float) {
        val camera = lens ?: return
        val can = camera.cameraInfo.zoomState.value ?: return
        val next = (zoom.value * change).coerceIn(can.minZoomRatio, can.maxZoomRatio)
        zoom.value = next
        camera.cameraControl.setZoomRatio(next)
    }

    fun preview(provider: Preview.SurfaceProvider?) {
        surface = provider
        preview?.surfaceProvider = provider
    }

    private fun push(image: ImageProxy) = image.use {
        val current = epoch()
        if (lease == 0L || leaseEpoch != current) {
            letGo()
            lease = NativeBridge.senderLease(handle())
            leaseEpoch = current
        }
        if (lease == 0L) return@use
        val (luma, blue, red) = image.planes
        // libyuv's rotation leaves the planes whole; a crop only ever trims the edges.
        val code = NativeBridge.pushFrame(lease, luma.buffer, luma.rowStride, blue.buffer, red.buffer,
            blue.rowStride, blue.pixelStride, image.width, image.height)
        if (code != answered && code != Lease.SKIPPED) {
            answered = code
            Trace.line("android/call", "camera ${image.width}x${image.height} code=$code")
        }
        if (code == Lease.RETIRED || code == Lease.UNKNOWN) letGo()
    }

    private fun letGo() {
        if (lease != 0L) NativeBridge.releaseLease(lease)
        lease = 0
    }

    fun close() {
        asked++
        opened = null
        lens = null
        zoom.value = 1f
        turning.disable()
        provider?.unbind(*listOfNotNull(analysis, preview).toTypedArray())
        analysis = null
        preview = null
        if (!worker.isShutdown) worker.execute(::letGo)
    }

    fun release() {
        registry.currentState = Lifecycle.State.DESTROYED
        worker.shutdown()
    }

    companion object { const val REPLACED = "replaced" }
}
