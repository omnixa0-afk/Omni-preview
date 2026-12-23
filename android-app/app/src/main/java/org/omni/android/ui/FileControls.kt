package org.omni.android.ui

import android.content.Intent
import android.text.format.Formatter
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.omni.android.R
import org.omni.android.core.*

internal val Attachment.canCancel: Boolean
    get() = state in listOf("requested", "downloading", "waiting_for_reconnect", "paused")

internal val Attachment.progress: Float
    get() = (transferred.toFloat() / size.coerceAtLeast(1)).coerceIn(0f, 1f)

/** What a tap does to a file that is not here yet; null — nothing to do (one's own, one that is gone). */
internal fun Attachment.next(outgoing: Boolean): Transfer? = when {
    local || outgoing -> null
    state == "paused" -> Transfer.RESUME
    canCancel -> Transfer.PAUSE
    state in listOf("offered", "available", "failed") -> Transfer.DOWNLOAD
    else -> null
}

internal fun Attachment.stateText(): String = when {
    state == "preparing" -> tr("Подготовка {0}%", (progress * 100).toInt())
    local -> ""
    state == "paused" -> tr("На паузе")
    state == "waiting_for_reconnect" -> tr("Ожидание связи")
    state == "verifying" -> tr("Проверка")
    state == "revoked" -> tr("Доступ отозван")
    state == "unavailable" -> tr("Файл недоступен")
    state == "failed" -> tr("Ошибка загрузки")
    state == "requested" -> tr("Запрошено")
    state == "downloading" -> "${(progress * 100).toInt()}%"
    else -> ""
}

/** A round button with the transfer's progress around it. */
@Composable
internal fun TransferButton(file: Attachment, outgoing: Boolean, start: @Composable () -> Unit, modifier: Modifier = Modifier) {
    val action = file.next(outgoing)
    Box(modifier.size(46.dp).background(Color.Black.copy(alpha = .5f), CircleShape), contentAlignment = Alignment.Center) {
        CompositionLocalProvider(LocalContentColor provides Color.White) {
            when (action) {
                Transfer.PAUSE -> Icon(painterResource(R.drawable.ic_pause), tr("Пауза"))
                Transfer.RESUME, Transfer.DOWNLOAD -> Icon(painterResource(R.drawable.ic_download), tr("Скачать"))
                else -> start()
            }
        }
        if (!file.local && file.canCancel) CircularProgressIndicator(progress = { file.progress }, Modifier.size(42.dp),
            color = Color.White, trackColor = Color.White.copy(alpha = .25f), strokeWidth = 3.dp)
    }
}

