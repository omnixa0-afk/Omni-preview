package org.omni.android.ui

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.PersistableBundle
import android.widget.Toast
import android.content.Intent
import android.provider.Settings as AndroidSettings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import android.net.Uri
import androidx.compose.foundation.clickable
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Search
import androidx.compose.ui.draw.clip
import org.omni.android.OmniApplication
import org.omni.android.R
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.omni.android.core.Profile
import org.omni.android.NotificationSounds
import org.omni.android.core.Leaving
import org.omni.android.core.Findable
import org.omni.android.core.CallSounds
import org.omni.android.core.callSounds
import org.omni.android.core.setCallSound
import org.omni.android.core.Loc
import org.omni.android.core.tr
import kotlinx.coroutines.launch
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner

/** What the settings are split into; each opens as a page of its own. */
internal enum class Part(val title: String) {
    NOTICES("Уведомления и звуки"), FINDABLE("Кто может вас найти"), CONNECTION("Связь"), STORAGE("Память"),
    DEVICES("Устройства"), PROFILE("Фраза, копия, выход"), LOOK("Оформление и язык"), ADVANCED("Для опытных"),
    ABOUT("О приложении"),
}

/** [part] null: the list of the parts with the profile above it. */
@Composable
internal fun Settings(part: Part?, open: (Part?) -> Unit,
                      profile: Profile, mode: ThemeMode, busy: Boolean, choose: (ThemeMode) -> Unit,
                      update: (name: String, photo: Uri?, clearPhoto: Boolean) -> Unit,
                      shownPhrase: String?, phraseReset: Boolean, findable: Findable?, chats: List<org.omni.android.core.Chat>,
                      newDevices: List<String>, account: AccountActions) {
    val context = LocalContext.current
    val backup = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("application/octet-stream")) { uri ->
        if (uri != null) account.exportBackup(uri)
    }
    // The phone's own screen lock guards the phrase here, as the password does on a computer.
    val screenLock = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == android.app.Activity.RESULT_OK) account.showPhrase()
    }
    fun askPhrase() {
        val keyguard = context.getSystemService(android.app.KeyguardManager::class.java)
        @Suppress("DEPRECATION")
        val intent = if (keyguard.isDeviceSecure)
            keyguard.createConfirmDeviceCredentialIntent(tr("Фраза восстановления"), tr("Подтвердите, что это вы")) else null
        if (intent == null) account.showPhrase() else screenLock.launch(intent)
    }
    shownPhrase?.let { PhraseDialog(it, account::hidePhrase) }
    if (phraseReset) ResetProtectionDialog(busy, account::resetProtection, account::cancelReset)
    LaunchedEffect(profile.id) { account.readFindable() }
    var naming by remember { mutableStateOf<String?>(null) }
    naming?.let { draft ->
        AlertDialog(
            onDismissRequest = { naming = null },
            title = { Text(tr("Ваше имя")) },
            text = {
                OutlinedTextField(draft, { naming = it.take(64) }, singleLine = true,
                    supportingText = { Text(tr("Его видят ваши контакты.")) })
            },
            confirmButton = {
                TextButton(enabled = draft.isNotBlank(), onClick = { update(draft, null, false); naming = null }) {
                    Text(tr("Сохранить"))
                }
            },
            dismissButton = { TextButton(onClick = { naming = null }) { Text(tr("Отмена")) } },
        )
    }
    val session = context.applicationContext as OmniApplication
    val enabled by session.enabled.collectAsState()
    val internet by session.internet.collectAsState()
    val switching by session.switching.collectAsState()
    val tracing by session.tracing.collectAsState()
    val preview by session.preview.collectAsState()
    val sound by session.sound.collectAsState()
    var choosingSound by remember { mutableStateOf(false) }
    if (choosingSound) SoundDialog(tr("Звук сообщений"), NotificationSounds.messages, sound, includeGeneral = false, choose = { session.setSound(it ?: NotificationSounds.DEFAULT) },
        close = { choosingSound = false })
    LaunchedEffect(Unit) { session.readPreview() }
    val scope = rememberCoroutineScope()
    var callSounds by remember { mutableStateOf<CallSounds?>(null) }
    var choosingCall by remember { mutableStateOf<CallSound?>(null) }
    LaunchedEffect(profile.id) {
        callSounds = try { session.core.callSounds() } catch (e: IllegalStateException) {
            if (e is kotlinx.coroutines.CancellationException) throw e
            null
        }
    }
    choosingCall?.let { kind ->
        SoundDialog(tr(kind.title), kind.sounds, callSounds?.let(kind.now), includeGeneral = false, close = { choosingCall = null },
            choose = { sound ->
                scope.launch {
                    try {
                        session.core.setCallSound(kind.field, sound ?: NotificationSounds.NONE)
                        callSounds = session.core.callSounds()
                    } catch (e: IllegalStateException) {
                        if (e is kotlinx.coroutines.CancellationException) throw e
                        Toast.makeText(context, e.message.orEmpty(), Toast.LENGTH_LONG).show()
                    }
                }
            })
    }
    val saveTrace = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("text/plain")) { uri ->
        if (uri != null) session.saveTrace(uri)
    }
    val background = rememberBackgroundAccess()
    fun notificationSettings() {
        context.startActivity(Intent(AndroidSettings.ACTION_APP_NOTIFICATION_SETTINGS)
            .putExtra(AndroidSettings.EXTRA_APP_PACKAGE, context.packageName))
    }
    fun changeDelivery(value: Boolean) {
        session.chooseDelivery(value)
        if (value && !background.complete) background.ask()
    }
    when (part) {
        Part.CONNECTION -> return ConnectionScreen(session.core, internet, chats, back = { open(null) }) {
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(tr("Связь через интернет"), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                        Switch(checked = internet, enabled = !switching, onCheckedChange = session::setInternet)
                    }
                    Hint(if (switching) tr("Переподключение…")
                        else tr("Чтобы находить друзей в других сетях. Службы поиска видят ваш IP, но не переписку."))
                }
            }
        }
        Part.DEVICES -> return DevicesScreen(session.core, account::devicesSeen, account::needPhraseReset) { open(null) }
        Part.STORAGE -> return StorageScreen(session.core, chats) { open(null) }
        Part.ABOUT -> return AboutScreen { open(null) }
        else -> Unit
    }
    Column(Modifier.fillMaxSize()) {
        if (part != null) ScreenHeader(tr(part.title), onBack = { open(null) })
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp).padding(bottom = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            when (part) {
                Part.NOTICES -> {
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                                Text(tr("Фоновая доставка"), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                                Switch(checked = enabled, onCheckedChange = ::changeDelivery)
                            }
                            Hint(when {
                                !enabled -> tr("Сообщения и звонки приходят, только пока Omni открыт.")
                                !background.battery -> tr("При выключенном экране телефон усыпляет Omni, и сообщения опаздывают.")
                                else -> tr("Сообщения и звонки приходят и при выключенном экране.")
                            })
                            if (enabled && !background.battery) TextButton(onClick = background.ask) { Text(tr("Разрешить работу в фоне")) }
                            Row(Modifier.fillMaxWidth().clickable(enabled = sound != null) { choosingSound = true }
                                .heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
                                Text(tr("Звук сообщений"), Modifier.weight(1f))
                                Text(sound?.let { NotificationSounds.name(it) } ?: "", color = MaterialTheme.colorScheme.primary)
                            }
                            CallSound.entries.forEach { kind ->
                                Row(Modifier.fillMaxWidth().clickable(enabled = callSounds != null) { choosingCall = kind }
                                    .heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
                                    Text(tr(kind.title), Modifier.weight(1f))
                                    Text(callSounds?.let { NotificationSounds.name(kind.now(it)) } ?: "", color = MaterialTheme.colorScheme.primary)
                                }
                            }
                            TextButton(onClick = ::notificationSettings) { Text(tr("Настроить уведомления")) }
                        }
                    }
                    Text(tr("Что видно в уведомлении"), Modifier.padding(start = 6.dp, top = 10.dp),
                        style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.selectableGroup()) {
                            listOf("full" to tr("Имя и текст"), "name" to tr("Только имя"), "nothing" to tr("Ничего — «Omni»")).forEach { (tag, text) ->
                                Row(
                                    Modifier.fillMaxWidth()
                                        .selectable(tag == preview, role = Role.RadioButton) { session.setPreview(tag) }
                                        .heightIn(min = 54.dp).padding(horizontal = 18.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text(text, Modifier.weight(1f))
                                    RadioButton(tag == preview, onClick = null)
                                }
                            }
                            Hint(tr("На заблокированном экране текст скрыт, если в Android включено «Скрывать содержимое»."), Modifier.padding(horizontal = 18.dp, vertical = 8.dp))
                        }
                    }
                }
                Part.FINDABLE -> {
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Text(tr("По Omni-ID"), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                                Switch(checked = findable?.byId == true, enabled = findable != null && !busy,
                                    onCheckedChange = { account.setFindable(Findable(it, findable?.byName == true)) })
                            }
                            Hint(if (findable?.byId == true) tr("Заявки от незнакомцев ждут вашего «да».")
                                else tr("Сейчас вас добавят только по приглашению. Искать других по ID это не мешает."))
                            Spacer(Modifier.height(8.dp))
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Text(tr("По имени"), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                                Switch(checked = findable?.byId == true && findable.byName, enabled = findable?.byId == true && !busy,
                                    onCheckedChange = { account.setFindable(Findable(true, it)) })
                            }
                            Hint(if (findable?.byId == true) tr("Вас найдут по имени из профиля — с фото и началом Omni-ID.")
                                else tr("Сначала включите поиск по Omni-ID: имя ведёт к нему."))
                        }
                    }
                }
                Part.PROFILE -> {
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                            Text(tr("Фраза восстановления"), style = MaterialTheme.typography.titleMedium)
                            Hint(tr("24 слова возвращают ваш Omni-ID на новом телефоне или компьютере."))
                            TextButton(enabled = !busy, onClick = ::askPhrase) { Text(tr("Показать фразу")) }
                            HorizontalDivider(Modifier.padding(vertical = 6.dp))
                            Text(tr("Резервная копия"), style = MaterialTheme.typography.titleMedium)
                            Hint(tr("Переписка, контакты и файлы в одном зашифрованном файле. Открыть его можно только фразой."))
                            TextButton(enabled = !busy, onClick = {
                                val time = java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.ROOT).format(java.util.Date())
                                val name = profile.name.replace(Regex("[^\\p{L}\\p{N}_-]+"), "_").take(40)
                                backup.launch("omni-backup-$name-$time.omnibackup")
                            }) { Text(tr("Сохранить копию")) }
                            HorizontalDivider(Modifier.padding(vertical = 6.dp))
                            TextButton(enabled = !busy, onClick = { account.prepareLeaving(Leaving.SIGN_OUT) }) {
                                Text(tr("Выйти из профиля"))
                            }
                            TextButton(enabled = !busy, onClick = { account.prepareLeaving(Leaving.DELETE) }) {
                                Text(tr("Удалить профиль с телефона"), color = MaterialTheme.colorScheme.error)
                            }
                        }
                    }
                }
                Part.LOOK -> {
                    Text(tr("Язык"), Modifier.padding(start = 6.dp, top = 10.dp),
                        style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.selectableGroup()) {
                            (listOf(null to tr("Как в системе")) + Loc.names.toList()).forEach { (code, name) ->
                                Row(Modifier.fillMaxWidth().selectable(code == Loc.chosen, role = Role.RadioButton) { Loc.choose(context, code) }
                                    .heightIn(min = 54.dp).padding(horizontal = 18.dp), verticalAlignment = Alignment.CenterVertically) {
                                    Text(name, Modifier.weight(1f))
                                    RadioButton(code == Loc.chosen, onClick = null)
                                }
                            }
                        }
                    }
                    Text(tr("Оформление"), Modifier.padding(start = 6.dp, top = 10.dp),
                        style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.selectableGroup()) {
                            ThemeMode.entries.forEach { option ->
                                val selected = option == mode
                                Row(
                                    Modifier.fillMaxWidth()
                                        .selectable(selected, role = Role.RadioButton) { choose(option) }
                                        .heightIn(min = 54.dp).padding(horizontal = 18.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Text(
                                        themeName(option),
                                        Modifier.weight(1f),
                                    )
                                    RadioButton(selected, onClick = null)
                                }
                            }
                        }
                    }
                }
                Part.ADVANCED -> {
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Text(tr("Журнал для разработчика"), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                                Switch(checked = tracing, onCheckedChange = session::setTracing)
                            }
                            Hint(tr("Записывает работу сети в файл на телефоне. В нём есть IP-адреса: отправляйте только разработчику."))
                            TextButton(onClick = { saveTrace.launch("omni-android-trace.log") }) { Text(tr("Сохранить журнал")) }
                        }
                    }
                }
                else -> {
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Row(Modifier.fillMaxWidth().padding(16.dp), verticalAlignment = Alignment.CenterVertically) {
                            AvatarEditor(profile.name, profile.account, profile.avatar, 72.dp, !busy, { update(profile.name, it, false) }) {
                                update(profile.name, null, true)
                            }
                            Column(Modifier.weight(1f).padding(start = 8.dp)) {
                                // The whole line is the button: the small sign only tells what it does.
                                Row(Modifier.clip(RoundedCornerShape(12.dp)).clickable(enabled = !busy, onClickLabel = tr("Изменить имя")) {
                                    naming = profile.name
                                }.heightIn(min = 44.dp).padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                                    Text(profile.name, Modifier.weight(1f, fill = false), maxLines = 1, overflow = TextOverflow.Ellipsis,
                                        style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
                                    Icon(Icons.Default.Edit, null, Modifier.padding(start = 8.dp).size(16.dp),
                                        tint = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                                Row(Modifier.clip(RoundedCornerShape(12.dp)).clickable(onClickLabel = tr("Копировать ID")) {
                                    copy(context, "Omni-ID", profile.id, sensitive = false)
                                }.heightIn(min = 40.dp).padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                                    Text(profile.id, Modifier.weight(1f, fill = false), maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
                                        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                    Icon(painterResource(R.drawable.ic_copy), null, Modifier.padding(start = 8.dp).size(16.dp),
                                        tint = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                            }
                        }
                    }
                    Surface(shape = RoundedCornerShape(20.dp)) {
                        Column(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
                            Part.entries.forEach { row ->
                                PartRow(row, when (row) {
                                    Part.NOTICES -> if (enabled) tr("Приходят и в фоне") else tr("Только пока Omni открыт")
                                    Part.FINDABLE -> when {
                                        findable == null -> ""
                                        !findable.byId -> tr("Только по приглашению")
                                        findable.byName -> tr("По Omni-ID и по имени")
                                        else -> tr("По Omni-ID")
                                    }
                                    Part.CONNECTION -> if (internet) tr("Через интернет") else tr("Только прямая связь")
                                    Part.STORAGE -> tr("Чаты и файлы на телефоне")
                                    Part.DEVICES -> if (newDevices.isEmpty()) tr("Компьютеры и телефоны с этим Omni-ID")
                                        else tr("Новое устройство. Это вы?")
                                    Part.PROFILE -> tr("24 слова и резервная копия")
                                    Part.LOOK -> "${themeName(mode)} · ${Loc.names.getValue(Loc.code)}"
                                    Part.ADVANCED -> tr("Журнал для разработчика")
                                    Part.ABOUT -> tr("Версия {0}", org.omni.android.BuildConfig.VERSION_NAME)
                                }, if (row == Part.DEVICES) newDevices.size else 0) { open(row) }
                            }
                        }
                    }
                }
            }
        }
    }
}

private fun themeName(mode: ThemeMode) = when (mode) {
    ThemeMode.SYSTEM -> tr("Как в системе")
    ThemeMode.LIGHT -> tr("Светлая")
    ThemeMode.DARK -> tr("Тёмная")
    ThemeMode.AMOLED -> tr("Чёрная AMOLED")
}

@Composable
private fun PartRow(part: Part, now: String, count: Int, open: () -> Unit) {
    Row(Modifier.fillMaxWidth().clickable(onClick = open).heightIn(min = 64.dp).padding(horizontal = 18.dp, vertical = 8.dp),
        Arrangement.spacedBy(16.dp), Alignment.CenterVertically) {
        val color = MaterialTheme.colorScheme.primary
        when (part) {
            Part.NOTICES -> Icon(painterResource(R.drawable.ic_bell), null, tint = color)
            Part.FINDABLE -> Icon(Icons.Default.Search, null, tint = color)
            Part.CONNECTION -> Icon(painterResource(R.drawable.ic_globe), null, tint = color)
            Part.STORAGE -> Icon(painterResource(R.drawable.ic_storage), null, tint = color)
            Part.DEVICES -> Icon(painterResource(R.drawable.ic_devices), null, tint = color)
            Part.PROFILE -> Icon(Icons.Default.Lock, null, tint = color)
            Part.LOOK -> Icon(painterResource(R.drawable.ic_palette), null, tint = color)
            Part.ADVANCED -> Icon(Icons.Default.Build, null, tint = color)
            Part.ABOUT -> Icon(Icons.Default.Info, null, tint = color)
        }
        Column(Modifier.weight(1f)) {
            Text(tr(part.title), style = MaterialTheme.typography.bodyLarge)
            if (now.isNotEmpty()) Hint(now)
        }
        if (count > 0) CountBadge(count)
    }
}

internal fun copy(context: Context, label: String, text: String, sensitive: Boolean) {
    val clip = ClipData.newPlainText(label, text)
    if (sensitive) {
        clip.description.extras = PersistableBundle().apply {
            putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
        }
    }
    context.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
    if (Build.VERSION.SDK_INT < 33) Toast.makeText(context, tr("Скопировано"), Toast.LENGTH_SHORT).show()
}

/** The profile actions settings offer; [UiActions] provides them. */
interface AccountActions {
    fun resetProtection(phrase: String)
    fun cancelReset()
    fun readFindable()
    fun setFindable(value: Findable)
    fun showPhrase()
    fun hidePhrase()
    fun exportBackup(uri: Uri)
    fun prepareLeaving(kind: Leaving)
    /** The owner has seen the account's new devices. */
    fun devicesSeen()
    /** The screen-lock key that signs is gone: the phrase sets the protection up again. */
    fun needPhraseReset()
}

/** Shown until closed or until the app leaves the screen. */
@Composable
private fun PhraseDialog(phrase: String, close: () -> Unit) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) close() }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    AlertDialog(
        onDismissRequest = close,
        title = { Text(tr("Фраза восстановления")) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(tr("Запишите слова по порядку и никому их не показывайте."))
                PhraseWords(phrase)
            }
        },
        confirmButton = { TextButton(onClick = close) { Text(tr("Готово")) } },
        // Kept out of the recent-apps picture and screenshots: these words are the whole account.
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
    )
}

