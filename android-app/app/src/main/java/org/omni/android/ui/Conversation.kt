package org.omni.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import org.omni.android.R
import org.omni.android.core.*

@Composable
internal fun Conversation(state: UiState, actions: UiActions) {
    val context = LocalContext.current
    val audio = rememberAudio(state.dialogKey, actions)
    val list = rememberLazyListState()
    if (state.card != null) {
        LaunchedEffect(Unit) { audio.background() }
        ContactCard(state.card, state.busy, actions, state.presence(state.card.contact),
            state.dialogLink?.takeIf { state.card.contact.id == state.dialogContact?.id }?.full)
        return
    }
    val group = state.dialogGroup
    if (group != null && state.groupDetails != null) {
        LaunchedEffect(Unit) { audio.background() }
        GroupScreen(group, state.groupDetails, state.contacts, state.busy, actions)
        return
    }
    var viewing by remember { mutableStateOf<String?>(null) }
    var menu by remember { mutableStateOf<Line?>(null) }
    val act = remember(audio, actions) {
        LineActions(audio, actions, view = { audio.stopPlayer(); viewing = it }, open = { message ->
            val file = message.attachment
            // A program is not run by a tap: its menu is what there is to do with it.
            val runs = file == null || file.program || file.name.endsWith(".apk", ignoreCase = true)
            if (runs || !context.handOver(message, sharing = false)) menu = Line(message, listOf(message))
        }, menu = { menu = it })
    }
    viewing?.let { MediaViewer(state.messages, it, actions) { viewing = null } }
    menu?.let { MessageMenu(it, state, actions) { menu = null } }
    LaunchedEffect(state.messages) {
        val ids = state.messages.mapTo(HashSet()) { it.id }
        if (viewing != null && viewing !in ids) viewing = null
        if (menu?.parts?.any { it.id !in ids } == true) menu = null
        val playing = audio.playing ?: audio.circle
        if (playing != null && playing != ChatAudio.DRAFT && playing !in ids) audio.stopPlayer()
    }
    val openCard: () -> Unit = {
        if (group != null) actions.openGroup() else state.dialogContact?.let { actions.openCard(it.id) }
    }
    val subtitle = if (group == null) state.dialogLink?.full else when (group.status) {
        "member" -> participants(group.members)
        "dissolved" -> tr("группа удалена")
        else -> tr("вы больше не участник")
    }
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(state.dialogName, actions::closeChat, subtitle = subtitle,
            shortSubtitle = state.dialogLink?.short, onTitle = openCard, leading = {
            IconButton(onClick = openCard) {
                Avatar(state.dialogName, state.dialogContact?.seed ?: state.dialogGroup?.id, 38.dp,
                    state.dialogContact?.avatar ?: state.dialogGroup?.avatar,
                    // The line beside it is read more often than the list: the dot follows the line.
                    state.dialogLink?.presence?.takeIf { it.online } ?: state.presence(state.dialogContact))
            }
            Spacer(Modifier.width(6.dp))
        }) {
            val calling = rememberCalling()
            val calls = (context.applicationContext as org.omni.android.OmniApplication).calls
            val going by calls.groups.collectAsState()
            val key = state.dialogKey
            if (key != null && (group == null || group.status == "member")) {
                val join = going.find { it.groupId == group?.id && !it.joined }
                if (join != null) Button({ calling(false) { audio.stopPlayer(); calls.place(key, false) } },
                    contentPadding = PaddingValues(horizontal = 14.dp)) { Text(tr("Присоединиться")) }
                else {
                    IconButton({ calling(false) { audio.stopPlayer(); calls.place(key, false) } }) {
                        Icon(painterResource(R.drawable.ic_call), tr("Позвонить"))
                    }
                    IconButton({ calling(true) { audio.stopPlayer(); calls.place(key, it) } }) {
                        Icon(painterResource(R.drawable.ic_videocam), tr("Позвонить с видео"))
                    }
                }
            }
            if (key != null) ChatMenu(key, state.dialogName, state.chatNotice, state.busy, actions, state.dialogContact) { contact, computer -> audio.stopPlayer(); calls.control(contact, computer) }
        }
        if (state.pinned.isNotEmpty()) PinnedBar(state.pinned, state.busy, actions)
        Transcript(
            list = list, messages = state.messages, hasOlder = state.hasOlder, busy = state.busy, contact = state.dialogName,
            line = act, loadOlder = actions::loadOlder, modifier = Modifier.weight(1f).fillMaxWidth(),
        )
        if (group != null && group.status != "member") {
            Hint(if (group.status == "dissolved") tr("Группу удалили: писать в неё больше нельзя.")
                else tr("Вы больше не участник: писать в группу нельзя."), Modifier.fillMaxWidth().padding(16.dp))
        } else Composer(state, audio, actions)
    }
}

