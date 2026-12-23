package org.omni.android.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.ActivityInfo
import android.graphics.BitmapFactory
import android.text.InputType
import android.util.Base64
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.annotation.DrawableRes
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.PointerEventTimeoutCancellationException
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.layout
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.toSize
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import kotlin.math.hypot
import kotlin.math.roundToInt
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.omni.android.CallCenter
import org.omni.android.CallMedia
import org.omni.android.CallView
import org.omni.android.OmniApplication
import org.omni.android.R
import org.omni.android.core.*

private val Glass = Color(0xE61B2433)
private val Blue = Color(0xFF6EA8FE)
private val EndRed = Color(0xFFFF6B70)

/** The other side's cursor as the core tells it. */
private class Pointer {
    var shape by mutableStateOf<ImageBitmap?>(null)
    var hot by mutableStateOf(Offset.Zero)
    /** 0..1 across the shared screen: ours, or where the other side put it. */
    var at by mutableStateOf(Offset(.5f, .5f))
    var ours = false

    fun take(cursor: org.json.JSONObject) {
        cursor.optJSONObject("shape")?.let { given ->
            val png = Base64.decode(given.getString("png"), Base64.DEFAULT)
            shape = BitmapFactory.decodeByteArray(png, 0, png.size)?.asImageBitmap()
            hot = Offset(given.getInt("hotspot_x").toFloat(), given.getInt("hotspot_y").toFloat())
        }
        if (cursor.getInt("shape_id") == 0) shape = null
        if (cursor.getBoolean("inside") && (!ours || cursor.getBoolean("owner_moved")))
            at = Offset(cursor.getInt("x") / 65535f, cursor.getInt("y") / 65535f)
    }
}