/** Pick a message sound; each one plays when picked. [includeGeneral] adds «Как в настройках» (null). */
private enum class CallSound(val title: String, val field: String, val sounds: List<Pair<String, String>>, val now: (CallSounds) -> String) {
    INCOMING("Входящий звонок", "incoming_call_sound", NotificationSounds.incoming, { it.incoming }),
    OUTGOING("Исходящий звонок", "outgoing_call_sound", NotificationSounds.outgoing, { it.outgoing }),
    GROUP_INCOMING("Входящий групповой", "group_incoming_call_sound", NotificationSounds.incoming, { it.groupIncoming }),
    GROUP_OUTGOING("Исходящий групповой", "group_outgoing_call_sound", NotificationSounds.outgoing, { it.groupOutgoing }),
}

@Composable
internal fun SoundDialog(title: String, sounds: List<Pair<String, String>>, current: String?, includeGeneral: Boolean, choose: (String?) -> Unit, close: () -> Unit) {
    val context = LocalContext.current
    var picked by remember { mutableStateOf(current) }
    val options = buildList {
        if (includeGeneral) add(null)
        addAll(sounds.map { it.first })
        add(NotificationSounds.NONE)
    }
    AlertDialog(
        onDismissRequest = close,
        title = { Text(title) },
        text = {
            Column(Modifier.selectableGroup().verticalScroll(rememberScrollState())) {
                options.forEach { id ->
                    Row(
                        Modifier.fillMaxWidth().selectable(id == picked, role = Role.RadioButton) {
                            picked = id
                            NotificationSounds.play(context, id)
                        }.heightIn(min = 48.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        RadioButton(id == picked, onClick = null)
                        Text(NotificationSounds.name(id), Modifier.padding(start = 12.dp))
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = { choose(picked); close() }) { Text(tr("Готово")) } },
        dismissButton = { TextButton(onClick = close) { Text(tr("Отмена")) } },
    )
}

/**
 * The key the screen lock opened is gone (the lock was removed or reset, or the profile came from a
 * backup of another phone): the phrase proves the account, and protection is set up again.
 */
@Composable
private fun ResetProtectionDialog(busy: Boolean, reset: (String) -> Unit, close: () -> Unit) {
    var phrase by remember { mutableStateOf("") }
    val words = phrase.split(Regex("\\s+")).count { it.isNotEmpty() }
    AlertDialog(
        onDismissRequest = { if (!busy) close() },
        title = { Text(tr("Введите фразу")) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(tr("Ключ блокировки экрана сменился, и фраза закрыта. Введите её — профиль снова будет защищён."))
                OutlinedTextField(
                    phrase, { if (it.length <= 1024) phrase = it }, enabled = !busy, singleLine = true,
                    label = { Text(tr("Фраза восстановления")) }, supportingText = { Text(tr("Слов: {0} из 24", words)) },
                    visualTransformation = androidx.compose.ui.text.input.PasswordVisualTransformation(),
                    keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(
                        keyboardType = androidx.compose.ui.text.input.KeyboardType.Password, autoCorrectEnabled = false,
                    ),
                )
            }
        },
        confirmButton = { TextButton(enabled = words == 24 && !busy, onClick = { reset(phrase) }) { Text(tr("Готово")) } },
        dismissButton = { TextButton(enabled = !busy, onClick = close) { Text(tr("Отмена")) } },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
    )
}