/** What can be done with the chat: its notifications as on Windows, its files, its history. */
@Composable
private fun ChatMenu(key: String, name: String, notice: org.omni.android.core.ChatNotice?, busy: Boolean, actions: UiActions,
                     contact: Contact?, control: (Contact, String) -> Unit) {
    val core = (LocalContext.current.applicationContext as org.omni.android.OmniApplication).core
    var open by remember { mutableStateOf(false) }
    var muting by remember { mutableStateOf(false) }
    var choosingSound by remember { mutableStateOf(false) }
    var cleanup by remember { mutableStateOf<Cleanup?>(null) }
    if (choosingSound) SoundDialog(tr("Звук чата"), org.omni.android.NotificationSounds.messages, notice?.sound, includeGeneral = true,
        choose = actions::setChatSound, close = { choosingSound = false })
    cleanup?.let { CleanupDialog(core, it) { cleanup = null } }
    fun close() { open = false; muting = false }
    val computers = rememberComputers(contact)
    Box {
        IconButton(enabled = !busy, onClick = { open = true }) { Icon(Icons.Default.MoreVert, tr("Меню чата")) }
        DropdownMenu(open, onDismissRequest = ::close) {
            if (muting) {
                listOf(tr("Выключить на 1 час") to 60, tr("Выключить на 8 часов") to 8 * 60,
                    tr("Выключить на 2 дня") to 2 * 24 * 60, tr("Выключить навсегда") to null).forEach { (text, minutes) ->
                    DropdownMenuItem(text = { Text(text) }, onClick = { close(); actions.muteChat(minutes) })
                }
                return@DropdownMenu
            }
            if (computers.isNotEmpty() && contact != null) {
                computers.forEach { computer ->
                    DropdownMenuItem({ Text(controlLabel(computer, computers)) }, { close(); control(contact, computer.id) },
                        enabled = computer.online, leadingIcon = { Icon(painterResource(R.drawable.ic_computer), null) })
                }
                HorizontalDivider()
            }
            if (notice != null) {
                if (notice.muted) {
                    val until = notice.until?.takeIf { it < Long.MAX_VALUE / 2 }?.let {
                        java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT, java.text.DateFormat.SHORT,
                            org.omni.android.core.Loc.locale)
                            .format(java.util.Date(it))
                    }
                    DropdownMenuItem({ Text(if (until != null) tr("Включить уведомления (выключены до {0})", until) else tr("Включить уведомления")) },
                        { close(); actions.muteChat(0) }, leadingIcon = { Icon(painterResource(R.drawable.ic_bell), null) })
                } else DropdownMenuItem({ Text(tr("Выключить уведомления")) }, { muting = true },
                    leadingIcon = { Icon(painterResource(R.drawable.ic_bell_off), null) })
                DropdownMenuItem({ Text(tr("Звук: {0}", org.omni.android.NotificationSounds.name(notice.sound))) },
                    { close(); choosingSound = true }, leadingIcon = { Icon(painterResource(R.drawable.ic_volume), null) })
                HorizontalDivider()
            }
            DropdownMenuItem({ Text(tr("Удалить файлы…")) }, { close(); cleanup = Cleanup.Files(key, name) })
            DropdownMenuItem({ Text(tr("Очистить историю…")) }, { close(); cleanup = Cleanup.History(key, name) })
        }
    }
}

/** The contact's computers that let us control them. */
@Composable
internal fun rememberComputers(contact: Contact?): List<RemoteComputer> {
    val core = (LocalContext.current.applicationContext as org.omni.android.OmniApplication).core
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    return produceState(emptyList<RemoteComputer>(), contact?.id, lifecycle) {
        val id = contact?.id ?: return@produceState
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                value = try { core.computers(id) } catch (e: IllegalStateException) {
                    if (e is kotlinx.coroutines.CancellationException) throw e
                    emptyList()
                }
                kotlinx.coroutines.delay(3_000)
            }
        }
    }.value
}

/** The computer is named only where there is a choice. */
internal fun controlLabel(computer: RemoteComputer, among: List<RemoteComputer>) =
    if (among.size > 1) tr("Управлять «{0}»", computer.name) else tr("Управлять компьютером")
