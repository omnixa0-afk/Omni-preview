package org.omni.android.ui

import org.omni.android.core.tr
import android.content.ClipboardManager
import android.content.Intent
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import android.graphics.BitmapFactory
import androidx.compose.foundation.Image
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import org.omni.android.core.FoundPerson

@Composable
internal fun InviteScreen(state: UiState, actions: UiActions, close: (accepted: Boolean) -> Unit) {
    val context = LocalContext.current
    var token by remember { mutableStateOf("") }
    var pasteError by remember { mutableStateOf(false) }
    val code = remember(token) { token.filterNot(Char::isWhitespace) }
    val invalid = code.isNotEmpty() && (!code.startsWith("om4:") || code.length > 65_536)
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Добавить контакт"), onBack = { close(false) })
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 18.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            val internet by (context.applicationContext as org.omni.android.OmniApplication).internet.collectAsState()
            Hint(if (internet) tr("Откройте Omni на обоих устройствах.")
                else tr("Подключитесь к одной сети Wi-Fi или включите «Связь через интернет» в настройках перед созданием кода."))
            Text(tr("Получили приглашение?"), style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
            OutlinedTextField(
                value = token, onValueChange = { token = it; pasteError = false }, enabled = !state.busy,
                label = { Text(tr("Код приглашения")) }, placeholder = { Text("om4:…") },
                minLines = 2, maxLines = 4, isError = invalid,
                shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth(),
                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            )
            TextButton(enabled = !state.busy, onClick = {
                // Only plain text on an explicit tap. Never resolve a clipboard URI.
                val clip = context.getSystemService(ClipboardManager::class.java).primaryClip
                val text = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text
                val candidate = text?.takeIf { it.length <= 65_536 }?.toString()?.filterNot(Char::isWhitespace)
                if (candidate != null && candidate.startsWith("om4:") && candidate.length > 4) {
                    token = candidate
                    pasteError = false
                } else {
                    pasteError = true
                }
            }) { Text(tr("Вставить код")) }
            if (pasteError) Text(tr("В буфере обмена нет приглашения Omni."), color = MaterialTheme.colorScheme.error)
            else if (invalid) Text(tr("Проверьте код приглашения. Он начинается с om4:"), color = MaterialTheme.colorScheme.error)
            ActionButton(tr("Принять приглашение"), enabled = code.length > 4 && !invalid && !state.busy) {
                actions.acceptInvite(code) { close(true) }
            }
            Text(tr("Знаете Omni-ID или имя?"), style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
            var query by remember { mutableStateOf("") }
            var name by remember { mutableStateOf("") }
            DisposableEffect(Unit) { onDispose { actions.clearSearch() } }
            val trimmed = query.trim()
            val hex = trimmed.lowercase().removePrefix("omni:")
            val isId = Regex("[0-9a-f]{40}").matches(hex)
            OutlinedTextField(
                value = query, onValueChange = { query = it.take(128) },
                enabled = !state.busy && internet,
                label = { Text(tr("Omni-ID или имя")) }, placeholder = { Text(tr("omni:… или имя и фамилия")) }, singleLine = true,
                shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth(),
                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            )
            if (isId) OutlinedTextField(
                value = name, onValueChange = { name = it.take(64) }, enabled = !state.busy && internet,
                label = { Text(tr("Имя в контактах")) }, supportingText = { Text(tr("Необязательно: иначе — имя из его профиля.")) },
                singleLine = true, shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth(),
            )
            if (!internet) Hint(tr("Поиск работает со включённой «Связью через интернет»."))
            if (isId) ActionButton(if (state.busy) tr("Ищем…") else tr("Найти и добавить"), enabled = internet && !state.busy) {
                actions.findByOmniId("omni:$hex", name.trim()) { close(true) }
            } else ActionButton(if (state.busy) tr("Ищем…") else tr("Найти"),
                enabled = internet && trimmed.codePointCount(0, trimmed.length) >= 2 && !state.busy) {
                actions.searchByName(trimmed)
            }
            state.search?.takeIf { it.query == trimmed }?.let { search ->
                Hint(when (search.status) {
                    "found" -> if (search.people.size == 1) tr("Нашёлся один человек. Убедитесь по фото и началу Omni-ID, что это он.")
                        else tr("Нашлось: {0}. Узнайте нужного по фото и началу Omni-ID.", search.people.size)
                    "nobody" -> tr("Под этим именем никого нет. Имя ищется точно, как человек записал его у себя, и только у тех, кто включил поиск по имени.")
                    "unreachable" -> tr("Не удалось спросить сеть: ни один курьер не ответил. Попробуйте чуть позже.")
                    "too_short" -> tr("Введите хотя бы две буквы.")
                    else -> ""
                })
                search.people.forEach { person -> FoundRow(person, state.busy) { actions.addFound(person) } }
            }
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            Text(tr("Пригласить друга"), style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
            val invite = state.invite
            if (invite == null) {
                Hint(tr("Создайте код и передайте его лично тому, кого хотите добавить."))
                OutlinedButton(
                    onClick = actions::generateInvite, enabled = !state.busy,
                    shape = RoundedCornerShape(16.dp), modifier = Modifier.fillMaxWidth().heightIn(min = 54.dp),
                ) { Text(tr("Создать приглашение")) }
            } else {
                Surface(shape = RoundedCornerShape(16.dp)) {
                    Column(Modifier.fillMaxWidth().padding(14.dp)) {
                        Text(invite, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodyMedium,
                            maxLines = 3, overflow = TextOverflow.Ellipsis)
                        TextButton(
                            onClick = { copy(context, tr("Приглашение Omni"), invite, sensitive = true) },
                            modifier = Modifier.align(Alignment.End),
                        ) { Text(tr("Копировать код")) }
                    }
                }
                ActionButton(tr("Поделиться приглашением")) {
                    val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, invite)
                    context.startActivity(Intent.createChooser(send, null))
                }
                Hint(tr("Код для одного человека. Когда друг введёт его, он сразу появится в контактах."))
                val delivery by (context.applicationContext as org.omni.android.OmniApplication).enabled.collectAsState()
                if (!delivery) Hint(tr("Не закрывайте Omni, пока друг не введёт код: фоновая доставка выключена."))
                TextButton(onClick = { close(true) }) { Text(tr("Перейти к контактам")) }
            }
            if (state.busy) LinearProgressIndicator(Modifier.fillMaxWidth())
        }
    }
}

@Composable
private fun FoundRow(person: FoundPerson, busy: Boolean, add: () -> Unit) {
    val photo = remember(person.omniId) {
        person.photo?.let { bytes -> BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap() }
    }
    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        if (photo != null) Image(photo, null, Modifier.size(44.dp).clip(CircleShape), contentScale = ContentScale.Crop)
        else Avatar(person.name, null, 44.dp)
        Column(Modifier.weight(1f).padding(horizontal = 12.dp)) {
            Text(person.name, fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis)
            val hex = person.omniId.removePrefix("omni:")
            Text(if (hex.length >= 12) "omni:${hex.take(6)}…${hex.takeLast(4)}" else person.omniId,
                fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        when {
            person.isSelf -> Text(tr("Это вы"), style = MaterialTheme.typography.bodySmall)
            person.isContact -> Text(tr("В контактах"), style = MaterialTheme.typography.bodySmall)
            else -> TextButton(enabled = !busy, onClick = add) { Text(tr("Добавить")) }
        }
    }
}
