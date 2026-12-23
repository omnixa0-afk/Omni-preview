package org.omni.android.ui

import android.Manifest
import android.content.ContentResolver
import android.content.ContentUris
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.MediaStore
import android.util.Size
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.view.LifecycleCameraController
import androidx.camera.view.PreviewView
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.itemsIndexed
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.ArrowDropDown
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.omni.android.OmniApplication
import org.omni.android.R
import org.omni.android.core.Trace
import org.omni.android.core.tr

/** A picture or a video of the phone. */
internal data class Shot(val uri: Uri, val video: Boolean, val length: Int, val album: String)

/** The newest first; as many as anyone scrolls through before opening the phone's own gallery. */
private const val SHOTS_MAX = 2_000
/** How many go in one message, as in the phone's own picker. */
private const val CHOSEN_MAX = 100

private val access = when {
    Build.VERSION.SDK_INT >= 34 -> arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO,
        Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
    Build.VERSION.SDK_INT >= 33 -> arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO)
    else -> arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
}

private enum class Reach { ALL, SOME, NONE }

private fun reach(context: Context) = when {
    context.may(access[0]) -> Reach.ALL
    Build.VERSION.SDK_INT >= 34 && context.may(access[2]) -> Reach.SOME
    else -> Reach.NONE
}

private fun shots(resolver: ContentResolver): List<Shot> {
    val files = MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL)
    val kind = MediaStore.Files.FileColumns.MEDIA_TYPE
    val query = Bundle().apply {
        putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "$kind IN (1, 3)")
        // Written out: SORT_COLUMNS with a direction turns only the last column, and the oldest came first.
        putString(ContentResolver.QUERY_ARG_SQL_SORT_ORDER, "${MediaStore.MediaColumns.DATE_ADDED} DESC, ${MediaStore.MediaColumns._ID} DESC")
        putInt(ContentResolver.QUERY_ARG_LIMIT, SHOTS_MAX)
    }
    val columns = arrayOf(MediaStore.MediaColumns._ID, kind, MediaStore.MediaColumns.DURATION, MediaStore.MediaColumns.BUCKET_DISPLAY_NAME)
    return resolver.query(files, columns, query, null)?.use { rows ->
        buildList {
            while (rows.moveToNext()) {
                val video = rows.getInt(1) == MediaStore.Files.FileColumns.MEDIA_TYPE_VIDEO
                val base = if (video) MediaStore.Video.Media.EXTERNAL_CONTENT_URI else MediaStore.Images.Media.EXTERNAL_CONTENT_URI
                add(Shot(ContentUris.withAppendedId(base, rows.getLong(0)), video, rows.getInt(2), rows.getString(3).orEmpty()))
            }
        }
    }.orEmpty()
}

@Composable
private fun rememberThumbnail(uri: Uri, side: Int): ImageBitmap? {
    val resolver = LocalContext.current.contentResolver
    return produceState<ImageBitmap?>(null, uri, side) {
        value = withContext(Dispatchers.IO) {
            // Gone meanwhile, or of a kind the phone does not read: its place stays grey.
            try { resolver.loadThumbnail(uri, Size(side, side), null).asImageBitmap() } catch (_: Exception) { null }
        }
    }.value
}