/**
 * The other side's computer under our fingers: its screen, its cursor, its keys. [session]: a session of
 * remote control, not a call — then «Завершить» ends it, otherwise it only leaves this screen.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ControlScreen(view: CallView, calls: CallCenter, media: CallMedia?, small: Boolean, session: Boolean, leave: () -> Unit, minimize: () -> Unit) {
    val context = LocalContext.current
    val density = LocalDensity.current
    val haptics = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val core = (context.applicationContext as OmniApplication).core
    val saved = remember { context.getSharedPreferences("control", 0) }
    var mouse by remember { mutableStateOf(saved.getBoolean("mouse", true)) }
    var help by remember { mutableStateOf(!saved.getBoolean("seen", false)) }
    var bar by rememberSaveable { mutableStateOf(true) }
    var wide by rememberSaveable { mutableStateOf(false) }
    val pointer = remember { Pointer() }
    val name = view.call.name
    val able = media != null && view.control.allowed && view.media.remoteVideo

    KeepOn()
    FullScreen()
    Turned(wide)

    // Lives as long as we may control: a new one starts with nothing held.
    val input = remember(media, able) { if (able) ControlInput { at, events -> media?.control(at, events) } else null }
    DisposableEffect(input) { onDispose { input?.stop() } }
    if (able) {
        LaunchedEffect(media) { core.followCursor(pointer::take) }
        LaunchedEffect(media) { core.followCopied(context) }
    }

    val keys = remember { arrayOfNulls<Keys>(1) }
    var latched by remember { mutableStateOf(emptySet<Key>()) }
    fun press(key: Key, with: Collection<Key> = emptyList()) {
        input?.press(key, latched + with)
        latched = emptySet()
    }
    fun type(text: String) {
        // With Ctrl or Alt it is a key that is meant, not a letter.
        val key = text.singleOrNull()?.takeIf { latched.isNotEmpty() }?.let(Key::of)
        if (key != null) press(key) else { input?.type(text); latched = emptySet() }
    }
    fun paste() {
        val text = context.getSystemService(ClipboardManager::class.java).primaryClip
            ?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
        if (text.isEmpty()) return Toast.makeText(context, tr("В буфере обмена телефона нет текста"), Toast.LENGTH_SHORT).show()
        scope.launch {
            try {
                val sent = core.sendClipboard(text)
                // The keys must not overtake the text.
                for (wait in 0 until 40) if (core.clipboardThere(sent)) break else delay(25)
                input?.press(Key.of('v')!!, listOf(Key.CTRL))
            } catch (e: IllegalStateException) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                Toast.makeText(context, e.message, Toast.LENGTH_LONG).show()
            }
        }
    }

    val typing = WindowInsets.isImeVisible
    BackHandler(onBack = minimize)
    BoxWithConstraints(Modifier.fillMaxSize().background(Color.Black)) {
        val room = with(density) { IntSize(maxWidth.roundToPx(), maxHeight.roundToPx()) }.toSize()
        val keyboard = WindowInsets.ime.getBottom(density) + if (typing) with(density) { KeyRowHeight.roundToPx() } else 0
        var picture by remember(media) { mutableStateOf(IntSize.Zero) }
        var place by remember { mutableStateOf(ControlView(room.width, room.height, 0f, 0f)) }
        val now = place.copy(width = room.width, height = room.height, seen = (room.height - keyboard).coerceAtLeast(1f),
            pictureWidth = picture.width.toFloat(), pictureHeight = picture.height.toFloat()).placed()
            .let { if (typing) it.following(pointer.at.x, pointer.at.y) else it }
        val shown = rememberUpdatedState(now)

        if (media != null) RemoteSurface(media, null, sharp = true, Modifier.layout { child, _ ->
            val laid = child.measure(Constraints.fixed(shown.value.shownWidth.roundToInt().coerceAtLeast(1), shown.value.shownHeight.roundToInt().coerceAtLeast(1)))
            layout(room.width.roundToInt(), room.height.roundToInt()) { laid.place(shown.value.left.roundToInt(), shown.value.top.roundToInt()) }
        }) { picture = it; media.pictureSize = it }
        if (small) return@BoxWithConstraints

        val hand = remember(input) {
            object : ControlHand {
                fun put(x: Float, y: Float) {
                    pointer.ours = true
                    pointer.at = Offset(x.coerceIn(0f, 1f), y.coerceIn(0f, 1f))
                    input?.point(pointer.at.x, pointer.at.y)
                }
                override fun move(dx: Float, dy: Float, ms: Long) {
                    val v = shown.value
                    if (v.shownWidth <= 0) return
                    // A quick finger goes further than a slow one: across the screen in one stroke, onto a small button too.
                    val speed = hypot(dx, dy) / density.density / ms.coerceIn(4, 40)
                    val gain = 1f + (speed * .9f).coerceAtMost(1.8f)
                    put(pointer.at.x + dx * gain / v.shownWidth, pointer.at.y + dy * gain / v.shownHeight)
                    place = v.following(pointer.at.x, pointer.at.y)
                }
                override fun moveTo(x: Float, y: Float) = put(shown.value.across(x), shown.value.down(y))
                override fun button(button: MouseButton, down: Boolean) { input?.button(button, down) }
                override fun wheel(right: Int, up: Int) { input?.wheel(right * 120, up * 120) }
                override fun zoom(by: Float, x: Float, y: Float, dx: Float, dy: Float) { place = shown.value.zoomed(by, x, y, dx, dy) }
                override fun felt() = haptics.performHapticFeedback(HapticFeedbackType.LongPress)
            }
        }
        val touch = remember(hand) { ControlTouch(hand, density.density) }
        touch.mouse = mouse
        DisposableEffect(touch) { onDispose { touch.release() } }
        Box(Modifier.fillMaxSize().pointerInput(touch) {
            awaitPointerEventScope {
                while (true) {
                    val due = touch.due
                    val event = if (due == null) awaitPointerEvent() else try {
                        withTimeout((due - android.os.SystemClock.uptimeMillis()).coerceAtLeast(1)) { awaitPointerEvent() }
                    } catch (_: PointerEventTimeoutCancellationException) { null }
                    if (event == null) { touch.time(android.os.SystemClock.uptimeMillis()); continue }
                    touch.fingers(event.changes.filter { it.pressed }.map { Finger(it.id.value, it.position.x, it.position.y) },
                        event.changes.maxOf { it.uptimeMillis })
                    event.changes.forEach { it.consume() }
                }
            }
        })
        if (able) Canvas(Modifier.fillMaxSize()) {
            val v = shown.value
            cursor(pointer, Offset(v.left + pointer.at.x * v.shownWidth, v.top + pointer.at.y * v.shownHeight), v.fit * v.zoom)
        }

        Notice(view, name, able, Modifier.align(if (able) Alignment.TopCenter else Alignment.Center))

        AndroidView({ Keys(it).also { made -> keys[0] = made } }, Modifier.size(1.dp)) {
            it.type = ::type
            it.press = { key, with -> press(key, with) }
        }
        fun keyboard(on: Boolean) {
            val target = keys[0] ?: return
            val ime = context.getSystemService(InputMethodManager::class.java)
            if (on) { target.requestFocus(); ime.showSoftInput(target, 0) } else ime.hideSoftInputFromWindow(target.windowToken, 0)
        }

        if (typing) KeyRow(latched, { latched = if (it in latched) latched - it else latched + it }, ::press, ::paste,
            Modifier.align(Alignment.BottomCenter).imePadding()) { keyboard(false) }
        else {
            AnimatedVisibility(bar, Modifier.align(Alignment.BottomCenter), enter = fadeIn(), exit = fadeOut()) {
                Row(Modifier.safeDrawingPadding().padding(bottom = 12.dp).clip(CircleShape).background(Glass).padding(4.dp)) {
                    Tool(R.drawable.ic_keyboard, tr("Клавиатура"), able) { keyboard(true) }
                    Tool(if (mouse) R.drawable.ic_mouse else R.drawable.ic_touch, if (mouse) tr("Управлять касанием") else tr("Управлять как тачпадом"), able) {
                        mouse = !mouse
                        saved.edit().putBoolean("mouse", mouse).apply()
                        Toast.makeText(context, if (mouse) tr("Экран — тачпад: палец ведёт курсор") else tr("Касание — щелчок в этом месте"), Toast.LENGTH_SHORT).show()
                    }
                    Tool(R.drawable.ic_paste, tr("Вставить текст с телефона"), able, click = ::paste)
                    Tool(R.drawable.ic_rotate, tr("Повернуть экран")) { wide = !wide }
                    Tool(R.drawable.ic_help, tr("Жесты")) { help = true }
                    Tool(null, if (session) tr("Завершить сеанс") else tr("Перестать управлять"), ink = EndRed, click = leave)
                    IconButton({ bar = false }) { Icon(Icons.Default.KeyboardArrowDown, tr("Скрыть панель сеанса"), tint = Color.White.copy(alpha = .7f)) }
                }
            }
            if (!bar) Handle(room.width, room.height) { bar = true }
        }
        if (help) Gestures(mouse) { help = false; saved.edit().putBoolean("seen", true).apply() }
    }
}

private val KeyRowHeight = 52.dp

/** The cursor in the computer's own shape, never too small to be seen; a plain arrow until it is known. */
private fun DrawScope.cursor(pointer: Pointer, at: Offset, scale: Float) {
    val real = maxOf(scale, density * .8f)
    val shape = pointer.shape
    if (shape != null) drawImage(shape, dstOffset = IntOffset((at.x - pointer.hot.x * real).roundToInt(), (at.y - pointer.hot.y * real).roundToInt()),
        dstSize = IntSize((shape.width * real).roundToInt(), (shape.height * real).roundToInt()))
    else {
        val arrow = Path().apply {
            listOf(0f to 0f, 0f to 17f, 4f to 13.2f, 6.6f to 19f, 9.2f to 17.9f, 6.7f to 12.3f, 12f to 12f)
                .forEachIndexed { i, (x, y) -> if (i == 0) moveTo(at.x, at.y) else lineTo(at.x + x * density, at.y + y * density) }
            close()
        }
        drawPath(arrow, Color.White)
        drawPath(arrow, Color.Black, style = Stroke(1.2f * density))
    }
}

