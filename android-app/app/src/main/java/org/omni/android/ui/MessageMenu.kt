package org.omni.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Share
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.painterResource
import org.omni.android.R
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import org.omni.android.core.*

/** What to do with a message (an album's messages together), from the bottom of the screen. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun MessageMenu(line: Line, state: UiState, actions: UiActions, dismiss: () -> Unit) {
    var asking by remember { mutableStateOf<Boolean?>(null) } // true — where to forward, false — delete?
    val ids = line.parts.map { it.id }
    when (asking) {
        true -> return ChatPicker(tr("Переслать в чат"), state, dismiss) { dismiss(); actions.forward(ids, it) }
        false -> return DeleteDialog(line, state, actions, dismiss)
        null -> {}
    }
    val context = LocalContext.current
    val message = line.head
    val files = line.parts.filter { it.attachment != null }
    val here = files.isNotEmpty() && files.all { it.attachment?.local == true }
    val body = line.parts.firstOrNull { it.body.isNotBlank() }?.body.orEmpty()
    ModalBottomSheet(onDismissRequest = dismiss, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)) {
        Column(Modifier.verticalScroll(rememberScrollState()).padding(bottom = 12.dp)) {
            Row(Modifier.fillMaxWidth().padding(horizontal = 12.dp), Arrangement.SpaceBetween) {
                for (emoji in listOf("👍", "❤️", "😂", "🔥", "😢", "🎉")) {
                    val mine = message.reactions.any { it.mine && it.emoji == emoji }
                    IconToggleButton(checked = mine, onCheckedChange = { dismiss(); actions.react(message, emoji) },
                        modifier = Modifier.size(50.dp).background(
                            if (mine) MaterialTheme.colorScheme.primaryContainer else Color.Transparent, CircleShape)) {
                        Text(emoji, fontSize = 26.sp)
                    }
                }
            }
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            MenuAction(tr("Ответить"), R.drawable.ic_reply) { dismiss(); actions.replyTo(message) }
            if (body.isNotBlank()) MenuAction(tr("Скопировать")) {
                dismiss()
                copy(context, "Omni", body, sensitive = true)
            }
            if (here || files.isEmpty() && body.isNotBlank()) MenuAction(tr("Переслать"), R.drawable.ic_forward) { asking = true }
            if (here) {
                MenuAction(tr("Сохранить на телефон"), R.drawable.ic_download) { dismiss(); files.forEach { actions.saveToPhone(it.id) } }
                if (files.size == 1) MenuAction(tr("Поделиться"), vector = Icons.Default.Share) {
                    dismiss()
                    context.handOver(files[0], sharing = true)
                }
            }
            files.filter { !it.outgoing && it.attachment?.local == false && it.attachment.canCancel }.takeIf { it.isNotEmpty() }?.let { coming ->
                MenuAction(tr("Отменить загрузку"), vector = Icons.Default.Close) {
                    dismiss()
                    coming.forEach { actions.transfer(it.id, Transfer.CANCEL) }
                }
            }
            val pinned = state.pinned.any { it.id == message.id }
            MenuAction(if (pinned) tr("Открепить") else tr("Закрепить"), R.drawable.ic_pin) { dismiss(); actions.pin(message.id, !pinned) }
            MenuAction(tr("Удалить"), vector = Icons.Default.Delete, destructive = true) { asking = false }
        }
    }
}

@Composable
private fun MenuAction(label: String, icon: Int? = null, vector: ImageVector? = null, destructive: Boolean = false, click: () -> Unit) {
    val color = if (destructive) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface
    Row(Modifier.fillMaxWidth().clickable(onClick = click).heightIn(min = 50.dp).padding(horizontal = 22.dp),
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(18.dp)) {
        Box(Modifier.size(24.dp)) {
            if (icon != null) Icon(painterResource(icon), null, tint = color)
            if (vector != null) Icon(vector, null, tint = color)
        }
        Text(label, color = color, style = MaterialTheme.typography.bodyLarge)
    }
}

/** The chats one can write to. */
@Composable
internal fun ChatPicker(title: String, state: UiState, dismiss: () -> Unit, pick: (String) -> Unit) {
    Dialog(onDismissRequest = dismiss) {
        Surface(shape = RoundedCornerShape(22.dp)) {
            Column(Modifier.fillMaxWidth().padding(vertical = 12.dp)) {
                Text(title, Modifier.padding(16.dp), style = MaterialTheme.typography.titleLarge)
                val chats = state.chats.filter { it.group == null || it.group.status == "member" }
                if (chats.isEmpty()) Hint(tr("Пока нет чатов"), Modifier.padding(16.dp))
                LazyColumn(Modifier.weight(1f, fill = false)) {
                    items(chats, key = { it.dialogKey }) { chat ->
                        Row(Modifier.fillMaxWidth().clickable(enabled = !state.busy) { pick(chat.dialogKey) }
                            .padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                            Avatar(chat.name, chat.seed, 40.dp, chat.contact?.avatar ?: chat.group?.avatar,
                                state.presence(chat.contact))
                            Text(chat.name, Modifier.padding(start = 12.dp), maxLines = 1, overflow = TextOverflow.Ellipsis)
                        }
                    }
                }
                TextButton(onClick = dismiss, modifier = Modifier.align(Alignment.End).padding(end = 12.dp)) { Text(tr("Отмена")) }
            }
        }
    }
}

@Composable
private fun DeleteDialog(line: Line, state: UiState, actions: UiActions, dismiss: () -> Unit) {
    val mine = line.head.outgoing
    var everyone by remember { mutableStateOf(mine) }
    AlertDialog(onDismissRequest = dismiss,
        title = { Text(if (line.album) tr("Удалить сообщения ({0})?", line.parts.size) else tr("Удалить это сообщение?")) },
        text = {
            Column {
                if (mine) Row(Modifier.fillMaxWidth().clickable { everyone = !everyone }, verticalAlignment = Alignment.CenterVertically) {
                    Checkbox(everyone, { everyone = it })
                    Text(if (state.dialogGroup != null) tr("Удалить у всех в группе") else tr("Удалить и у собеседника"))
                }
                Hint(if (everyone) tr("Уже сохранённые копии останутся.") else tr("Исчезнет только у вас."))
            }
        },
        confirmButton = {
            TextButton(enabled = !state.busy, onClick = { dismiss(); actions.deleteMessages(line.parts.map { it.id }, everyone) }) {
                Text(tr("Удалить"), color = MaterialTheme.colorScheme.error)
            }
        },
        dismissButton = { TextButton(onClick = dismiss) { Text(tr("Отмена")) } })
}

@Composable
internal fun PinnedBar(pins: List<Quote>, busy: Boolean, actions: UiActions) {
    var index by remember(pins) { mutableIntStateOf(0) }
    val pin = pins[index]
    Surface {
        Row(Modifier.fillMaxWidth().padding(start = 14.dp), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f).clickable(enabled = pins.size > 1) {
                index = (index + 1) % pins.size
            }.padding(vertical = 7.dp)) {
                Text(if (pins.size == 1) tr("Закреплено") else tr("Закреплено · {0} из {1}", index + 1, pins.size),
                    color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.labelLarge)
                Text(coreText(pin.text).ifBlank { tr("Вложение") }, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodyMedium)
            }
            TextButton(enabled = !busy, onClick = { actions.pin(pin.id, false) }) { Text(tr("Открепить")) }
        }
    }
}
