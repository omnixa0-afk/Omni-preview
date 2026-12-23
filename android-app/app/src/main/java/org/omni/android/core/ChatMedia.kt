package org.omni.android.core

import android.content.ContentValues
import android.content.Context
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.media.MediaMetadataRetriever
import android.media.MediaRecorder
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import android.system.Os
import android.system.OsConstants
import android.util.Base64
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.ByteArrayOutputStream
import java.io.Closeable
import java.io.File
import java.io.IOException
import java.io.InterruptedIOException
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

/** Photos on their way: from the phone's camera app to a chat, from the round frame to the profile. Only this
 *  app reads them, and the camera's app writes the one file it was given. */
internal object PhotoFiles {
    private fun folder(context: Context) = File(context.cacheDir, "camera")

    fun next(context: Context): Uri {
        val file = File(folder(context).apply { mkdirs() }, "photo-${System.currentTimeMillis()}.jpg")
        return FileProvider.getUriForFile(context, context.packageName + ".camera", file)
    }

    fun save(context: Context, picture: Bitmap): Uri = next(context).also { uri ->
        val out = context.contentResolver.openOutputStream(uri) ?: throw IOException("no file")
        out.use { if (!picture.compress(Bitmap.CompressFormat.JPEG, 95, it)) throw IOException("not written") }
    }

    /** At the start of the app: what is older than an hour was sent or thrown away. A newer one may be on its
     *  way from the camera's app, over which Android restarted this one. */
    fun clear(context: Context) {
        val old = System.currentTimeMillis() - 3_600_000
        folder(context).listFiles()?.filter { it.lastModified() < old }?.forEach { it.delete() }
    }
}

// Unlink before writing anything. Android frees the data when the final descriptor closes,
// including when a recording or playback is interrupted by process death.
internal fun temporaryMedia(context: Context): ParcelFileDescriptor {
    val file = File.createTempFile("media", ".tmp", context.cacheDir)
    val fd = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_WRITE)
    if (!file.delete()) {
        fd.close()
        error("Temporary storage unavailable")
    }
    return fd
}

internal fun ParcelFileDescriptor.rewind() {
    Os.lseek(fileDescriptor, 0, OsConstants.SEEK_SET)
}

internal fun picture(context: Context, uri: Uri, side: Int): Bitmap {
    require(uri.scheme == "content")
    val source = ImageDecoder.createSource(context.contentResolver, uri)
    return ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
        val width = info.size.width
        val height = info.size.height
        val max = maxOf(width, height)
        if (max > side) decoder.setTargetSize(
            (width.toLong() * side / max).toInt().coerceAtLeast(1),
            (height.toLong() * side / max).toInt().coerceAtLeast(1),
        )
        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
    }
}

/** The long side a photo is sent with, as the core's own limit. */
private const val PHOTO_SIDE = 2560

internal fun preparePicture(context: Context, uri: Uri, side: Int = PHOTO_SIDE): ParcelFileDescriptor {
    val file = temporaryMedia(context)
    try {
        // Android applies orientation and handles platform formats such as HEIF.
        // The core makes the JPEG that is sent; this one only carries the picture to it.
        val bitmap = picture(context, uri, side)
        try {
            ParcelFileDescriptor.AutoCloseOutputStream(file.dup()).use {
                check(bitmap.compress(Bitmap.CompressFormat.JPEG, 96, it))
            }
        } finally {
            bitmap.recycle()
        }
        file.rewind()
        return file
    } catch (e: Throwable) {
        file.close()
        throw e
    }
}

private const val PREVIEW_SIDE = 480

private fun Bitmap.jpeg(side: Int): String {
    val longest = maxOf(width, height)
    val small = if (longest <= side) this else
        Bitmap.createScaledBitmap(this, (width * side / longest).coerceAtLeast(1), (height * side / longest).coerceAtLeast(1), true)
    return Base64.encodeToString(ByteArrayOutputStream().also { small.compress(Bitmap.CompressFormat.JPEG, 80, it) }.toByteArray(), Base64.NO_WRAP)
}

