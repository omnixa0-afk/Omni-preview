package org.omni.android.ui

import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.graphics.Matrix
import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.*
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.*
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.omni.android.R
import org.omni.android.core.*

/** The photo of the profile or of a group: a tap changes it, through the round frame, or takes it away. */
@Composable
internal fun AvatarEditor(name: String, seed: String, avatar: AvatarSource?, size: Dp, enabled: Boolean, set: (Uri) -> Unit, clear: () -> Unit) {
    var menu by remember { mutableStateOf(false) }
    var picked by rememberSaveable { mutableStateOf<String?>(null) }
    val photo = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { if (it != null) picked = it.toString() }
    fun pick() = photo.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
    picked?.let { source ->
        PhotoCrop(Uri.parse(source), close = { picked = null }) { picked = null; set(it) }
    }
    Box {
        Box(Modifier.clip(CircleShape).clickable(enabled = enabled, onClickLabel = tr("Выбрать фото")) {
            if (avatar == null) pick() else menu = true
        }) { Avatar(name, seed, size, avatar) }
        if (enabled) Box(Modifier.align(Alignment.BottomEnd).size(size * .32f).background(MaterialTheme.colorScheme.primary, CircleShape)
            .border(2.dp, MaterialTheme.colorScheme.surface, CircleShape), Alignment.Center) {
            Icon(painterResource(R.drawable.ic_camera), null, Modifier.size(size * .17f), tint = MaterialTheme.colorScheme.onPrimary)
        }
        DropdownMenu(menu, { menu = false }) {
            DropdownMenuItem({ Text(tr("Сменить фото")) }, { menu = false; pick() })
            DropdownMenuItem({ Text(tr("Убрать фото")) }, { menu = false; clear() })
        }
    }
}

private const val CLOSEST = 5f

/** The picture under a round frame: moved with a finger, brought closer with two, turned by a quarter; as on Windows. */
@Composable
private fun PhotoCrop(source: Uri, close: () -> Unit, done: (Uri) -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var picture by remember { mutableStateOf<Bitmap?>(null) }
    var zoom by remember { mutableFloatStateOf(1f) }
    // The point of the picture under the middle of the frame, in its own pixels.
    var middle by remember { mutableStateOf(Offset.Zero) }
    var working by remember { mutableStateOf(false) }

    fun show(next: Bitmap) {
        picture = next
        zoom = 1f
        middle = Offset(next.width / 2f, next.height / 2f)
    }
    /** Half of what the frame shows, in the picture's pixels. */
    fun half(of: Bitmap) = minOf(of.width, of.height) / 2f / zoom
    fun move(to: Offset) {
        val of = picture ?: return
        val half = half(of)
        middle = Offset(to.x.coerceIn(half, maxOf(half, of.width - half)), to.y.coerceIn(half, maxOf(half, of.height - half)))
    }
    fun failed() {
        Toast.makeText(context, tr("Не удалось поставить фото. Выберите другой снимок."), Toast.LENGTH_LONG).show()
        close()
    }

    LaunchedEffect(source) {
        val loaded = withContext(Dispatchers.IO) {
            try {
                ImageDecoder.decodeBitmap(ImageDecoder.createSource(context.contentResolver, source)) { decoder, info, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                    val long = maxOf(info.size.width, info.size.height)
                    if (long > 2048) decoder.setTargetSize((info.size.width * 2048L / long).toInt().coerceAtLeast(1),
                        (info.size.height * 2048L / long).toInt().coerceAtLeast(1))
                }
            } catch (_: IOException) { null } catch (_: SecurityException) { null }
        }
        if (loaded == null) failed() else show(loaded)
    }

    Dialog(onDismissRequest = close, properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        Column(Modifier.fillMaxSize().background(Color.Black).safeDrawingPadding()) {
            CompositionLocalProvider(LocalContentColor provides Color.White) {
                Row(Modifier.fillMaxWidth().padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = close) { Icon(Icons.Default.Close, tr("Отмена")) }
                    Spacer(Modifier.weight(1f))
                    IconButton(enabled = picture != null && !working, onClick = {
                        val old = picture ?: return@IconButton
                        show(Bitmap.createBitmap(old, 0, 0, old.width, old.height, Matrix().apply { postRotate(90f) }, true))
                    }) { Icon(painterResource(R.drawable.ic_turn), tr("Повернуть")) }
                }
                BoxWithConstraints(Modifier.weight(1f).fillMaxWidth().clipToBounds(), contentAlignment = Alignment.Center) {
                    val shown = picture
                    if (shown == null) CircularProgressIndicator(color = Color.White) else {
                        val image = remember(shown) { shown.asImageBitmap() }
                        val frame = with(androidx.compose.ui.platform.LocalDensity.current) { (minOf(maxWidth, maxHeight) * .9f).toPx() }
                        Canvas(Modifier.fillMaxSize().pointerInput(shown, frame) {
                            detectTransformGestures { centre, pan, closer, _ ->
                                val from = centre - Offset(size.width / 2f, size.height / 2f)
                                val before = frame / 2 / half(shown)
                                val under = middle + from / before
                                zoom = (zoom * closer).coerceIn(1f, CLOSEST)
                                // What was under the fingers stays under them.
                                move(under - (from + pan) / (frame / 2 / half(shown)))
                            }
                        }) {
                            val scale = frame / 2 / half(shown)
                            val at = center - middle * scale
                            drawImage(image, dstOffset = IntOffset(at.x.toInt(), at.y.toInt()),
                                dstSize = IntSize((shown.width * scale).toInt(), (shown.height * scale).toInt()), filterQuality = FilterQuality.Medium)
                            val circle = Path().apply { addOval(Rect(center, frame / 2)) }
                            clipPath(circle, ClipOp.Difference) { drawRect(Color.Black.copy(alpha = .6f)) }
                            drawCircle(Color.White.copy(alpha = .8f), frame / 2, style = Stroke(1.5.dp.toPx()))
                        }
                    }
                }
                Row(Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 12.dp), verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(20.dp)) {
                    Slider(zoom, { zoom = it; move(middle) }, Modifier.weight(1f), enabled = picture != null, valueRange = 1f..CLOSEST)
                    Button(enabled = picture != null && !working, onClick = {
                        val of = picture ?: return@Button
                        working = true
                        val half = half(of)
                        val from = middle - Offset(half, half)
                        scope.launch {
                            val file = withContext(Dispatchers.IO) {
                                try {
                                    val side = (half * 2).toInt().coerceIn(1, minOf(of.width, of.height))
                                    val square = Bitmap.createBitmap(of, from.x.toInt().coerceIn(0, of.width - side),
                                        from.y.toInt().coerceIn(0, of.height - side), side, side)
                                    PhotoFiles.save(context, square)
                                } catch (_: IOException) { null }
                            }
                            if (file == null) failed() else done(file)
                        }
                    }) { Text(tr("Готово")) }
                }
            }
        }
    }
}