/**
 * What to attach: the phone's newest pictures and videos with the camera before them, several at once with
 * a caption, or any file. [photograph] opens the camera, [send] sends what was chosen as it is.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun AttachSheet(caption: String, busy: Boolean, close: () -> Unit, photograph: () -> Unit, files: () -> Unit,
                         picked: (List<Uri>) -> Unit, send: (List<Uri>, String) -> Unit) {
    val context = LocalContext.current
    val sheet = rememberModalBottomSheetState()
    val scope = rememberCoroutineScope()
    var reach by remember { mutableStateOf(reach(context)) }
    // Counts the answers: «выбрать ещё» changes what is seen, not what is allowed.
    var asked by remember { mutableIntStateOf(0) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        reach = reach(context)
        asked++
    }
    LaunchedEffect(Unit) { if (reach == Reach.NONE) ask.launch(access) }
    val system = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia()) { if (it.isNotEmpty()) picked(it) }
    val all by produceState<List<Shot>?>(null, reach, asked) {
        value = if (reach == Reach.NONE) emptyList() else withContext(Dispatchers.IO) {
            try { shots(context.contentResolver) } catch (e: RuntimeException) {
                Trace.line("android/gallery", "not read: ${e.javaClass.simpleName} ${e.message}")
                emptyList()
            }
        }
    }
    var album by remember { mutableStateOf<String?>(null) }
    val shown = remember(all, album) { all.orEmpty().filter { album == null || it.album == album } }
    val chosen = remember { mutableStateListOf<Uri>() }
    fun toggle(shot: Shot) { if (!chosen.remove(shot.uri) && chosen.size < CHOSEN_MAX) chosen += shot.uri }
    var viewing by remember { mutableStateOf<Int?>(null) }
    var text by remember { mutableStateOf(caption) }
    val finish = { send(chosen.toList(), text) }

    ModalBottomSheet(close, sheetState = sheet, dragHandle = null, contentWindowInsets = { WindowInsets(0) },
        containerColor = MaterialTheme.colorScheme.surface) {
        BoxWithConstraints(Modifier.fillMaxSize()) {
            val columns = (maxWidth / 125.dp).toInt().coerceAtLeast(3)
            val side = (maxWidth - Gap * (columns + 1)) / columns
            // Beside the camera, which is two rows high.
            val beside = if (album == null) shown.take((columns - 1) * 2) else emptyList()
            Column(Modifier.fillMaxSize()) {
                // Half open it is pictures at once; pulled up, it says what they are.
                AnimatedVisibility(sheet.targetValue == SheetValue.Expanded) {
                    Albums(all.orEmpty(), album, chosen.size, Modifier.statusBarsPadding()) { album = it }
                }
                LazyVerticalGrid(GridCells.Fixed(columns), Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(start = Gap, end = Gap, top = Gap, bottom = 170.dp),
                    horizontalArrangement = Arrangement.spacedBy(Gap), verticalArrangement = Arrangement.spacedBy(Gap)) {
                    if (reach == Reach.SOME) item(span = { GridItemSpan(maxLineSpan) }) {
                        Row(Modifier.padding(start = 14.dp, end = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                            Text(tr("Видны только выбранные вами фото"), Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                            TextButton({ ask.launch(access) }) { Text(tr("Выбрать ещё")) }
                        }
                    }
                    if (album == null) item(span = { GridItemSpan(maxLineSpan) }) {
                        Row(horizontalArrangement = Arrangement.spacedBy(Gap)) {
                            CameraTile(Modifier.size(side, side * 2 + Gap), photograph)
                            if (reach == Reach.NONE) Closed(Modifier.weight(1f).heightIn(min = side * 2 + Gap),
                                allow = { context.startActivity(settingsOf(context)) },
                                pick = { system.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo)) })
                            else Column(verticalArrangement = Arrangement.spacedBy(Gap)) {
                                beside.chunked(columns - 1).forEachIndexed { row, shots ->
                                    Row(horizontalArrangement = Arrangement.spacedBy(Gap)) {
                                        shots.forEachIndexed { at, shot ->
                                            ShotTile(shot, chosen.indexOf(shot.uri) + 1, Modifier.size(side),
                                                open = { viewing = row * (columns - 1) + at }) { toggle(shot) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    itemsIndexed(shown.drop(beside.size), key = { _, shot -> shot.uri.toString() }) { at, shot ->
                        ShotTile(shot, chosen.indexOf(shot.uri) + 1, Modifier.aspectRatio(1f), open = { viewing = beside.size + at }) { toggle(shot) }
                    }
                }
            }
            // The sheet's content is as tall as the screen and hangs below it while half open: what stands
            // at the bottom is lifted by as much.
            Box(Modifier.align(Alignment.BottomCenter).offset { IntOffset(0, -hidden(sheet)) }.navigationBarsPadding().imePadding()) {
                if (chosen.isEmpty()) Surface(Modifier.padding(bottom = 10.dp), RoundedCornerShape(50), Floating(), shadowElevation = 6.dp) {
                    Row(Modifier.padding(5.dp), Arrangement.spacedBy(4.dp)) {
                        Source(tr("Галерея"), R.drawable.ic_image, selected = true) { scope.launch { sheet.expand() } }
                        Source(tr("Файл"), R.drawable.ic_document, selected = false, files)
                    }
                } else SendRow(text, { text = it }, chosen.size, !busy, finish)
            }
        }
    }
    viewing?.let { at ->
        ShotViewer(shown, at, chosen, !busy, ::toggle, close = { viewing = null }, send = { shot ->
            if (chosen.isEmpty()) toggle(shot)
            finish()
        })
    }
}

private val Gap = 3.dp

/** What floats over the pictures. */
@Composable
private fun Floating() = MaterialTheme.colorScheme.surfaceContainerHigh.copy(alpha = .96f)

