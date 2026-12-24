package org.omni.android.ui

import org.omni.android.core.tr
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import android.net.Uri
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import org.omni.android.R

@Composable
private fun CenteredForm(content: @Composable ColumnScope.() -> Unit) {
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
        Column(
            Modifier.widthIn(max = 460.dp).fillMaxSize().verticalScroll(rememberScrollState())
                .padding(horizontal = 24.dp, vertical = 28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
            content = content,
        )
    }
}

@Composable
internal fun Welcome(busy: Boolean, create: (String) -> Unit, restore: (String, String) -> Unit, pickBackup: (Uri) -> Unit) {
    val backup = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) pickBackup(uri)
    }
    var restoring by remember { mutableStateOf(false) }
    var phrase by remember { mutableStateOf("") }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) phrase = ""
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    fun changeMode() {
        phrase = ""
        restoring = !restoring
    }
    BackHandler(enabled = restoring) { if (!busy) changeMode() }
    var name by rememberSaveable { mutableStateOf("") }
    val focus = LocalFocusManager.current
    val trimmed = name.trim()
    val tooLong = trimmed.codePointCount(0, trimmed.length) > 64
    val words = remember(phrase) { phrase.split(Regex("\\s+")).count { it.isNotEmpty() } }
    val valid = !tooLong && trimmed.isNotEmpty() && (!restoring || words == 24)
    fun submit() {
        if (valid && !busy) {
            focus.clearFocus()
            if (restoring) restore(trimmed, phrase) else create(trimmed)
        }
    }

    CenteredForm {
        Image(
            painterResource(R.drawable.omni_mark), contentDescription = null,
            modifier = Modifier.size(100.dp).background(Color(0xFF101623), RoundedCornerShape(28.dp)),
        )
        Spacer(Modifier.height(14.dp))
        Text("Omni", fontWeight = FontWeight.Bold, fontSize = 38.sp, letterSpacing = (-1).sp)
        Spacer(Modifier.height(6.dp))
        Text(if (restoring) tr("Вход по фразе восстановления") else tr("Личная переписка без номера телефона"), color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center)
        Spacer(Modifier.height(40.dp))
        OutlinedTextField(
            value = name, onValueChange = { name = it }, singleLine = true, enabled = !busy,
            label = { Text(tr("Ваше имя")) }, isError = tooLong, modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(16.dp),
            keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Words, imeAction = ImeAction.Done),
            keyboardActions = KeyboardActions(onDone = { submit() }),
        )
        Text(
            if (tooLong) tr("До 64 символов") else tr("Это имя увидят ваши контакты."),
            Modifier.fillMaxWidth().padding(start = 4.dp, top = 8.dp),
            style = MaterialTheme.typography.bodyMedium,
            color = if (tooLong) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.height(28.dp))
        if (restoring) {
            Hint(tr("Введите 24 слова через пробел. Фраза восстанавливает ваш Omni-ID. Она не переносит переписку и контакты."))
            Spacer(Modifier.height(12.dp))
            PhraseField(phrase, { phrase = it }, busy, ::submit)
            Spacer(Modifier.height(12.dp))
        }
        ActionButton(if (restoring) tr("Войти") else tr("Создать профиль"), enabled = valid, busy = busy, onClick = ::submit)
        TextButton(enabled = !busy, onClick = ::changeMode) {
            Text(if (restoring) tr("Создать новый профиль") else tr("У меня есть фраза восстановления"))
        }
        if (!restoring) TextButton(enabled = !busy, onClick = { backup.launch(arrayOf("*/*")) }) {
            Text(tr("Восстановить из резервной копии"))
        }
    }
}