/** What we wait for, or what stands in the way on the other side. */
@Composable
private fun Notice(view: CallView, name: String, able: Boolean, modifier: Modifier) {
    val text = view.ended ?: when (view.control.peer) {
        "locked" -> tr("Компьютер «{0}» заблокирован — управлять можно после разблокировки.", name)
        "secure_prompt" -> tr("На компьютере «{0}» Windows спрашивает разрешение администратора — это окно видно и доступно только тому, кто рядом. Чтобы не застревать, запускайте нужное из Omni, открытого там от администратора.", name)
        "owner_active" -> tr("«{0}» сам пользуется мышью — ваш ввод подождёт, пока он не остановится.", name)
        "no_picture" -> tr("Экран компьютера «{0}» не отдаёт картинку — похоже, монитор выключен. Управлять вслепую нельзя.", name)
        "omni_protected" -> tr("Omni на компьютере «{0}» недоступен: у вас ограниченный доступ.", name)
        "admin_window" -> tr("На компьютере «{0}» впереди окно администратора — Windows не пропускает к нему ваш ввод. Закрыть его может только тот, кто рядом; чтобы не застревать, запускайте там Omni от администратора.", name)
        else -> when {
            view.media.pathDown || view.call.phase == CallPhase.RECONNECTING -> tr("Пробуем восстановить сеанс управления.")
            able -> return
            view.call.phase == CallPhase.OUTGOING && view.call.control == "awaiting_owner" -> tr("Ждём, пока на компьютере «{0}» разрешат подключение.", name)
            view.call.phase == CallPhase.OUTGOING -> tr("Подключаемся к компьютеру «{0}»…", name)
            else -> tr("Ждём экран {0}…", name)
        }
    }
    Row(modifier.safeDrawingPadding().padding(12.dp).widthIn(max = 460.dp).clip(RoundedCornerShape(18.dp)).background(Glass)
        .padding(horizontal = 16.dp, vertical = 11.dp), Arrangement.spacedBy(12.dp), Alignment.CenterVertically) {
        if (!able && view.ended == null && view.control.peer == null)
            CircularProgressIndicator(Modifier.size(20.dp), color = Color.White, strokeWidth = 2.dp)
        Text(text, style = MaterialTheme.typography.bodyMedium, color = Color.White)
    }
}