/** What the chat shows a video by: its size, length and a frame. Null — not a video this phone can read: it goes as a file. */
internal fun videoPresentation(context: Context, uri: Uri): JSONObject? = try {
    MediaMetadataRetriever().use { media ->
        media.setDataSource(context, uri)
        fun number(key: Int) = media.extractMetadata(key)?.toIntOrNull() ?: 0
        val turned = number(MediaMetadataRetriever.METADATA_KEY_VIDEO_ROTATION) % 180 != 0
        val width = number(MediaMetadataRetriever.METADATA_KEY_VIDEO_WIDTH)
        val height = number(MediaMetadataRetriever.METADATA_KEY_VIDEO_HEIGHT)
        val length = number(MediaMetadataRetriever.METADATA_KEY_DURATION)
        // The first frame is often black: a moment in, as the desktop app does.
        val frame = media.getScaledFrameAtTime(minOf(length * 100L, 3_000_000L), MediaMetadataRetriever.OPTION_CLOSEST_SYNC,
            PREVIEW_SIDE, PREVIEW_SIDE)
        if (width <= 0 || height <= 0 || length <= 0 || frame == null) null
        else JSONObject().put("kind", "video").put("width", if (turned) height else width)
            .put("height", if (turned) width else height).put("duration_ms", length).put("preview_jpeg_b64", frame.jpeg(PREVIEW_SIDE))
    }
} catch (_: Exception) {
    null
}

internal fun notePreview(file: ParcelFileDescriptor): String? = try {
    MediaMetadataRetriever().use { media ->
        media.setDataSource(file.fileDescriptor)
        media.getFrameAtTime(0)?.jpeg(240)
    }
} catch (_: Exception) {
    null
}

/** A file of a message, read from the core by place. Close it; a download under way goes on. */
class MediaFile internal constructor(private val stream: Long, val size: Long) : Closeable {
    private val open = AtomicBoolean(true)

    /** Up to [length] bytes at [offset], waiting for them while they come; -1 at the end. */
    fun read(offset: Long, out: ByteArray, at: Int, length: Int): Int {
        if (offset >= size) return -1
        while (open.get()) {
            if (Thread.interrupted()) throw InterruptedIOException()
            when (val count = NativeBridge.readStream(stream, offset, out, at, length)) {
                -2 -> continue // Not here yet: the call has waited a moment already.
                -1 -> throw IOException("the file will not come")
                0 -> return -1
                else -> return count
            }
        }
        throw IOException("closed")
    }

    fun readAll(most: Int): ByteArray {
        if (size > most) throw IOException("too large")
        val bytes = ByteArray(size.toInt())
        var at = 0
        while (at < bytes.size) {
            val count = read(at.toLong(), bytes, at, bytes.size - at)
            if (count < 0) throw IOException("cut")
            at += count
        }
        return bytes
    }

    override fun close() {
        if (open.getAndSet(false)) NativeBridge.closeStream(stream)
    }
}

/** A new file in the phone's Pictures, Movies or Downloads, written by [write] and shown once whole. */
internal fun savedCopy(context: Context, file: Attachment, write: (ParcelFileDescriptor) -> Unit) {
    val (folder, directory) = when (file.kind) {
        "photo" -> MediaStore.Images.Media.EXTERNAL_CONTENT_URI to Environment.DIRECTORY_PICTURES
        "video", "video_note" -> MediaStore.Video.Media.EXTERNAL_CONTENT_URI to Environment.DIRECTORY_MOVIES
        else -> MediaStore.Downloads.EXTERNAL_CONTENT_URI to Environment.DIRECTORY_DOWNLOADS
    }
    val resolver = context.contentResolver
    val uri = checkNotNull(resolver.insert(folder, ContentValues().apply {
        put(MediaStore.MediaColumns.DISPLAY_NAME, file.name)
        mimeOf(file)?.let { put(MediaStore.MediaColumns.MIME_TYPE, it) }
        put(MediaStore.MediaColumns.RELATIVE_PATH, "$directory/Omni")
        put(MediaStore.MediaColumns.IS_PENDING, 1)
    }))
    try {
        checkNotNull(resolver.openFileDescriptor(uri, "w")).use(write)
        resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
    } catch (e: Throwable) {
        resolver.delete(uri, null, null)
        throw e
    }
}

/** By the name's extension: the sender's own word is not taken for it. */
internal fun mimeOf(file: Attachment): String? = when (file.kind) {
    "photo" -> "image/jpeg"
    "voice" -> "audio/ogg"
    "video_note" -> "video/mp4"
    else -> MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.name.substringAfterLast('.', "").lowercase())
}

@Suppress("DEPRECATION")
internal fun voiceRecorder(context: Context, target: ParcelFileDescriptor): MediaRecorder {
    val recorder = if (Build.VERSION.SDK_INT >= 31) MediaRecorder(context) else MediaRecorder()
    try {
        recorder.setAudioSource(MediaRecorder.AudioSource.MIC)
        recorder.setOutputFormat(MediaRecorder.OutputFormat.OGG)
        recorder.setAudioEncoder(MediaRecorder.AudioEncoder.OPUS)
        recorder.setAudioChannels(1)
        recorder.setAudioSamplingRate(48000)
        recorder.setAudioEncodingBitRate(32000)
        recorder.setOutputFile(target.fileDescriptor)
        recorder.prepare()
        return recorder
    } catch (e: Throwable) {
        recorder.release()
        throw e
    }
}
