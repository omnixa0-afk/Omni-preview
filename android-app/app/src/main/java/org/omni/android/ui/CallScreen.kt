package org.omni.android.ui

import android.Manifest
import android.app.KeyguardManager
import android.content.Context
import android.content.pm.PackageManager
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.DrawableRes
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.VectorConverter
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.round
import androidx.compose.ui.zIndex
import kotlinx.coroutines.launch
import kotlinx.coroutines.delay
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import androidx.lifecycle.repeatOnLifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.Lifecycle
import org.json.JSONObject
import org.omni.android.*
import org.omni.android.R
import org.omni.android.core.*

private val Night = Brush.verticalGradient(listOf(Color(0xFF1B2C47), Color(0xFF0B121D)))
private val Shade = Brush.verticalGradient(0f to Color.Black.copy(alpha = .6f), .2f to Color.Transparent,
    .62f to Color.Transparent, 1f to Color.Black.copy(alpha = .75f))
private val Tile = Color(0xFF222E40)
private val Red = Color(0xFFE5484D)
private val Green = Color(0xFF2FA96B)

/** Runs what needs the microphone (and the camera), asking for them first. */
@Composable
internal fun rememberCalling(): (video: Boolean, then: (video: Boolean) -> Unit) -> Unit {
    val context = LocalContext.current
    var waiting by remember { mutableStateOf<Pair<Boolean, (Boolean) -> Unit>?>(null) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        val (video, then) = waiting ?: return@rememberLauncherForActivityResult
        waiting = null
        if (context.allows(Manifest.permission.RECORD_AUDIO)) then(video && context.allows(Manifest.permission.CAMERA))
        else Toast.makeText(context, tr("Разрешите Omni микрофон в настройках телефона"), Toast.LENGTH_LONG).show()
    }
    return { video, then ->
        val needed = listOfNotNull(Manifest.permission.RECORD_AUDIO, Manifest.permission.CAMERA.takeIf { video })
            .filterNot(context::allows)
        if (needed.isEmpty()) then(video) else {
            waiting = video to then
            ask.launch(needed.toTypedArray())
        }
    }
}

private fun Context.allows(permission: String) = checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

@Composable
internal fun CallScreen(shown: CallView, calls: CallCenter, small: Boolean, answering: Boolean, answered: () -> Unit, close: () -> Unit) {
    val calling = rememberCalling()
    val app = LocalContext.current.applicationContext as OmniApplication
    // «Ничего» holds for the locked screen too: until the call is talked, it does not say whose it is.
    // Unlocking gives the window its focus back.
    val focused = LocalWindowInfo.current.isWindowFocused
    val locked = remember(focused, shown.call.phase) { app.getSystemService(KeyguardManager::class.java).isKeyguardLocked }
    val view = if (locked && app.hidden && shown.call.incoming && shown.call.connectedAt == null)
        shown.copy(call = shown.call.copy(name = "Omni"), avatar = null, seed = null, members = emptyMap()) else shown
    val call = view.call
    val media = calls.media.takeIf { view.ended == null && !call.rings }
    LaunchedEffect(answering) {
        if (!answering) return@LaunchedEffect
        answered()
        if (call.rings) calling(false) { calls.answer() }
    }
    // Theirs to show, ours to control: in a call it is asked for, a session is nothing else.
    var controlling by rememberSaveable { mutableStateOf(false) }
    if (call.control != null || controlling && view.control.allowed && view.media.remoteVideo) {
        MaterialTheme(colorScheme = Dark) {
            ControlScreen(view, calls, media, small, session = call.control != null,
                leave = { if (call.control != null) calls.end() else controlling = false }, minimize = close)
        }
        return
    }
    controlling = false
    BackHandler(onBack = close)
    val video = media != null && call.groupId == null && view.media.remoteVideo
    if (video || view.camera) KeepOn()
    MaterialTheme(colorScheme = Dark) {
        CompositionLocalProvider(LocalContentColor provides Color.White,
            LocalAvatars provides remember { AvatarImages(app.core::avatarBytes) }) {
            Box(Modifier.fillMaxSize().background(Night)) {
                var controls by remember { mutableStateOf(true) }
                // Our picture is the large one, the other side's the small one.
                var swapped by rememberSaveable { mutableStateOf(false) }
                if (!view.camera) swapped = false
                val picture = video || swapped
                if (media != null && call.groupId == null) Pictures(view, calls, media, video, swapped && !small, small, controls,
                    swap = { swapped = !swapped }, toggle = { controls = !controls })
                if (small) return@Box
                LaunchedEffect(picture, controls) {
                    if (!picture) controls = true else if (controls) {
                        delay(5_000)
                        controls = false
                    }
                }
                // White on a light picture is not read without it.
                AnimatedVisibility(picture && controls, enter = fadeIn(), exit = fadeOut()) { Box(Modifier.fillMaxSize().background(Shade)) }
                Column(Modifier.fillMaxSize().safeDrawingPadding(), horizontalAlignment = Alignment.CenterHorizontally) {
                    AnimatedVisibility(controls, enter = fadeIn(), exit = fadeOut()) { Head(view, picture || call.groupId != null, close) }
                    Box(Modifier.weight(1f).fillMaxWidth()) {
                        when {
                            call.groupId != null && !call.rings && media != null -> Tiles(view, calls, media)
                            !picture -> Face(view)
                        }
                    }
                    AnimatedVisibility(controls, enter = fadeIn(), exit = fadeOut()) {
                        if (view.ended == null) if (call.rings) Answer(calls, calling) else Controls(view, calls, calling) { controlling = true }
                        else Spacer(Modifier.height(120.dp))
                    }
                }
            }
        }
    }
}