@Composable
private fun Tool(@DrawableRes icon: Int?, label: String, enabled: Boolean = true, ink: Color = Color.White, click: () -> Unit) {
    IconButton(click, Modifier.size(46.dp), enabled, colors = IconButtonDefaults.iconButtonColors(contentColor = ink,
        disabledContentColor = ink.copy(alpha = .35f))) {
        if (icon != null) Icon(painterResource(icon), label, Modifier.size(23.dp)) else Icon(Icons.Default.Close, label, Modifier.size(24.dp))
    }
}

/** What is left of the panel: moved aside when it covers something. */
@Composable
private fun BoxScope.Handle(width: Float, height: Float, open: () -> Unit) {
    var at by remember(width) { mutableStateOf(Offset(width, height * .6f)) }
    val size = with(LocalDensity.current) { 46.dp.toPx() }
    fun held(to: Offset) = Offset(to.x.coerceIn(0f, width - size), to.y.coerceIn(0f, height - size))
    Box(Modifier.align(Alignment.TopStart).offset { held(at).let { IntOffset(it.x.roundToInt(), it.y.roundToInt()) } }.size(46.dp)
        .clip(CircleShape).background(Glass.copy(alpha = .7f)).clickable(onClickLabel = tr("Панель сеанса"), onClick = open)
        .pointerInput(width, height) { detectDragGestures { change, by -> change.consume(); at = held(at) + by } }, Alignment.Center) {
        Icon(painterResource(R.drawable.ic_mouse), tr("Панель сеанса"), Modifier.size(22.dp), tint = Color.White)
    }
}

