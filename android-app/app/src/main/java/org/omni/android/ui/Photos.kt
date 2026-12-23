package org.omni.android.ui

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.net.Uri
import android.util.Base64
import android.util.LruCache
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import java.nio.ByteBuffer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.omni.android.R
import org.omni.android.core.*

/** Pictures the chat draws, decoded to a bubble's size: scrolling back does not decode them again. */
private val Thumbs = object : LruCache<String, Bitmap>(48 * 1024 * 1024) {
    override fun sizeOf(key: String, value: Bitmap) = value.allocationByteCount
}

private const val PHOTO_BYTES = 64 * 1024 * 1024

private suspend fun decode(id: String, actions: UiActions, side: Int): Bitmap? = withContext(Dispatchers.IO) {
    try {
        actions.openMedia(id)?.use { file ->
            ImageDecoder.decodeBitmap(ImageDecoder.createSource(ByteBuffer.wrap(file.readAll(PHOTO_BYTES)))) { decoder, info, _ ->
                val longest = maxOf(info.size.width, info.size.height)
                if (longest > side) decoder.setTargetSize((info.size.width.toLong() * side / longest).toInt().coerceAtLeast(1),
                    (info.size.height.toLong() * side / longest).toInt().coerceAtLeast(1))
            }
        }
    } catch (e: CancellationException) {
        throw e
    } catch (_: Exception) {
        null
    }
}

/** A photo or a video's frame in a bubble: the small preview at once, the photo itself over it once decoded. */
@Composable
internal fun PictureTile(id: String, file: Attachment, actions: UiActions, modifier: Modifier) {
    val whole = file.kind == "photo" && file.local
    val image by produceState(Thumbs.get(id) ?: Thumbs.get("small:$id"), id, whole) {
        if (value == null) value = withContext(Dispatchers.Default) {
            file.preview?.let {
                try {
                    val bytes = Base64.decode(it, Base64.DEFAULT)
                    BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                } catch (_: IllegalArgumentException) { null }
            }
        }?.also { Thumbs.put("small:$id", it) }
        if (whole && Thumbs.get(id) == null) decode(id, actions, 900)?.let {
            Thumbs.put(id, it)
            value = it
        }
    }
    val bitmap = image
    val frame = modifier.background(MaterialTheme.colorScheme.surfaceVariant)
    if (bitmap != null) Image(bitmap.asImageBitmap(), if (file.kind == "video") tr("Видео") else tr("Фото"), frame, contentScale = ContentScale.Crop)
    else Box(frame)
}

/** A picked picture or a video's frame in the composer. */
@Composable
internal fun PickedTile(uri: Uri, modifier: Modifier) {
    val context = LocalContext.current.applicationContext
    val image by produceState<Bitmap?>(null, uri) {
        value = withContext(Dispatchers.IO) {
            try { context.contentResolver.loadThumbnail(uri, android.util.Size(240, 240), null) } catch (_: Exception) { null }
        }
    }
    val frame = modifier.background(MaterialTheme.colorScheme.surfaceVariant)
    image?.let { Image(it.asImageBitmap(), null, frame, contentScale = ContentScale.Crop) } ?: Box(frame)
}