/** No access to the pictures: how to give it, or to choose without it. */
@Composable
private fun Closed(modifier: Modifier, allow: () -> Unit, pick: () -> Unit) {
    Column(modifier.padding(horizontal = 14.dp), Arrangement.spacedBy(4.dp, Alignment.CenterVertically)) {
        Text(tr("Разрешите доступ к фото, чтобы выбирать их здесь"), style = MaterialTheme.typography.bodyMedium)
        TextButton(allow, contentPadding = PaddingValues(end = 16.dp)) { Text(tr("Разрешить")) }
        TextButton(pick, contentPadding = PaddingValues(end = 16.dp)) { Text(tr("Выбрать без доступа")) }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
private fun hidden(sheet: SheetState) = try { sheet.requireOffset().toInt().coerceAtLeast(0) } catch (_: IllegalStateException) { 0 }

private fun settingsOf(context: Context) = Intent(android.provider.Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
    Uri.fromParts("package", context.packageName, null))

@Composable
private fun Albums(all: List<Shot>, album: String?, chosen: Int, modifier: Modifier, choose: (String?) -> Unit) {
    var open by remember { mutableStateOf(false) }
    val albums = remember(all) { all.groupingBy { it.album }.eachCount().filterKeys { it.isNotBlank() }.toList().sortedByDescending { it.second } }
    Box(modifier.fillMaxWidth().height(52.dp).padding(horizontal = 6.dp)) {
        TextButton({ open = true }, Modifier.align(Alignment.CenterStart), enabled = albums.size > 1,
            colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.onSurface, disabledContentColor = MaterialTheme.colorScheme.onSurface)) {
            Text(if (chosen > 0) tr("Выбрано: {0}", chosen) else album ?: tr("Галерея"), style = MaterialTheme.typography.titleLarge,
                maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (albums.size > 1) Icon(Icons.Default.ArrowDropDown, tr("Альбомы"))
        }
        DropdownMenu(open, { open = false }) {
            (listOf<Pair<String?, Int>>(null to all.size) + albums).forEach { (name, count) ->
                DropdownMenuItem({ Text(name ?: tr("Все фото и видео"), fontWeight = if (name == album) FontWeight.SemiBold else null) },
                    { open = false; choose(name) }, trailingIcon = { Hint(count.toString()) })
            }
        }
    }
}

/** What the camera sees now, once it is allowed; a tap takes a picture. */
@Composable
private fun CameraTile(modifier: Modifier, click: () -> Unit) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    // The camera of a call stays the call's.
    val live = remember { context.may(Manifest.permission.CAMERA) && !(context.applicationContext as OmniApplication).calls.inCall }
    Box(modifier.clipToBounds().background(Color(0xFF20252D))) {
        if (live) {
            val controller = remember {
                LifecycleCameraController(context).apply {
                    setEnabledUseCases(0)
                    cameraSelector = CameraSelector.DEFAULT_BACK_CAMERA
                }
            }
            DisposableEffect(controller) {
                try { controller.bindToLifecycle(owner) } catch (e: RuntimeException) {
                    Trace.line("android/gallery", "camera: ${e.javaClass.simpleName} ${e.message}")
                }
                onDispose { controller.unbind() }
            }
            AndroidView({
                PreviewView(it).apply {
                    // A picture in the view tree: it is cut and scrolled with the tiles.
                    implementationMode = PreviewView.ImplementationMode.COMPATIBLE
                    this.controller = controller
                }
            }, Modifier.fillMaxSize())
        }
        // Over the preview, not around it: PreviewView keeps every touch for its zoom.
        Box(Modifier.fillMaxSize().clickable(role = Role.Button, onClickLabel = tr("Сделать снимок"), onClick = click))
        Icon(painterResource(R.drawable.ic_camera), tr("Камера"), Modifier.align(Alignment.TopEnd).padding(6.dp)
            .background(Color.Black.copy(alpha = .3f), CircleShape).padding(5.dp).size(20.dp), tint = Color.White)
    }
}

@Composable
private fun ShotTile(shot: Shot, number: Int, modifier: Modifier, open: () -> Unit, toggle: () -> Unit) {
    val picture = rememberThumbnail(shot.uri, 320)
    val scale by animateFloatAsState(if (number > 0) .84f else 1f, label = "chosen")
    Box(modifier.background(MaterialTheme.colorScheme.surfaceVariant)
        .clickable(onClickLabel = tr("Показать крупно"), onClick = open)) {
        Box(Modifier.fillMaxSize().graphicsLayer { scaleX = scale; scaleY = scale }) {
            if (picture != null) Image(picture, if (shot.video) tr("Видео") else tr("Фото"), Modifier.fillMaxSize(), contentScale = ContentScale.Crop)
            if (shot.video) Row(Modifier.align(Alignment.BottomStart).padding(5.dp).background(Color.Black.copy(alpha = .5f), CircleShape)
                .padding(start = 2.dp, end = 7.dp, top = 1.dp, bottom = 1.dp), verticalAlignment = Alignment.CenterVertically) {
                Icon(Icons.Default.PlayArrow, null, Modifier.size(16.dp), tint = Color.White)
                Text(duration(shot.length), color = Color.White, style = MaterialTheme.typography.labelSmall)
            }
        }
        Mark(number, Modifier.align(Alignment.TopEnd), toggle)
    }
}

/** The circle that chooses: its number is the order they go in. The finger gets more room than the eye sees. */
@Composable
private fun Mark(number: Int, modifier: Modifier, toggle: () -> Unit) {
    val fill by animateColorAsState(if (number > 0) MaterialTheme.colorScheme.primary else Color.Black.copy(alpha = .08f), label = "mark")
    val label = if (number > 0) tr("Убрать из выбранных") else tr("Выбрать")
    Box(modifier.size(46.dp).clickable(role = Role.Checkbox, onClick = toggle).semantics { contentDescription = label }, Alignment.TopEnd) {
        Box(Modifier.padding(7.dp).size(23.dp).background(fill, CircleShape).border(1.5.dp, Color.White, CircleShape), Alignment.Center) {
            if (number > 0) Text(number.toString(), color = MaterialTheme.colorScheme.onPrimary, style = MaterialTheme.typography.labelMedium)
        }
    }
}

@Composable
private fun Source(label: String, icon: Int, selected: Boolean, click: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    val ink = if (selected) colors.primary else colors.onSurface
    Column(Modifier.clip(RoundedCornerShape(50)).background(if (selected) colors.primary.copy(alpha = .14f) else Color.Transparent)
        .clickable(role = Role.Button, onClick = click).widthIn(min = 104.dp).padding(horizontal = 18.dp, vertical = 7.dp),
        horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(3.dp)) {
        Icon(painterResource(icon), null, Modifier.size(25.dp), tint = ink)
        Text(label, style = MaterialTheme.typography.labelMedium, color = ink)
    }
}

@Composable
private fun SendRow(text: String, edit: (String) -> Unit, count: Int, enabled: Boolean, send: () -> Unit) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 8.dp), Arrangement.spacedBy(8.dp), Alignment.Bottom) {
        Surface(Modifier.weight(1f), RoundedCornerShape(24.dp), Floating(), shadowElevation = 6.dp) {
            BasicTextField(text, edit, Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = 18.dp, vertical = 12.dp), maxLines = 4,
                textStyle = MaterialTheme.typography.bodyLarge.copy(color = MaterialTheme.colorScheme.onSurface),
                cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
                keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences)) { inner ->
                Box {
                    if (text.isEmpty()) Text(tr("Добавить подпись…"), color = MaterialTheme.colorScheme.onSurfaceVariant)
                    inner()
                }
            }
        }
        BadgedBox({ Badge(containerColor = MaterialTheme.colorScheme.onPrimary, contentColor = MaterialTheme.colorScheme.primary) { Text(count.toString()) } }) {
            FilledIconButton(send, Modifier.size(48.dp), enabled = enabled) { Icon(Icons.AutoMirrored.Filled.Send, tr("Отправить")) }
        }
    }
}