/** The keys a phone's keyboard has not. Ctrl, Alt and Shift wait for the next key. */
@Composable
private fun KeyRow(latched: Set<Key>, latch: (Key) -> Unit, press: (Key, Collection<Key>) -> Unit, paste: () -> Unit, modifier: Modifier, hide: () -> Unit) {
    Row(modifier.fillMaxWidth().height(KeyRowHeight).background(Color(0xFF151C28)), verticalAlignment = Alignment.CenterVertically) {
        IconButton(hide) { Icon(Icons.Default.KeyboardArrowDown, tr("Скрыть клавиатуру"), tint = Color.White) }
        Row(Modifier.weight(1f).horizontalScroll(rememberScrollState()).padding(end = 8.dp), Arrangement.spacedBy(6.dp)) {
            @Composable fun cap(label: String, on: Boolean = false, click: () -> Unit) = Box(Modifier.height(38.dp).widthIn(min = 42.dp).clip(RoundedCornerShape(9.dp))
                .background(if (on) Blue else Color(0xFF2A3546)).clickable(onClick = click).padding(horizontal = 11.dp), Alignment.Center) {
                Text(label, color = if (on) Color(0xFF0B1220) else Color.White, style = MaterialTheme.typography.labelLarge, maxLines = 1)
            }
            fun plain(key: Key) = { press(key, emptyList()) }
            cap("Esc", click = plain(Key.ESC))
            cap("Tab", click = plain(Key.TAB))
            cap("Ctrl", Key.CTRL in latched) { latch(Key.CTRL) }
            cap("Alt", Key.ALT in latched) { latch(Key.ALT) }
            cap("Shift", Key.SHIFT in latched) { latch(Key.SHIFT) }
            cap("Win", click = plain(Key.WIN))
            cap("←", click = plain(Key.LEFT))
            cap("↑", click = plain(Key.UP))
            cap("↓", click = plain(Key.DOWN))
            cap("→", click = plain(Key.RIGHT))
            cap("Del", click = plain(Key.DELETE))
            cap("Ctrl+C") { press(Key.of('c')!!, listOf(Key.CTRL)) }
            cap(tr("Вставить"), click = paste)
            cap("Ctrl+Z") { press(Key.of('z')!!, listOf(Key.CTRL)) }
            cap("Ctrl+A") { press(Key.of('a')!!, listOf(Key.CTRL)) }
            cap("Alt+Tab") { press(Key.TAB, listOf(Key.ALT)) }
            cap("Win+D") { press(Key.of('d')!!, listOf(Key.WIN)) }
            cap("Alt+F4") { press(Key.f(4), listOf(Key.ALT)) }
            cap("Home", click = plain(Key.HOME))
            cap("End", click = plain(Key.END))
            cap("PgUp", click = plain(Key.PAGE_UP))
            cap("PgDn", click = plain(Key.PAGE_DOWN))
            (1..12).forEach { cap("F$it", click = plain(Key.f(it))) }
        }
    }
}