/** A file that is not a picture: a plate with its name, a voice message, a round video message. [tail] ends its last line. */
@Composable
internal fun ColumnScope.FileLine(message: Message, act: LineActions, menu: () -> Unit, tail: @Composable () -> Unit) {
    val file = message.attachment ?: return
    val actions = act.actions
    when (file.kind) {
        "voice" -> if (file.local) {
            VoicePlayer(act.audio, message.id, file.duration, file.waveform,
                Modifier.width(260.dp).padding(horizontal = 6.dp), tail)
            return
        }
        "video_note" -> {
            VideoNote(message, act, menu)
            Box(Modifier.align(Alignment.End).padding(horizontal = 10.dp).padding(top = 2.dp)) { tail() }
            return
        }
    }
    val action = file.next(message.outgoing)
    val voice = file.kind == "voice"
    Row(Modifier.combinedClickable(onLongClick = menu) {
        when {
            action != null -> actions.transfer(message.id, action)
            file.local -> act.open(message)
        }
    }.padding(horizontal = 10.dp, vertical = 5.dp), verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        Box(Modifier.size(42.dp).clip(RoundedCornerShape(12.dp)).background(MaterialTheme.colorScheme.primary),
            contentAlignment = Alignment.Center) {
            Icon(painterResource(when (action) {
                Transfer.PAUSE -> R.drawable.ic_pause
                Transfer.RESUME, Transfer.DOWNLOAD -> R.drawable.ic_download
                else -> if (voice) R.drawable.ic_mic else R.drawable.ic_document
            }), when (action) {
                Transfer.PAUSE -> tr("Пауза")
                Transfer.RESUME -> tr("Продолжить")
                Transfer.DOWNLOAD -> tr("Скачать")
                else -> null
            }, tint = MaterialTheme.colorScheme.onPrimary)
        }
        Column(Modifier.weight(1f, fill = false).width(IntrinsicSize.Max)) {
            Text(if (voice) tr("Голосовое сообщение") else file.name, maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
                style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
            val size = if (voice) duration(file.duration) else Formatter.formatShortFileSize(LocalContext.current, file.size)
            val state = file.stateText()
            Row(Modifier.fillMaxWidth(), Arrangement.spacedBy(12.dp), Alignment.CenterVertically) {
                Text(if (state.isEmpty()) size else "$size · $state", Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                tail()
            }
            if ((!file.local && file.canCancel) || file.state == "preparing") LinearProgressIndicator(progress = { file.progress },
                modifier = Modifier.fillMaxWidth().padding(top = 4.dp))
        }
        if (!file.local && !message.outgoing && file.canCancel) IconButton(onClick = { actions.transfer(message.id, Transfer.CANCEL) }) {
            Icon(Icons.Default.Close, tr("Отменить загрузку"))
        }
    }
}

/** Pictures and videos of a line: one as wide as the bubble, more in rows of two (the odd one first, wide). */
@Composable
internal fun Pictures(parts: List<Message>, act: LineActions, menu: () -> Unit) {
    val gap = 2.dp
    Column(verticalArrangement = Arrangement.spacedBy(gap)) {
        if (parts.size == 1) {
            val file = checkNotNull(parts[0].attachment)
            val ratio = if (file.width > 0 && file.height > 0) (file.width.toFloat() / file.height).coerceIn(.7f, 2.2f) else 1.4f
            Picture(parts[0], act, menu, Modifier.fillMaxWidth().aspectRatio(ratio))
            return@Column
        }
        val odd = parts.size % 2
        if (odd == 1) Picture(parts[0], act, menu, Modifier.fillMaxWidth().aspectRatio(1.6f))
        parts.drop(odd).chunked(2).forEach { row ->
            Row(horizontalArrangement = Arrangement.spacedBy(gap)) {
                row.forEach { Picture(it, act, menu, Modifier.weight(1f).aspectRatio(1f)) }
            }
        }
    }
}

@Composable
private fun Picture(message: Message, act: LineActions, menu: () -> Unit, modifier: Modifier) {
    val file = message.attachment ?: return
    val video = file.kind == "video"
    val action = file.next(message.outgoing)
    Box(modifier.combinedClickable(
        onClickLabel = if (video) tr("Смотреть видео") else tr("Открыть фото"), onLongClick = menu,
        // A video plays at once and downloads meanwhile; a picture is opened once it is here.
        onClick = { if (file.local || video) act.view(message.id) else if (action != null) act.actions.transfer(message.id, action) },
    ), contentAlignment = Alignment.Center) {
        PictureTile(message.id, file, act.actions, Modifier.fillMaxSize())
        if (video) {
            Box(Modifier.size(50.dp).background(Color.Black.copy(alpha = .5f), CircleShape), contentAlignment = Alignment.Center) {
                Icon(Icons.Default.PlayArrow, null, Modifier.size(30.dp), tint = Color.White)
            }
            Row(Modifier.align(Alignment.TopStart).padding(6.dp).background(Color.Black.copy(alpha = .5f), CircleShape)
                .padding(horizontal = 8.dp, vertical = 3.dp), verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                Text(duration(file.duration), color = Color.White, style = MaterialTheme.typography.labelSmall)
                val state = file.stateText()
                if (state.isNotEmpty()) Text(state, color = Color.White, style = MaterialTheme.typography.labelSmall)
            }
            if (action != null) Box(Modifier.align(Alignment.BottomStart).padding(6.dp).size(34.dp)
                .background(Color.Black.copy(alpha = .5f), CircleShape)
                .combinedClickable { act.actions.transfer(message.id, action) }, contentAlignment = Alignment.Center) {
                Icon(painterResource(if (action == Transfer.PAUSE) R.drawable.ic_pause else R.drawable.ic_download),
                    if (action == Transfer.PAUSE) tr("Пауза") else tr("Скачать"), Modifier.size(20.dp), tint = Color.White)
            }
        } else if (!file.local) {
            TransferButton(file, message.outgoing, start = { Icon(painterResource(R.drawable.ic_image), null) })
            val state = file.stateText()
            if (state.isNotEmpty()) Text(state, Modifier.align(Alignment.BottomStart).padding(8.dp)
                .background(Color.Black.copy(alpha = .5f), CircleShape).padding(horizontal = 8.dp, vertical = 3.dp),
                color = Color.White, style = MaterialTheme.typography.labelSmall)
        }
    }
}

/** The file in another app, or to another app; that app reads it from the core. */
internal fun android.content.Context.handOver(message: Message, sharing: Boolean): Boolean {
    val file = message.attachment ?: return false
    val uri = FilesProvider.uri(this, message.id, file)
    val type = mimeOf(file) ?: "application/octet-stream"
    val intent = if (sharing) Intent(Intent.ACTION_SEND).setType(type).putExtra(Intent.EXTRA_STREAM, uri)
        else Intent(Intent.ACTION_VIEW).setDataAndType(uri, type)
    intent.clipData = android.content.ClipData.newRawUri(null, uri)
    intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    return try {
        startActivity(if (sharing) Intent.createChooser(intent, null) else intent)
        true
    } catch (_: android.content.ActivityNotFoundException) {
        false
    }
}