/** One of them large, before it is sent; the others are a swipe away. */
@Composable
private fun ShotViewer(shots: List<Shot>, first: Int, chosen: List<Uri>, enabled: Boolean, toggle: (Shot) -> Unit, close: () -> Unit,
                       send: (Shot) -> Unit) {
    val context = LocalContext.current
    Dialog(close, DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        val pages = rememberPagerState(first) { shots.size }
        val now = shots.getOrNull(pages.currentPage) ?: return@Dialog
        Box(Modifier.fillMaxSize().background(Color.Black)) {
            HorizontalPager(pages, Modifier.fillMaxSize(), key = { shots[it].uri.toString() }) { page ->
                val shot = shots[page]
                val picture = rememberThumbnail(shot.uri, 1600) ?: rememberThumbnail(shot.uri, 320)
                Box(Modifier.fillMaxSize(), Alignment.Center) {
                    if (picture != null) Image(picture, null, Modifier.fillMaxSize(), contentScale = ContentScale.Fit)
                    if (shot.video) FilledIconButton({
                        val open = Intent(Intent.ACTION_VIEW, shot.uri).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                        try { context.startActivity(open) } catch (_: android.content.ActivityNotFoundException) { }
                    }, Modifier.size(64.dp), colors = IconButtonDefaults.filledIconButtonColors(Color.Black.copy(alpha = .55f), Color.White)) {
                        Icon(Icons.Default.PlayArrow, tr("Воспроизвести"), Modifier.size(36.dp))
                    }
                }
            }
            CompositionLocalProvider(LocalContentColor provides Color.White) {
                Box(Modifier.fillMaxSize().safeDrawingPadding().padding(8.dp)) {
                    IconButton(close, Modifier.align(Alignment.TopStart)) { Icon(Icons.AutoMirrored.Filled.ArrowBack, tr("Назад")) }
                    Mark(chosen.indexOf(now.uri) + 1, Modifier.align(Alignment.TopEnd)) { toggle(now) }
                    FilledIconButton({ send(now) }, Modifier.align(Alignment.BottomEnd).size(56.dp), enabled = enabled) {
                        Icon(Icons.AutoMirrored.Filled.Send, tr("Отправить"))
                    }
                }
            }
        }
    }
}