/**
 * The two pictures of a call: one on the whole screen, the other in a window that is dragged to any corner
 * and changes places with the large one by a tap. Ours, when large, is brought closer with two fingers.
 */
@Composable
private fun Pictures(view: CallView, calls: CallCenter, media: CallMedia, video: Boolean, swapped: Boolean, alone: Boolean,
                     controls: Boolean, swap: () -> Unit, toggle: () -> Unit) {
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val density = LocalDensity.current
        val safe = WindowInsets.safeDrawing.asPaddingValues()
        val wide = maxWidth > maxHeight
        // A part of this screen, whatever it is: a small phone keeps room, a tablet does not get a stamp.
        val short = (minOf(maxWidth, maxHeight) * .29f).coerceIn(84.dp, 220.dp)
        val (width, height) = if (wide) short * 1.5f to short else short to short * 1.5f
        var right by rememberSaveable { mutableStateOf(true) }
        var low by rememberSaveable { mutableStateOf(false) }
        // The corners are inside what the name above and the buttons below leave.
        val top = safe.calculateTopPadding() + if (controls) 64.dp else 12.dp
        val bottom = maxHeight - height - safe.calculateBottomPadding() - if (controls) (if (view.camera) 178.dp else 130.dp) else 12.dp
        fun corner(right: Boolean, low: Boolean) = with(density) {
            Offset((if (right) maxWidth - width - 12.dp else 12.dp).toPx(), (if (low) maxOf(top, bottom) else top).toPx())
        }
        val place = remember { Animatable(corner(right, low), Offset.VectorConverter) }
        var dragging by remember { mutableStateOf(false) }
        val home = corner(right, low)
        LaunchedEffect(home, dragging) { if (!dragging) place.animateTo(home, spring(.8f, Spring.StiffnessMediumLow)) }
        val scope = rememberCoroutineScope()
        val across = with(density) { (maxWidth - width).toPx() }
        val down = with(density) { (maxHeight - height).toPx() }
        val shape = RoundedCornerShape(16.dp)
        val window = Modifier.offset { place.value.round() }.size(width, height).zIndex(3f)
            .pointerInput(across, down) {
                // Kept apart from the animation: several moves may come before it takes one.
                var at = Offset.Zero
                detectDragGestures(onDragStart = { dragging = true; at = place.value }, onDragCancel = { dragging = false }, onDragEnd = {
                    right = at.x > across / 2
                    low = at.y > down / 2
                    dragging = false
                }) { change, by ->
                    change.consume()
                    val to = at + by
                    at = Offset(to.x.coerceIn(0f, across), to.y.coerceIn(0f, down))
                    scope.launch { place.snapTo(at) }
                }
            }
            .clickable(remember { MutableInteractionSource() }, null, onClickLabel = tr("Показать крупно"), onClick = swap)
            .clip(shape).border(1.dp, Color.White.copy(alpha = .25f), shape)
        val whole = Modifier.fillMaxSize()
        // Drawn from the start of the talk: the core learns that a picture comes from its being drawn.
        // Until one does, the screen without a picture lies over it.
        RemotePicture(media, null, true, if (swapped) window else whole)
        if (!video) {
            if (!swapped) Box(whole.zIndex(1f).background(Night))
            else Box(window.background(Tile), Alignment.Center) { Avatar(view.call.name, view.seed, 64.dp, view.avatar) }
        }
        if (alone) return@BoxWithConstraints
        if (view.camera) OwnPicture(calls, if (swapped) whole else window)
        if (video || swapped) Box(whole.zIndex(2f)
            .pointerInput(swapped) { if (swapped) detectTransformGestures { _, _, closer, _ -> if (closer != 1f) media.zoomBy(closer) } }
            .clickable(remember { MutableInteractionSource() }, null, onClickLabel = tr("Показать кнопки"), onClick = toggle))
        val zoom by media.zoom.collectAsState()
        if (swapped && (zoom < .99f || zoom > 1.01f)) Text("%.1f×".format(Loc.locale, zoom), Modifier.zIndex(4f).align(Alignment.TopCenter)
            .padding(top = top).clip(CircleShape).background(Color.Black.copy(alpha = .5f))
            .clickable(onClickLabel = tr("Без приближения")) { media.zoomBy(1 / zoom) }.padding(horizontal = 14.dp, vertical = 6.dp))
    }
}