@Composable
private fun Gestures(mouse: Boolean, close: () -> Unit) {
    AlertDialog(close, { TextButton(close) { Text(tr("Понятно")) } }, title = { Text(if (mouse) tr("Экран — тачпад") else tr("Управление касанием")) }, text = {
        Column(verticalArrangement = Arrangement.spacedBy(9.dp)) {
            (if (mouse) listOf(
                tr("Палец") to tr("ведёт курсор"), tr("Касание") to tr("щелчок"), tr("Касание и сразу движение") to tr("перетащить или выделить"),
                tr("Два пальца") to tr("прокрутка"), tr("Щипок") to tr("приблизить"), tr("Долгое нажатие или касание двумя") to tr("правая кнопка"),
            ) else listOf(
                tr("Касание") to tr("щелчок в этом месте"), tr("Палец") to tr("прокрутка"), tr("Долгое нажатие и движение") to tr("перетащить или выделить"),
                tr("Два пальца") to tr("подвинуть и приблизить"), tr("Долгое нажатие или касание двумя") to tr("правая кнопка"),
            )).forEach { (what, does) ->
                Row(Modifier.fillMaxWidth(), Arrangement.spacedBy(12.dp)) {
                    Text(what, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                    Text(does, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium, textAlign = TextAlign.End,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
    })
}

/** The bars of the phone leave; a stroke from the edge shows them for a moment. */
@Composable
private fun FullScreen() {
    val window = LocalActivity.current?.window ?: return
    DisposableEffect(window) {
        val bars = WindowCompat.getInsetsController(window, window.decorView)
        bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        bars.hide(WindowInsetsCompat.Type.systemBars())
        onDispose { bars.show(WindowInsetsCompat.Type.systemBars()) }
    }
    // A dialog over it brings them back; they leave again with it.
    val front = androidx.compose.ui.platform.LocalWindowInfo.current.isWindowFocused
    LaunchedEffect(front) {
        if (front) WindowCompat.getInsetsController(window, window.decorView).hide(WindowInsetsCompat.Type.systemBars())
    }
}

@Composable
private fun Turned(wide: Boolean) {
    val activity = LocalActivity.current ?: return
    DisposableEffect(activity, wide) {
        activity.requestedOrientation = if (wide) ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE else ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        onDispose { activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED }
    }
}

/** What was copied on the computer is in the phone's clipboard too; files and pictures stay there. */
private suspend fun OmniCore.followCopied(context: Context) {
    val clipboard = context.getSystemService(ClipboardManager::class.java)
    while (true) {
        val copied = try { takeCopied() } catch (e: IllegalStateException) {
            if (e is kotlinx.coroutines.CancellationException) throw e
            null
        }
        if (copied?.text != null && copied.text.length <= COPIED_MAX) clipboard.setPrimaryClip(ClipData.newPlainText("Omni", copied.text))
        if (copied != null) try { confirmCopied(copied.seq) } catch (e: IllegalStateException) {
            if (e is kotlinx.coroutines.CancellationException) throw e
        }
        delay(500)
    }
}

/** Android's own clipboard takes no more in one piece. */
private const val COPIED_MAX = 256 * 1024

/** Nothing to see: where the phone's keyboard types. */
private class Keys(context: Context) : View(context) {
    var type: (String) -> Unit = {}
    var press: (Key, List<Key>) -> Unit = { _, _ -> }

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(info: EditorInfo): InputConnection {
        // No guesses and no corrections: every letter goes at once, as from a computer's keyboard.
        info.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS or InputType.TYPE_TEXT_FLAG_MULTI_LINE
        info.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        return Line()
    }

    private inner class Line : BaseInputConnection(this, false) {
        /** What a keyboard that composes has put so far: it is changed by what differs. */
        private var composed = ""

        private fun become(text: String) {
            val same = composed.commonPrefixWith(text).length
            repeat(composed.length - same) { press(Key.BACKSPACE, emptyList()) }
            if (text.length > same) type(text.substring(same))
        }

        override fun commitText(text: CharSequence, cursor: Int): Boolean {
            become(text.toString())
            composed = ""
            return true
        }

        override fun setComposingText(text: CharSequence, cursor: Int): Boolean {
            become(text.toString())
            composed = text.toString()
            return true
        }

        override fun finishComposingText(): Boolean {
            composed = ""
            return true
        }

        override fun deleteSurroundingText(before: Int, after: Int): Boolean {
            repeat(before) { press(Key.BACKSPACE, emptyList()) }
            repeat(after) { press(Key.DELETE, emptyList()) }
            return true
        }

        override fun performEditorAction(action: Int): Boolean {
            press(Key.ENTER, emptyList())
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (event.action == KeyEvent.ACTION_DOWN) onKeyDown(event.keyCode, event)
            return true
        }
    }

    override fun onKeyDown(code: Int, event: KeyEvent): Boolean {
        val key = when (code) {
            KeyEvent.KEYCODE_DEL -> Key.BACKSPACE
            KeyEvent.KEYCODE_FORWARD_DEL -> Key.DELETE
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> Key.ENTER
            KeyEvent.KEYCODE_TAB -> Key.TAB
            KeyEvent.KEYCODE_ESCAPE -> Key.ESC
            KeyEvent.KEYCODE_DPAD_LEFT -> Key.LEFT
            KeyEvent.KEYCODE_DPAD_RIGHT -> Key.RIGHT
            KeyEvent.KEYCODE_DPAD_UP -> Key.UP
            KeyEvent.KEYCODE_DPAD_DOWN -> Key.DOWN
            KeyEvent.KEYCODE_MOVE_HOME -> Key.HOME
            KeyEvent.KEYCODE_MOVE_END -> Key.END
            KeyEvent.KEYCODE_PAGE_UP -> Key.PAGE_UP
            KeyEvent.KEYCODE_PAGE_DOWN -> Key.PAGE_DOWN
            in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> Key.f(code - KeyEvent.KEYCODE_F1 + 1)
            else -> null
        }
        // A real keyboard joined to the phone holds these itself.
        val with = listOfNotNull(Key.CTRL.takeIf { event.isCtrlPressed }, Key.ALT.takeIf { event.isAltPressed },
            Key.SHIFT.takeIf { event.isShiftPressed && (key != null || event.isCtrlPressed || event.isAltPressed) })
        val shortcut = key ?: event.displayLabel.takeIf { event.isCtrlPressed || event.isAltPressed }?.let(Key::of)
        if (shortcut != null) press(shortcut, with) else {
            val letter = event.unicodeChar
            if (letter == 0) return super.onKeyDown(code, event)
            type(String(Character.toChars(letter)))
        }
        return true
    }
}
