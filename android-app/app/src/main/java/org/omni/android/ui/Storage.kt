package org.omni.android.ui

import android.text.format.Formatter
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.time.ZonedDateTime
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import org.omni.android.core.*

/** The question asked before something is deleted. */
internal sealed interface Cleanup {
    data class History(val key: String, val name: String) : Cleanup
    data class Files(val key: String, val name: String) : Cleanup
    data class File(val file: KeptFile) : Cleanup
    /** The room files may take: [harmless] deletes nothing and is just taken. */
    data class Room(val term: Term, val harmless: Boolean) : Cleanup
    /** [was], [becomes]: the terms in force before and after, in days (0: always). */
    data class Keep(val term: Term, val name: String?, val was: Int, val becomes: Int) : Cleanup
}

/** «Память»: what takes room on the phone, how long it is kept, and the chats one by one. */
@Composable
internal fun StorageScreen(core: OmniCore, chats: List<Chat>, back: () -> Unit) {
    var storage by remember { mutableStateOf<Storage?>(null) }
    var failed by remember { mutableStateOf<String?>(null) }
    var round by remember { mutableIntStateOf(0) }
    var asked by remember { mutableStateOf<Cleanup?>(null) }
    var choosing by remember { mutableStateOf<Keeping?>(null) }
    var limiting by remember { mutableStateOf(false) }
    androidx.activity.compose.BackHandler(onBack = back)
    LaunchedEffect(round) {
        try {
            storage = core.storage()
            failed = null
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            failed = e.message
        }
    }
    asked?.let { CleanupDialog(core, it) { done -> asked = null; if (done) round++ } }
    choosing?.let { keeping ->
        TermDialog(keeping, close = { choosing = null }) { days ->
            choosing = null
            val every = storage?.historyDays ?: 0
            asked = Cleanup.Keep(keeping.term.copy(days = days), keeping.name, keeping.now ?: every, days ?: every)
        }
    }
    if (limiting) RoomDialog(storage?.maxFiles ?: 0, close = { limiting = false }) { was, chosen ->
        limiting = false
        asked = Cleanup.Room(Term("room", null, maxBytes = chosen), harmless = chosen == 0L || was != 0L && chosen > was)
    }
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Память"), back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp)) {
            failed?.let { Hint(it) }
            val shown = storage ?: return@Column
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                    Amount(tr("Фото и видео"), size(shown.chats.sumOf { it.media }))
                    Amount(tr("Файлы"), size(shown.chats.sumOf { it.files }))
                    Amount(tr("Голосовые"), size(shown.chats.sumOf { it.voice }))
                    Amount(tr("Сообщения"), size(shown.text))
                    Amount(tr("Служебные данные"), size(shown.service), tr("Ключи, история звонков, сообщения в доставке."))
                    shown.free?.let { Amount(tr("Свободно на телефоне"), size(it)) }
                    if (shown.low) Hint(tr("Мало места. Новые фото и видео — по нажатию."), Modifier.padding(horizontal = 18.dp, vertical = 6.dp))
                }
            }
            val names = remember(chats) { chats.associate { it.dialogKey to it.name } }
            if (shown.largest.isNotEmpty()) {
                Title(tr("Самые большие файлы"))
                Surface(shape = RoundedCornerShape(20.dp)) {
                    Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                        shown.largest.forEach { file ->
                            val date = java.text.DateFormat.getDateInstance(java.text.DateFormat.SHORT).format(java.util.Date(file.at))
                            Amount(file.name, size(file.size), (names[file.chat] ?: tr("Чат без имени")) + " · " + date) { asked = Cleanup.File(file) }
                        }
                    }
                }
            }
            Title(tr("Место для файлов"))
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                    Amount(tr("Занимать не больше"), roomName(shown.maxFiles), tr("Сверх этого удаляются старые полученные файлы.")) {
                        limiting = true
                    }
                    Row(Modifier.fillMaxWidth().toggleable(shown.freesRoom, role = Role.Switch) {
                        asked = Cleanup.Room(Term("low_disk", null, on = it), harmless = !it)
                    }.heightIn(min = 48.dp).padding(horizontal = 18.dp, vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                        Column(Modifier.weight(1f)) {
                            Text(tr("Освобождать место, когда его мало"))
                            Hint(tr("Удалять старые полученные файлы, если диск заполняется."))
                        }
                        Switch(shown.freesRoom, null, Modifier.padding(start = 12.dp))
                    }
                }
            }
            Title(tr("Срок хранения"))
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                    Amount(tr("Сообщения"), termName(shown.historyDays), tr("У чата может быть свой срок — в списке ниже.")) {
                        choosing = Keeping(Term("history", null), null, shown.historyDays, false)
                    }
                    Amount(tr("Файлы"), termName(shown.filesDays), tr("Полученные и крупные отправленные. Закреплённые останутся.")) {
                        choosing = Keeping(Term("files", null), null, shown.filesDays, false)
                    }
                }
            }
            Title(tr("Чаты"))
            val rows = remember(shown) { shown.chats.filter { it.lines > 0 || it.total > 0 }.sortedByDescending { it.total } }
            if (rows.isEmpty()) Hint(tr("Переписки пока нет."), Modifier.padding(start = 6.dp))
            else Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
                    rows.forEach { row ->
                        val name = names[row.key] ?: tr("Чат без имени")
                        ChatRoom(row, name, ask = { asked = it }) {
                            choosing = Keeping(Term("chat", null, row.key), name, row.days, true)
                        }
                    }
                }
            }
            Spacer(Modifier.height(16.dp))
        }
    }
}

