package org.omni.android.ui

import org.omni.android.core.tr
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import org.omni.android.core.Card
import org.omni.android.core.Presence

private enum class EditContact { RENAME, BLOCK, REMOVE }

@Composable
internal fun ContactCard(card: Card, busy: Boolean, actions: UiActions, presence: Presence, link: String? = null) {
    val contact = card.contact
    val context = LocalContext.current
    var edit by remember { mutableStateOf<EditContact?>(null) }
    var verifying by remember(card) { mutableStateOf(false) }
    val colors = MaterialTheme.colorScheme
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Контакт"), actions::closeCard)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Avatar(contact.name, contact.seed, 84.dp, contact.avatar, presence)
            Text(contact.name, style = MaterialTheme.typography.headlineSmall)
            // In full here: the chat header may have had room for the short form only.
            if (!contact.pending) Hint(link ?: presenceText(presence))
            TextButton(onClick = { edit = EditContact.RENAME }, enabled = !busy) { Text(tr("Переименовать")) }
            ActionButton(tr("Написать"), enabled = !busy) { actions.startChat(contact) }
            val computers = rememberComputers(contact)
            computers.forEach { computer ->
                FilledTonalButton({ (context.applicationContext as org.omni.android.OmniApplication).calls.control(contact, computer.id) },
                    Modifier.fillMaxWidth().heightIn(min = 50.dp), enabled = computer.online) {
                    Icon(painterResource(org.omni.android.R.drawable.ic_computer), null, Modifier.size(20.dp))
                    Text(controlLabel(computer, computers), Modifier.padding(start = 10.dp))
                }
                if (!computer.online) Hint(tr("Компьютер «{0}» не в сети", if (computers.size > 1) computer.name else contact.name))
            }
            Surface(shape = RoundedCornerShape(18.dp)) {
                Column(Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Hint("Omni-ID")
                    val id = card.omniId
                    if (id == null) Hint(tr("Пока недоступен")) else {
                        Text(id, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium)
                        TextButton(onClick = { copy(context, "Omni-ID", id, sensitive = false) }) { Text(tr("Копировать ID")) }
                    }
                    HorizontalDivider()
                    Text(when (card.trust) {
                        "verified" -> tr("Ключи сверены")
                        "identity_changed" -> tr("Ключ изменился. Сверьте его заново.")
                        "reverify_needed" -> tr("Нужно заново сверить ключи")
                        else -> tr("Ключи не сверены")
                    }, color = if (card.trust == "identity_changed") colors.error else colors.onSurface)
                    TextButton(onClick = { verifying = !verifying }) {
                        Text(if (verifying) tr("Скрыть") else tr("Сверить ключи вручную"))
                    }
                    if (verifying) {
                        Hint(tr("Обменяйтесь данными лично или по другому каналу, которому доверяете."))
                        TextButton(enabled = !busy, onClick = {
                            actions.myVerification { copy(context, tr("Сверка ключей"), it, sensitive = true) }
                        }) { Text(tr("Копировать мои данные")) }
                        if (card.number == null || card.fingerprint == null) {
                            Hint(tr("Сверка станет доступна после подключения."))
                        } else {
                            Hint(tr("Код собеседника"))
                            Text(card.number, fontFamily = FontFamily.Monospace)
                            Hint(tr("Отпечаток ключа"))
                            Text(card.fingerprint, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                            var data by remember { mutableStateOf("") }
                            OutlinedTextField(data, { if (it.length <= 65536) data = it },
                                label = { Text(tr("Данные собеседника")) }, maxLines = 3, modifier = Modifier.fillMaxWidth())
                            Button(onClick = { actions.verify(data) }, enabled = !busy && data.isNotBlank()) {
                                Text(tr("Сверить и подтвердить"))
                            }
                        }
                    }
                }
            }
            TextButton(onClick = { edit = EditContact.BLOCK }, enabled = !busy) {
                Text(tr("Заблокировать"), color = colors.error)
            }
            TextButton(onClick = { edit = EditContact.REMOVE }, enabled = !busy) {
                Text(tr("Удалить контакт"), color = colors.error)
            }
        }
    }
    edit?.let { mode ->
        val rename = mode == EditContact.RENAME
        val block = mode == EditContact.BLOCK
        var name by remember { mutableStateOf(contact.name) }
        val label = if (rename) tr("Переименовать") else if (block) tr("Заблокировать") else tr("Удалить контакт")
        AlertDialog(onDismissRequest = { edit = null }, title = { Text("$label?") },
            text = {
                if (rename) OutlinedTextField(name, { name = it }, singleLine = true, label = { Text(tr("Имя у вас")) })
                else Text(if (block) tr("Контакт исчезнет из списка и не сможет писать вам лично или звонить. Блокировка не действует в группах.")
                    else tr("Контакт и вся переписка удалятся с ваших устройств. Чтобы снова писать друг другу, придётся заново добавить контакт."))
            },
            confirmButton = {
                TextButton(enabled = !busy && (!rename || name.isNotBlank()), onClick = {
                    edit = null
                    if (rename) actions.rename(name) else actions.removeContact(block)
                }) { Text(if (rename) tr("Сохранить") else label, color = if (rename) colors.primary else colors.error) }
            },
            dismissButton = { TextButton(onClick = { edit = null }) { Text(tr("Отмена")) } })
    }
}