@Composable
internal fun StartupError(message: String, retry: () -> Unit) {
    CenteredForm {
        Text(tr("Не удалось открыть Omni"), style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
        Spacer(Modifier.height(12.dp))
        Hint(message)
        Spacer(Modifier.height(24.dp))
        ActionButton(tr("Повторить"), onClick = retry)
    }
}

@Composable
internal fun Recovery(phrase: String, busy: Boolean, finish: () -> Unit, cancel: () -> Unit) {
    BackHandler { if (!busy) cancel() }
    // Never save the phrase or its disclosure state in the activity bundle.
    var visible by remember { mutableStateOf(false) }
    var confirmed by remember { mutableStateOf(false) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) visible = false
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    CenteredForm {
        Text(tr("Фраза восстановления"), Modifier.fillMaxWidth(), style = MaterialTheme.typography.headlineSmall,
            fontWeight = FontWeight.SemiBold)
        Spacer(Modifier.height(12.dp))
        Text(tr("Запишите 24 слова по порядку и никому их не передавайте. Профиль появится после подтверждения. Если вернуться назад, эта фраза будет сброшена."))
        Spacer(Modifier.height(24.dp))
        if (!visible) {
            ActionButton(tr("Показать фразу")) { visible = true }
        } else {
            PhraseWords(phrase)
            TextButton(onClick = { visible = false }) { Text(tr("Скрыть фразу")) }
            Row(
                Modifier.fillMaxWidth().toggleable(confirmed, role = Role.Checkbox) { confirmed = it }
                    .heightIn(min = 52.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Checkbox(confirmed, onCheckedChange = null)
                Spacer(Modifier.width(12.dp))
                Text(tr("Фраза записана"))
            }
            Spacer(Modifier.height(12.dp))
            ActionButton(tr("Создать и открыть чаты"), enabled = confirmed && !busy, busy = busy, onClick = finish)
        }
    }
}

@Composable
private fun PhraseField(phrase: String, change: (String) -> Unit, busy: Boolean, submit: () -> Unit) {
    val words = remember(phrase) { phrase.split(Regex("\\s+")).count { it.isNotEmpty() } }
    OutlinedTextField(
        value = phrase, onValueChange = { if (it.length <= 1024) change(it) },
        modifier = Modifier.fillMaxWidth(), enabled = !busy,
        label = { Text(tr("Фраза восстановления")) },
        supportingText = { Text(tr("Слов: {0} из 24", words)) },
        keyboardOptions = KeyboardOptions(
            keyboardType = KeyboardType.Password, autoCorrectEnabled = false, imeAction = ImeAction.Done,
        ),
        keyboardActions = KeyboardActions(onDone = { submit() }),
        visualTransformation = PasswordVisualTransformation(), singleLine = true,
        shape = RoundedCornerShape(16.dp),
    )
}

/** A phrase typed here is dropped when the app leaves the screen. */
@Composable
private fun rememberPhrase(): MutableState<String> {
    val phrase = remember { mutableStateOf("") }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) phrase.value = ""
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    return phrase
}

private fun wordCount(phrase: String) = phrase.split(Regex("\\s+")).count { it.isNotEmpty() }

/** The profile is on this phone but signed out: its phrase signs it in again. */
@Composable
internal fun Unlock(name: String, busy: Boolean, unlock: (String) -> Unit, delete: () -> Unit) {
    var phrase by rememberPhrase()
    val focus = LocalFocusManager.current
    fun submit() {
        if (wordCount(phrase) == 24 && !busy) {
            focus.clearFocus()
            unlock(phrase)
        }
    }
    CenteredForm {
        Avatar(name.ifBlank { "?" }, null, 88.dp)
        Spacer(Modifier.height(14.dp))
        Text(name, style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.SemiBold)
        Spacer(Modifier.height(6.dp))
        Text(tr("Вы вышли из профиля. Чтобы войти, введите фразу восстановления."),
            color = MaterialTheme.colorScheme.onSurfaceVariant, textAlign = TextAlign.Center)
        Spacer(Modifier.height(28.dp))
        PhraseField(phrase, { phrase = it }, busy, ::submit)
        Spacer(Modifier.height(12.dp))
        ActionButton(tr("Войти"), enabled = wordCount(phrase) == 24, busy = busy, onClick = ::submit)
        TextButton(enabled = !busy, onClick = delete) {
            Text(tr("Удалить профиль с телефона"), color = MaterialTheme.colorScheme.error)
        }
    }
}

/** A picked backup file opens with the phrase of its account. */
@Composable
internal fun BackupRestore(busy: Boolean, restore: (String) -> Unit, cancel: () -> Unit) {
    BackHandler { if (!busy) cancel() }
    var phrase by rememberPhrase()
    val focus = LocalFocusManager.current
    fun submit() {
        if (wordCount(phrase) == 24 && !busy) {
            focus.clearFocus()
            restore(phrase)
        }
    }
    CenteredForm {
        Text(tr("Резервная копия"), Modifier.fillMaxWidth(), style = MaterialTheme.typography.headlineSmall,
            fontWeight = FontWeight.SemiBold)
        Spacer(Modifier.height(12.dp))
        Text(tr("Файл выбран. Введите фразу восстановления его профиля: вернутся переписка, контакты и файлы."))
        Spacer(Modifier.height(24.dp))
        PhraseField(phrase, { phrase = it }, busy, ::submit)
        Spacer(Modifier.height(12.dp))
        ActionButton(tr("Восстановить"), enabled = wordCount(phrase) == 24, busy = busy, onClick = ::submit)
        TextButton(enabled = !busy, onClick = cancel) { Text(tr("Отмена")) }
    }
}

/** The 24 words, numbered, two to a row. */
@Composable
internal fun PhraseWords(phrase: String) {
    val words = remember(phrase) { phrase.trim().split(Regex("\\s+")) }
    Column(
        Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surface, RoundedCornerShape(20.dp))
            .padding(14.dp),
        verticalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        words.chunked(2).forEachIndexed { row, pair ->
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                pair.forEachIndexed { col, word ->
                    Row(Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            (row * 2 + col + 1).toString(), Modifier.width(26.dp),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            style = MaterialTheme.typography.labelMedium,
                        )
                        Text(word, fontWeight = FontWeight.Medium)
                    }
                }
            }
        }
    }
}