/** The chat's photos and videos one after another, over the whole screen. */
@Composable
internal fun MediaViewer(messages: List<Message>, first: String, actions: UiActions, close: () -> Unit) {
    val items = messages.filter { it.attachment?.shown == true }
    val start = items.indexOfFirst { it.id == first }
    if (start < 0) {
        LaunchedEffect(Unit) { close() }
        return
    }
    Dialog(onDismissRequest = close, properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        val context = LocalContext.current
        val pager = rememberPagerState(start) { items.size }
        var bars by remember { mutableStateOf(true) }
        var zoomed by remember { mutableStateOf(false) }
        KeepOn()
        // The page's message, not its number: a new message must not move the picture under the finger.
        LaunchedEffect(items.map { it.id }) {
            val shown = items.indexOfFirst { it.id == first }
            if (pager.currentPage >= items.size) pager.scrollToPage(shown.coerceAtLeast(0))
        }
        Box(Modifier.fillMaxSize().background(Color.Black)) {
            HorizontalPager(pager, Modifier.fillMaxSize(), userScrollEnabled = !zoomed, key = { items.getOrNull(it)?.id ?: it }) { page ->
                val item = items.getOrNull(page) ?: return@HorizontalPager
                if (item.attachment?.kind == "video") VideoPlayer(item, actions, active = page == pager.settledPage, bars) { bars = it }
                else ZoomedPhoto(item, actions, tap = { bars = !bars }) { zoomed = it }
            }
            val item = items.getOrNull(pager.currentPage)
            if (bars && item != null) Row(Modifier.fillMaxWidth().background(Color.Black.copy(alpha = .45f)).statusBarsPadding().padding(4.dp),
                verticalAlignment = Alignment.CenterVertically) {
                CompositionLocalProvider(LocalContentColor provides Color.White) {
                    IconButton(onClick = close) { Icon(Icons.AutoMirrored.Filled.ArrowBack, tr("Закрыть")) }
                    Column(Modifier.weight(1f)) {
                        Text(if (item.outgoing) tr("Вы") else item.sender ?: dateLabel(item.time, false), style = MaterialTheme.typography.titleMedium)
                        if (items.size > 1) Text(tr("{0} из {1}", pager.currentPage + 1, items.size), style = MaterialTheme.typography.bodySmall)
                    }
                    if (item.attachment?.local == true) {
                        IconButton(onClick = { actions.saveToPhone(item.id) }) { Icon(painterResource(R.drawable.ic_download), tr("Сохранить")) }
                        IconButton(onClick = { context.handOver(item, sharing = true) }) { Icon(Icons.Default.Share, tr("Поделиться")) }
                    }
                }
            }
        }
    }
}

/** The screen stays on while this is shown. */
@Composable
internal fun KeepOn() {
    val window = LocalActivity.current?.window ?: return
    DisposableEffect(window) {
        window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        onDispose { window.clearFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON) }
    }
}

@Composable
private fun ZoomedPhoto(message: Message, actions: UiActions, tap: () -> Unit, zoomed: (Boolean) -> Unit) {
    val id = message.id
    val local = message.attachment?.local == true
    var failed by remember(id) { mutableStateOf(false) }
    val image by produceState(Thumbs.get(id), id, local) {
        if (local) decode(id, actions, 4096).let { if (it != null) value = it else failed = value == null }
    }
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
        val bitmap = image
        if (bitmap == null) {
            when {
                failed -> Text(tr("Не удалось открыть фото"), color = Color.White)
                !local -> message.attachment?.let { file ->
                    val action = file.next(message.outgoing)
                    IconButton(onClick = { if (action != null) actions.transfer(id, action) }, Modifier.size(56.dp)) {
                        TransferButton(file, message.outgoing, start = {})
                    }
                }
                else -> CircularProgressIndicator(color = Color.White)
            }
            return@Box
        }
        var scale by remember { mutableFloatStateOf(1f) }
        var offset by remember { mutableStateOf(Offset.Zero) }
        LaunchedEffect(scale) { zoomed(scale > 1.02f) }
        Image(bitmap.asImageBitmap(), tr("Фото"), Modifier.fillMaxSize().pointerInput(id) {
            detectTapGestures(onTap = { tap() }, onDoubleTap = { at ->
                if (scale > 1f) { scale = 1f; offset = Offset.Zero }
                else {
                    scale = 2.5f
                    offset = Offset((size.width / 2 - at.x) * 1.5f, (size.height / 2 - at.y) * 1.5f)
                }
            })
        }.pointerInput(id) {
            // A finger alone turns the page while the picture is whole, and moves it once enlarged.
            awaitEachGesture {
                awaitFirstDown(requireUnconsumed = false)
                do {
                    val event = awaitPointerEvent()
                    val zoom = event.calculateZoom()
                    if (scale > 1f || event.changes.size > 1) {
                        val pan = event.calculatePan()
                        scale = (scale * zoom).coerceIn(1f, 6f)
                        val dx = size.width * (scale - 1) / 2
                        val dy = size.height * (scale - 1) / 2
                        offset = if (scale == 1f) Offset.Zero else
                            Offset((offset.x + pan.x).coerceIn(-dx, dx), (offset.y + pan.y).coerceIn(-dy, dy))
                        event.changes.forEach { if (it.positionChanged()) it.consume() }
                    }
                } while (event.changes.any { it.pressed })
            }
        }.graphicsLayer {
            scaleX = scale
            scaleY = scale
            translationX = offset.x
            translationY = offset.y
        }, contentScale = ContentScale.Fit)
    }
}