/** A term being chosen: [now] is null when the chat goes as every chat does. */
private data class Keeping(val term: Term, val name: String?, val now: Int?, val ownable: Boolean)

@Composable
private fun Title(text: String) = Text(text, Modifier.padding(start = 6.dp, top = 10.dp),
    style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)

@Composable
private fun Amount(name: String, value: String, hint: String? = null, onClick: (() -> Unit)? = null) {
    Row(Modifier.fillMaxWidth().then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
        .heightIn(min = 48.dp).padding(horizontal = 18.dp, vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(name)
            hint?.let { Hint(it) }
        }
        Text(value, Modifier.padding(start = 12.dp),
            color = if (onClick != null) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun ChatRoom(row: ChatStorage, name: String, ask: (Cleanup) -> Unit, term: () -> Unit) {
    var open by remember { mutableStateOf(false) }
    Row(Modifier.fillMaxWidth().clickable { open = true }.padding(start = 18.dp, end = 6.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(name, maxLines = 1, overflow = TextOverflow.Ellipsis)
            val parts = buildList {
                add(tr("сообщений: {0}", row.lines))
                if (row.media > 0) add(tr("фото и видео {0}", size(row.media)))
                if (row.voice > 0) add(tr("голосовые {0}", size(row.voice)))
                if (row.files > 0) add(tr("файлы {0}", size(row.files)))
                row.days?.let { days -> add(tr("хранить: {0}", if (days == 0) tr("всегда") else termAsked(days))) }
            }
            Hint(parts.joinToString(" · "))
        }
        Text(size(row.total), Modifier.padding(start = 8.dp), color = MaterialTheme.colorScheme.onSurfaceVariant)
        Box {
            IconButton({ open = true }) { Icon(Icons.Default.MoreVert, tr("Очистить: {0}", name)) }
            DropdownMenu(open, { open = false }) {
                if (row.attachments > 0) DropdownMenuItem({ Text(tr("Удалить файлы…")) }, { open = false; ask(Cleanup.Files(row.key, name)) })
                DropdownMenuItem({ Text(tr("Очистить историю…")) }, { open = false; ask(Cleanup.History(row.key, name)) })
                DropdownMenuItem({ Text(tr("Хранить сообщения")) }, { open = false; term() })
            }
        }
    }
}

private val Terms = listOf(0, 30, 90, 180, 365)

private fun termName(days: Int) = when (days) {
    0 -> tr("Всегда")
    30 -> tr("Месяц")
    90 -> tr("3 месяца")
    180 -> tr("6 месяцев")
    365 -> tr("Год")
    else -> tr("дней: {0}", days)
}

private fun termAsked(days: Int) = when (days) {
    30 -> tr("месяц")
    365 -> tr("год")
    else -> termName(days)
}

@Composable
private fun TermDialog(keeping: Keeping, close: () -> Unit, choose: (Int?) -> Unit) {
    val options = if (keeping.ownable) listOf(null) + Terms else Terms
    AlertDialog(onDismissRequest = close, title = { Text(if (keeping.term.what == "files") tr("Хранить файлы") else tr("Хранить сообщения")) },
        text = {
            Column(Modifier.selectableGroup().verticalScroll(rememberScrollState())) {
                options.forEach { days ->
                    Choice(days?.let(::termName) ?: tr("Как у всех"), days == keeping.now) {
                        if (days == keeping.now) close() else choose(days)
                    }
                }
            }
        }, confirmButton = { TextButton(close) { Text(tr("Отмена")) } })
}

/** How much files may take, in bytes; 0: any. */
private val RoomLimits = listOf(0L, 5L shl 30, 20L shl 30, 50L shl 30)

@Composable
private fun roomName(bytes: Long) = if (bytes == 0L) tr("Без ограничения") else tr("{0} ГБ", bytes shr 30)

/** [choose] is told the limit in force and the new one. */
@Composable
private fun RoomDialog(now: Long, close: () -> Unit, choose: (Long, Long) -> Unit) {
    AlertDialog(onDismissRequest = close, title = { Text(tr("Занимать не больше")) }, text = {
        Column(Modifier.selectableGroup().verticalScroll(rememberScrollState())) {
            RoomLimits.forEach { limit -> Choice(roomName(limit), limit == now) { if (limit == now) close() else choose(now, limit) } }
        }
    }, confirmButton = { TextButton(close) { Text(tr("Отмена")) } })
}

@Composable
private fun Choice(text: String, selected: Boolean, onClick: () -> Unit) {
    Row(Modifier.fillMaxWidth().selectable(selected, role = Role.RadioButton, onClick = onClick).heightIn(min = 46.dp),
        verticalAlignment = Alignment.CenterVertically) {
        RadioButton(selected, null)
        Text(text, Modifier.padding(start = 12.dp))
    }
}

/** Says what goes before it goes; [close] is told whether anything changed. */
@Composable
internal fun CleanupDialog(core: OmniCore, ask: Cleanup, close: (Boolean) -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var option by remember(ask) { mutableIntStateOf(0) }
    var both by remember(ask) { mutableStateOf(false) }
    var busy by remember(ask) { mutableStateOf(false) }
    var told by remember(ask) { mutableStateOf<String?>(null) }
    var ready by remember(ask) { mutableStateOf(false) }
    // Months above zero, megabytes below.
    val options = when (ask) {
        is Cleanup.History -> listOf(tr("Всю историю") to 0, tr("Старше месяца") to 1, tr("Старше 3 месяцев") to 3, tr("Старше года") to 12)
        is Cleanup.Files -> listOf(tr("Все файлы") to 0, tr("Старше месяца") to 1, tr("Старше 6 месяцев") to 6,
            tr("Крупнее 10 МБ") to -10, tr("Крупнее 100 МБ") to -100)
        is Cleanup.Keep, is Cleanup.File, is Cleanup.Room -> emptyList()
    }
    fun before() = option.takeIf { it > 0 }?.let { ZonedDateTime.now().minusMonths(it.toLong()).toInstant().toEpochMilli() }
    fun atLeast() = option.takeIf { it < 0 }?.let { -it * 1024L * 1024 }
    fun act() {
        busy = true
        scope.launch {
            try {
                when (ask) {
                    is Cleanup.History -> core.clearHistory(ask.key, before(), both)
                    is Cleanup.Files -> core.deleteChatFiles(ask.key, before(), atLeast())
                    is Cleanup.File -> core.deleteChatFiles(ask.file.chat, null, null, ask.file.message)
                    is Cleanup.Keep -> core.keepFor(ask.term)
                    is Cleanup.Room -> core.keepFor(ask.term)
                }
                close(true)
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                told = e.message.orEmpty()
                busy = false
            }
        }
    }
    // A longer term deletes nothing: it is just taken.
    val harmless = ask is Cleanup.Keep && (ask.becomes == 0 || ask.was != 0 && ask.becomes >= ask.was) ||
        ask is Cleanup.Room && ask.harmless
    LaunchedEffect(ask, option) {
        if (harmless) return@LaunchedEffect act()
        ready = false
        try {
            when (ask) {
                is Cleanup.History -> {
                    val files = core.chatFiles(ask.key, before(), null)
                    told = if (files.files == 0L) null else describe(context, files)
                    ready = true
                }
                is Cleanup.Files -> {
                    val files = core.chatFiles(ask.key, before(), atLeast())
                    told = if (files.files == 0L) tr("Таких файлов здесь нет.") else describe(context, files)
                    ready = files.files > 0
                }
                is Cleanup.File -> {
                    val file = core.chatFiles(ask.file.chat, null, null, ask.file.message)
                    told = when {
                        file.files == 0L -> tr("Файла здесь уже нет.")
                        file.again > 0 -> tr("Сообщение останется. Скачать снова можно, пока файл есть у отправителя.")
                        file.lost > 0 -> tr("Сообщение останется. Вернуть файл не получится.")
                        else -> tr("Сообщение останется, и ваш исходный файл тоже.")
                    }
                    ready = file.files > 0
                }
                is Cleanup.Room -> {
                    val files = core.termTakes(ask.term).second
                    told = if (files.files == 0L) tr("Сейчас удалять нечего.") else describe(context, files)
                    ready = true
                }
                is Cleanup.Keep -> {
                    val (lines, files) = core.termTakes(ask.term)
                    told = listOfNotNull(tr("Сейчас удалится сообщений: {0}.", lines).takeIf { lines > 0 },
                        describe(context, files).takeIf { files.files > 0 }).joinToString("\n").ifEmpty { tr("Сейчас удалять нечего.") }
                    ready = true
                }
            }
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            told = e.message.orEmpty()
        }
    }
    if (harmless && told == null) return
    val keepsFiles = ask is Cleanup.Keep && ask.term.what == "files"
    AlertDialog(
        onDismissRequest = { if (!busy) close(false) },
        title = {
            Text(when (ask) {
                is Cleanup.History -> tr("Очистить историю: {0}?", ask.name)
                is Cleanup.Files -> tr("Удалить файлы: {0}?", ask.name)
                is Cleanup.File -> tr("Удалить файл?")
                is Cleanup.Room -> if (ask.term.what == "room") tr("Занимать не больше {0}?", roomName(ask.term.maxBytes))
                    else tr("Освобождать место автоматически?")
                is Cleanup.Keep -> when {
                    keepsFiles -> tr("Хранить файлы {0}?", termAsked(ask.becomes))
                    ask.name == null -> tr("Хранить сообщения {0}?", termAsked(ask.becomes))
                    else -> tr("{0}: хранить сообщения {1}?", ask.name, termAsked(ask.becomes))
                }
            })
        },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), Arrangement.spacedBy(10.dp)) {
                if (options.isNotEmpty()) Column(Modifier.selectableGroup()) {
                    options.forEach { (name, value) -> Choice(name, option == value) { if (!busy) option = value } }
                }
                when (ask) {
                    is Cleanup.File -> Text(ask.file.name)
                    is Cleanup.Room -> {
                        Text(if (ask.term.what == "room") tr("Когда файлы займут больше, самые старые полученные удалятся сами.")
                            else tr("Когда места станет мало, самые старые полученные файлы удалятся сами."))
                        Text(tr("Сообщения, голосовые, закреплённое и отправленное вами останутся."))
                    }
                    is Cleanup.History -> Text(if (both) tr("Сообщения и файлы удалятся со всех ваших устройств.")
                        else if (ask.key.startsWith(GROUP_PREFIX))
                        tr("Сообщения и файлы удалятся с этого устройства. У участников и на других ваших устройствах они останутся.")
                        else tr("Сообщения и файлы удалятся с этого устройства. На других ваших устройствах они останутся."))
                    is Cleanup.Files -> Hint(tr("Сообщения останутся. Файлы, которые вы сохранили в свои папки, не удаляются."))
                    is Cleanup.Keep -> Text(if (keepsFiles)
                        tr("Более старые будут сами удаляться с этого устройства. Сообщения останутся. Крупные отправленные удалятся, только если они доставлены, а оригинала уже нет.")
                        else tr("Более старые будут сами удаляться с этого устройства, вместе с файлами."))
                }
                told?.let { Text(it) }
                if (ask is Cleanup.History && !ask.key.startsWith(GROUP_PREFIX)) {
                    Row(Modifier.fillMaxWidth().toggleable(both, role = Role.Checkbox) { both = it }.heightIn(min = 46.dp),
                        verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(both, null)
                        Text(tr("Попросить «{0}» тоже очистить у себя", ask.name), Modifier.padding(start = 12.dp))
                    }
                    if (both) Hint(tr("Проверить, удалил ли собеседник историю, нельзя."))
                }
            }
        },
        confirmButton = {
            TextButton(::act, enabled = ready && !busy) {
                Text(when (ask) {
                    is Cleanup.History -> tr("Очистить")
                    is Cleanup.Files -> tr("Удалить файлы")
                    is Cleanup.File -> tr("Удалить")
                    is Cleanup.Keep, is Cleanup.Room -> tr("Включить")
                }, color = if (ready && !busy) MaterialTheme.colorScheme.error else LocalContentColor.current)
            }
        },
        dismissButton = { TextButton({ close(false) }, enabled = !busy) { Text(tr("Отмена")) } },
    )
}

/** What goes, what can be had again, what the person has anyway, and what is lost. */
private fun describe(context: android.content.Context, gone: FilesGone): String = buildString {
    append(tr("Удалится файлов: {0} ({1}).", gone.files, Formatter.formatShortFileSize(context, gone.bytes)))
    if (gone.again > 0) append("\n" + tr("Скачать снова можно: {0} — пока файлы есть у отправителя.", gone.again))
    val kept = gone.files - gone.again - gone.lost
    if (kept > 0) append("\n" + tr("Останутся в ваших папках: {0}.", kept))
    if (gone.lost == gone.files) append(" " + tr("Вернуть их не получится."))
    else if (gone.lost > 0) append("\n" + tr("Вернуть не получится: {0} ({1}).", gone.lost, Formatter.formatShortFileSize(context, gone.lostBytes)))
}

@Composable
private fun size(bytes: Long): String = Formatter.formatShortFileSize(LocalContext.current, bytes)
