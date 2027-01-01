package org.omni.android.ui

import org.omni.android.core.Danger
import org.omni.android.core.Leaving
import org.omni.android.core.tr

import androidx.activity.compose.BackHandler
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.util.LruCache
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.omni.android.core.AvatarSource
import org.omni.android.core.Contact
import org.omni.android.core.Presence
import androidx.compose.foundation.background
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

// Match the cool slate surfaces, initials and two message colours of the desktop app.
private val Light = lightColorScheme(
    primary = Color(0xFF4C6091),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFDCE6F6),
    onPrimaryContainer = Color(0xFF192F51),
    secondaryContainer = Color(0xFFE4EAF4),
    onSecondaryContainer = Color(0xFF354C79),
    background = Color(0xFFEEF2F8),
    onBackground = Color(0xFF101725),
    surface = Color.White,
    onSurface = Color(0xFF101725),
    surfaceVariant = Color(0xFFE7EDF6),
    onSurfaceVariant = Color(0xFF55617A),
    outline = Color(0xFF687995),
    outlineVariant = Color(0xFFD5DEEA),
    // Menus, sheets and dialogs: Material's own are tinted purple.
    surfaceContainerLowest = Color.White,
    surfaceContainerLow = Color.White,
    surfaceContainer = Color.White,
    surfaceContainerHigh = Color.White,
    surfaceContainerHighest = Color(0xFFE7EDF6),
)
internal val Dark = darkColorScheme(
    primary = Color(0xFFADBEE1),
    onPrimary = Color(0xFF0E1D35),
    primaryContainer = Color(0xFF1D324F),
    onPrimaryContainer = Color(0xFFF7FAFF),
    secondaryContainer = Color(0xFF223349),
    onSecondaryContainer = Color(0xFFEAF0FA),
    background = Color(0xFF0A111A),
    onBackground = Color(0xFFF7FAFF),
    surface = Color(0xFF0F1924),
    onSurface = Color(0xFFF7FAFF),
    surfaceVariant = Color(0xFF172232),
    onSurfaceVariant = Color(0xFFB4BFCC),
    outline = Color(0xFF8C9FBC),
    outlineVariant = Color(0xFF263A54),
    surfaceContainerLowest = Color(0xFF0F1924),
    surfaceContainerLow = Color(0xFF141F2D),
    surfaceContainer = Color(0xFF172232),
    surfaceContainerHigh = Color(0xFF1A2637),
    surfaceContainerHighest = Color(0xFF223349),
)
private val Black = Dark.copy(background = Color.Black, surface = Color.Black, surfaceVariant = Color(0xFF10151B))

@Composable
fun OmniApp(state: UiState, actions: UiActions) {
    val colors = when (state.theme) {
        ThemeMode.SYSTEM -> if (isSystemInDarkTheme()) Dark else Light
        ThemeMode.LIGHT -> Light
        ThemeMode.DARK -> Dark
        ThemeMode.AMOLED -> Black
    }
    MaterialTheme(colorScheme = colors) {
        val notices = remember { SnackbarHostState() }
        LaunchedEffect(state.notice) {
            val notice = state.notice ?: return@LaunchedEffect
            notices.showSnackbar(tr(notice), withDismissAction = true, duration = SnackbarDuration.Short)
            actions.dismissNotice()
        }
        // Not a passing notice: the profile is gone, and the user may look at the phone much later.
        if (state.takenBack) AlertDialog(
            onDismissRequest = actions::closeTakenBack,
            title = { Text(tr("Телефон отозван")) },
            text = { Text(tr("Аккаунт отозвал этот телефон: профиль стёрт. Создайте профиль или восстановитесь по фразе.")) },
            confirmButton = { TextButton(onClick = actions::closeTakenBack) { Text(tr("Понятно")) } },
        )
        Surface(Modifier.fillMaxSize(), color = colors.background) {
            Box(Modifier.safeDrawingPadding().fillMaxSize(), contentAlignment = Alignment.TopCenter) {
                Column(Modifier.widthIn(max = 680.dp).fillMaxSize()) {
                    CallBar((androidx.compose.ui.platform.LocalContext.current.applicationContext as org.omni.android.OmniApplication).calls)
                Box(Modifier.weight(1f).fillMaxWidth()) {
                    when {
                        state.loading -> CircularProgressIndicator(Modifier.align(Alignment.Center))
                        state.startupError != null -> StartupError(state.startupError, actions::retry)
                        state.phrase != null -> Recovery(state.phrase, state.busy, actions::finishRecovery, actions::cancelRecovery)
                        state.profile == null && state.closed != null ->
                            Unlock(state.closed, state.busy, actions::unlock) { actions.prepareLeaving(Leaving.DELETE) }
                        state.profile == null && state.backup ->
                            BackupRestore(state.busy, actions::importBackup, actions::cancelBackup)
                        state.profile == null -> Welcome(state.busy, actions::create, actions::restore, actions::pickBackup)
                    else -> CompositionLocalProvider(LocalAvatars provides remember(state.profile.id) {
                        AvatarImages(actions::readAvatar)
                    }) { Home(state, actions) }
                    }
                    if (state.shared != null && state.profile != null) CompositionLocalProvider(LocalAvatars provides
                        remember(state.profile.id) { AvatarImages(actions::readAvatar) }) {
                        ChatPicker(tr("Отправить в чат"), state, { actions.shareInto(null) }) { actions.shareInto(it) }
                    }
                    state.danger?.let { LeavingDialog(it, state.busy, actions::confirmLeaving, actions::dismissLeaving) }
                    SnackbarHost(notices, Modifier.align(Alignment.BottomCenter))
                }
                }
            }
        }
    }
}