@Composable
private fun Head(view: CallView, named: Boolean, close: () -> Unit) {
    Row(Modifier.fillMaxWidth().padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
        IconButton(onClick = close) { Icon(Icons.Default.KeyboardArrowDown, tr("Свернуть")) }
        if (named) Column(Modifier.weight(1f).padding(horizontal = 8.dp)) {
            Text(view.call.name, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleMedium)
            Text(status(view), style = MaterialTheme.typography.bodySmall, color = Color.White.copy(alpha = .75f))
        }
    }
}

@Composable
private fun status(view: CallView): String {
    val call = view.call
    view.ended?.let { return tr(it) }
    if (view.held) return tr("На удержании")
    if (view.media.pathDown || call.phase == CallPhase.RECONNECTING) return tr("Соединение восстанавливается")
    if (call.phase == CallPhase.INCOMING) return if (call.groupId != null) tr("Звонок в группе") else tr("Входящий звонок")
    if (call.phase == CallPhase.OUTGOING) return tr("Звоним…")
    if (call.groupId != null && call.people.size < 2) return tr("Ждём остальных")
    val since = call.connectedAt ?: return tr("Подключаем…")
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val now by produceState(System.currentTimeMillis(), since, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                value = System.currentTimeMillis()
                delay(1_000 - (value - since).mod(1_000L))
            }
        }
    }
    val time = clock(((now - since) / 1000).coerceAtLeast(0))
    return if (call.network == "poor") time + " · " + tr("Слабая связь") else time
}

/** A call without a picture: who it is. */
@Composable
private fun Face(view: CallView) {
    Column(Modifier.fillMaxSize().padding(horizontal = 24.dp), Arrangement.Center, Alignment.CenterHorizontally) {
        Avatar(view.call.name, view.seed, 132.dp, view.avatar)
        Text(view.call.name, Modifier.padding(top = 24.dp, bottom = 6.dp), textAlign = TextAlign.Center, maxLines = 2,
            overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.headlineMedium, fontWeight = FontWeight.SemiBold)
        Text(status(view), color = Color.White.copy(alpha = .75f), style = MaterialTheme.typography.titleMedium)
        if (view.media.microphoneSilent && !view.call.muted) Text(tr("Микрофон ничего не слышит"),
            Modifier.padding(top = 12.dp), color = Color(0xFFFFC46B))
    }
}