@Composable
internal fun ScreenHeader(
    title: String,
    onBack: (() -> Unit)? = null,
    subtitle: String? = null,
    shortSubtitle: String? = null,
    onTitle: (() -> Unit)? = null,
    leading: (@Composable () -> Unit)? = null,
    trailing: @Composable RowScope.() -> Unit = {},
) {
    if (onBack != null) BackHandler(onBack = onBack)
    Row(
        Modifier.fillMaxWidth().heightIn(min = 64.dp)
            .padding(start = if (onBack == null) 20.dp else 4.dp, end = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (onBack != null) IconButton(onClick = onBack) {
            Icon(Icons.AutoMirrored.Filled.ArrowBack, tr("Назад"))
        }
        leading?.invoke()
        Column(Modifier.weight(1f).then(if (onTitle == null) Modifier else
            Modifier.clickable(onClickLabel = tr("О контакте"), onClick = onTitle))) {
            Text(
                title, maxLines = 1, overflow = TextOverflow.Ellipsis,
                style = if (onBack != null) MaterialTheme.typography.titleLarge else MaterialTheme.typography.headlineMedium,
                fontWeight = FontWeight.SemiBold,
            )
            if (subtitle != null) FittingLine(subtitle, shortSubtitle ?: subtitle)
        }
        trailing()
    }
}

/** One small line: [full] where it fits whole, else [short]. Read aloud, it is always the full one. */
@Composable
private fun FittingLine(full: String, short: String) {
    val style = MaterialTheme.typography.bodySmall
    val measurer = rememberTextMeasurer()
    BoxWithConstraints {
        val fits = remember(full, style, constraints.maxWidth, measurer) {
            measurer.measure(full, style, maxLines = 1, softWrap = false).size.width <= constraints.maxWidth
        }
        Text(if (fits) full else short, Modifier.clearAndSetSemantics { contentDescription = full }, maxLines = 1,
            overflow = TextOverflow.Ellipsis, style = style, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** Decoded profile photos by hash, and how to read one (through the core: the files are encrypted). */
internal class AvatarImages(val read: suspend (String) -> ByteArray?) {
    val cache = LruCache<String, Bitmap>(64)
}

internal val LocalAvatars = staticCompositionLocalOf<AvatarImages> { error("Missing avatar cache") }

/** The dot of [contact] now: a live link first, else whether it was heard lately. */
internal fun UiState.presence(contact: Contact?): Presence = when {
    contact == null || contact.pending -> Presence.NONE
    else -> online[contact.accountId] ?: if (contact.recent) Presence.RECENT else Presence.NONE
}

internal fun presenceText(presence: Presence) = when (presence) {
    Presence.DIRECT, Presence.ROUTED -> tr("В сети")
    Presence.RECENT -> tr("Недавно в сети")
    Presence.NONE -> tr("Не в сети")
}

/** Green — directly, blue — through other nodes, amber — was here minutes ago; the same on Windows. */
private fun presenceColor(presence: Presence) = when (presence) {
    Presence.DIRECT -> Color(0xFF2FA96B)
    Presence.ROUTED -> Color(0xFF3B8EEA)
    else -> Color(0xFFE5A50A)
}

/** The photo with its dot. The ring around the dot is cut out of the photo, so it suits any background. */
@Composable
internal fun Avatar(name: String, seed: String?, size: Dp = 48.dp, source: AvatarSource? = null, presence: Presence) {
    if (presence == Presence.NONE) return Avatar(name, seed, size, source)
    Box(Modifier.size(size).graphicsLayer { compositingStrategy = CompositingStrategy.Offscreen }.drawWithContent {
        drawContent()
        val dot = maxOf(5.dp.toPx(), this.size.width * .13f)
        val center = Offset(this.size.width - dot - 1.dp.toPx(), this.size.height - dot - 1.dp.toPx())
        drawCircle(Color.Black, dot + 2.dp.toPx(), center, blendMode = BlendMode.Clear)
        drawCircle(presenceColor(presence), dot, center)
    }) { Avatar(name, seed, size, source) }
}

/** [seed]: whose colour it is without a photo — the account id, a group's id; null — not known. */
@Composable
internal fun Avatar(name: String, seed: String?, size: Dp = 48.dp, source: AvatarSource? = null) {
    if (source != null) key(source) {
        val avatars = LocalAvatars.current
        val cache = avatars.cache
        val image by produceState(cache.get(source.hash), source) {
            if (value == null) value = withContext(Dispatchers.IO) {
                try {
                    val bytes = avatars.read(source.path) ?: return@withContext null
                    ImageDecoder.decodeBitmap(ImageDecoder.createSource(java.nio.ByteBuffer.wrap(bytes))) { decoder, info, _ ->
                        val side = maxOf(info.size.width, info.size.height)
                        if (side > 192) decoder.setTargetSize(
                            (info.size.width * 192L / side).toInt().coerceAtLeast(1),
                            (info.size.height * 192L / side).toInt().coerceAtLeast(1))
                    }.also { cache.put(source.hash, it) }
                } catch (_: IOException) {
                    null // Corrupt avatar. Keep the initials.
                }
            }
        }
        val bitmap = image
        if (bitmap != null) {
            Image(bitmap.asImageBitmap(), null, Modifier.size(size).clip(CircleShape), contentScale = ContentScale.Crop)
            return
        }
    }
    val initials = remember(name) {
        name.trim().split(Regex("\\s+"), limit = 3).take(2).joinToString("") {
            if (it.isEmpty()) "" else it.substring(0, it.offsetByCodePoints(0, 1)).uppercase()
        }.ifBlank { "?" }
    }
    Box(
        Modifier.size(size).background(avatarColor(seed), CircleShape).clearAndSetSemantics {},
        contentAlignment = Alignment.Center,
    ) {
        Text(
            initials, color = Color.White, fontSize = (size.value * 0.36f).sp,
            fontWeight = FontWeight.SemiBold, maxLines = 1,
        )
    }
}

@Composable
internal fun ActionButton(
    title: String,
    enabled: Boolean = true,
    busy: Boolean = false,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick, enabled = enabled && !busy,
        modifier = Modifier.fillMaxWidth().heightIn(min = 54.dp), shape = RoundedCornerShape(16.dp),
    ) {
        if (busy) CircularProgressIndicator(Modifier.size(22.dp), strokeWidth = 2.dp)
        else Text(title, style = MaterialTheme.typography.titleMedium)
    }
}

@Composable
internal fun Hint(text: String, modifier: Modifier = Modifier) {
    Text(text, modifier, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)
}

/** Sign-out or delete: what it does, in the core's words, before the user confirms. */
@Composable
private fun LeavingDialog(danger: Danger, busy: Boolean, confirm: () -> Unit, dismiss: () -> Unit) {
    val delete = danger.kind == Leaving.DELETE
    AlertDialog(
        onDismissRequest = { if (!busy) dismiss() },
        title = { Text(danger.title) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(danger.summary)
                danger.consequences.forEach { Text("• $it", style = MaterialTheme.typography.bodyMedium) }
            }
        },
        confirmButton = {
            TextButton(enabled = !busy, onClick = confirm) {
                Text(if (delete) tr("Удалить") else tr("Выйти"),
                    color = if (delete) MaterialTheme.colorScheme.error else Color.Unspecified)
            }
        },
        dismissButton = { TextButton(enabled = !busy, onClick = dismiss) { Text(tr("Отмена")) } },
    )
}