@Composable
private fun Answer(calls: CallCenter, calling: (Boolean, (Boolean) -> Unit) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 32.dp, vertical = 36.dp), Arrangement.SpaceBetween) {
        Round(R.drawable.ic_call_end, tr("Отклонить"), Red, big = true, onClick = calls::end)
        Round(R.drawable.ic_videocam, tr("С видео"), Color.White.copy(alpha = .16f), big = true) { calling(true) { calls.answer(it) } }
        Round(R.drawable.ic_call, tr("Принять"), Green, big = true) { calling(false) { calls.answer() } }
    }
}

@Composable
private fun Controls(view: CallView, calls: CallCenter, calling: (Boolean, (Boolean) -> Unit) -> Unit, control: () -> Unit) {
    val quiet = Color.White.copy(alpha = .16f)
    Column(Modifier.fillMaxWidth().padding(bottom = 24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
        if (view.control.allowed && view.media.remoteVideo) FilledTonalButton(control, Modifier.padding(bottom = 12.dp)) {
            Icon(painterResource(R.drawable.ic_computer), null, Modifier.size(20.dp))
            Text(tr("Управлять экраном собеседника"), Modifier.padding(start = 8.dp))
        }
        if (view.camera && view.media.wanted != null) TextButton(calls::turnCamera, Modifier.padding(bottom = 8.dp)) {
            Icon(painterResource(R.drawable.ic_camera_switch), null, Modifier.size(20.dp), tint = Color.White)
            Text(tr("Другая камера"), Modifier.padding(start = 8.dp), color = Color.White)
        }
        Row(Modifier.fillMaxWidth().padding(horizontal = 12.dp), Arrangement.SpaceEvenly) {
            Sound(view, calls, quiet)
            Round(if (view.camera) R.drawable.ic_videocam else R.drawable.ic_videocam_off, tr("Камера"),
                if (view.camera) Color.White else quiet) {
                if (view.camera) calls.camera(false) else calling(true) { if (it) calls.camera(true) }
            }
            Round(if (view.call.muted) R.drawable.ic_mic_off else R.drawable.ic_mic, tr("Микрофон"),
                if (view.call.muted) quiet else Color.White) { calls.mute(!view.call.muted) }
            Round(R.drawable.ic_call_end, tr("Завершить"), Red, onClick = calls::end)
        }
    }
}

/** Where the sound goes: a switch between the ear and the speaker, a list once there is more. */
@Composable
private fun Sound(view: CallView, calls: CallCenter, quiet: Color) {
    var open by remember { mutableStateOf(false) }
    val route = view.route
    val loud = route?.kind == Route.Kind.SPEAKER
    Box {
        Round(when (route?.kind) {
            Route.Kind.BLUETOOTH, Route.Kind.HEADSET -> R.drawable.ic_headset
            else -> R.drawable.ic_volume
        }, when (route?.kind) {
            Route.Kind.BLUETOOTH, Route.Kind.HEADSET -> tr("Наушники")
            else -> tr("Динамик")
        }, if (loud) Color.White else quiet) {
            if (view.routes.size > 2) open = true
            else view.routes.find { it != route }?.let(calls::route)
        }
        DropdownMenu(open, { open = false }) {
            view.routes.forEach { item ->
                DropdownMenuItem(leadingIcon = { RadioButton(item == route, null) }, onClick = { open = false; calls.route(item) },
                    text = { Text(when (item.kind) {
                        Route.Kind.EARPIECE -> tr("Телефон")
                        Route.Kind.SPEAKER -> tr("Динамик")
                        else -> item.name
                    }) })
            }
        }
    }
}

@Composable
private fun Round(@DrawableRes icon: Int, text: String, color: Color, big: Boolean = false, onClick: () -> Unit) {
    Column(horizontalAlignment = Alignment.CenterHorizontally) {
        val ink = if (color == Color.White) Color(0xFF101725) else Color.White
        FilledIconButton(onClick, Modifier.size(if (big) 72.dp else 62.dp), shape = CircleShape,
            colors = IconButtonDefaults.filledIconButtonColors(color, ink)) {
            Icon(painterResource(icon), text, Modifier.size(if (big) 32.dp else 27.dp))
        }
        Text(text, Modifier.padding(top = 8.dp), style = MaterialTheme.typography.labelMedium, color = Color.White.copy(alpha = .85f))
    }
}

/** A group call: a tile for everyone, whoever speaks is framed. */
@Composable
private fun Tiles(view: CallView, calls: CallCenter, media: CallMedia) {
    val people = remember(view.call.people, view.members) {
        view.call.people.sortedWith(compareBy({ it.me }, { view.members[it.pub]?.name.orEmpty() }))
    }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val levels by produceState(emptyMap<String, Float>(), media, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                value = withContext(Dispatchers.IO) {
                    try {
                        val levels = NativeBridge.groupLevels(media.live).json() as JSONObject
                        val senders = levels.getJSONObject("senders")
                        senders.keys().asSequence().associateWith { senders.getDouble(it).toFloat() } +
                            ("" to levels.getDouble("own").toFloat())
                    } catch (_: Exception) { emptyMap() }
                }
                delay(200)
            }
        }
    }
    val wide = LocalConfiguration.current.let { it.screenWidthDp > it.screenHeightDp }
    val columns = when {
        people.size <= 1 -> 1
        people.size == 2 -> if (wide) 2 else 1
        people.size <= 6 -> if (wide) 3 else 2
        else -> if (wide) 4 else 3
    }
    Column(Modifier.fillMaxSize().padding(8.dp), Arrangement.spacedBy(8.dp)) {
        people.chunked(columns).forEach { row ->
            Row(Modifier.weight(1f).fillMaxWidth(), Arrangement.spacedBy(8.dp)) {
                row.forEach { person ->
                    val speaks = !person.muted && (levels[if (person.me) "" else person.tag] ?: 0f) > .02f
                    key(person.pub) {
                        Box(Modifier.weight(1f).fillMaxHeight().clip(RoundedCornerShape(18.dp)).background(Tile)
                            .border(2.dp, if (speaks) Green else Color.Transparent, RoundedCornerShape(18.dp)),
                            contentAlignment = Alignment.Center) {
                            val name = if (person.me) tr("Вы") else view.members[person.pub]?.name ?: tr("Участник")
                            val picture = if (person.me) null else view.media.senders[person.tag]
                            // Before the picture and after it the surface is black: the name's circle covers it.
                            if (picture != null) RemotePicture(media, person.tag, false, Modifier.fillMaxSize())
                            when {
                                picture == true -> Unit
                                person.me && view.camera -> OwnPicture(calls, Modifier.fillMaxSize())
                                else -> Box(Modifier.fillMaxSize().background(Tile), Alignment.Center) {
                                    Avatar(name, view.members[person.pub]?.seed ?: person.pub, if (people.size <= 4) 84.dp else 56.dp)
                                }
                            }
                            Row(Modifier.align(Alignment.BottomStart).padding(8.dp).background(Color.Black.copy(alpha = .45f), CircleShape)
                                .padding(horizontal = 10.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                                if (person.muted) Icon(painterResource(R.drawable.ic_mic_off), tr("Микрофон выключен"),
                                    Modifier.padding(end = 4.dp).size(14.dp))
                                Text(name, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.labelMedium)
                            }
                        }
                    }
                }
            }
        }
    }
}

/** «Вернуться к звонку» over the chats while a call goes on. */
@Composable
internal fun CallBar(calls: CallCenter) {
    val view by calls.view.collectAsState()
    val shown = view?.takeIf { it.ended == null } ?: return
    Row(Modifier.fillMaxWidth().background(Green).clickable(onClick = calls::open).padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically) {
        Icon(painterResource(if (shown.call.control != null) R.drawable.ic_computer else R.drawable.ic_call), null, Modifier.size(18.dp), tint = Color.White)
        Text(shown.call.name, Modifier.weight(1f).padding(horizontal = 10.dp), color = Color.White, maxLines = 1,
            overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.labelLarge)
        Text(status(shown), color = Color.White, style = MaterialTheme.typography.labelLarge)
    }
}
