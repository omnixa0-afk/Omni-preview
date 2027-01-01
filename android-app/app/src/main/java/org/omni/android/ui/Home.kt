package org.omni.android.ui

import org.omni.android.core.Loc
import org.omni.android.core.tr
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.omni.android.R
import org.omni.android.core.AvatarSource
import org.omni.android.core.Presence
import org.omni.android.core.Chat
import org.omni.android.core.Contact
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.format.DateTimeFormatter

private enum class Tab(val title: String) {
    CHATS("Чаты"), CONTACTS("Контакты"), SETTINGS("Настройки"),
}

@Composable
internal fun Home(state: UiState, actions: UiActions) {
    var tab by rememberSaveable { mutableStateOf(Tab.CHATS) }
    var adding by rememberSaveable { mutableStateOf(false) }
    var grouping by rememberSaveable { mutableStateOf(false) }
    var query by remember { mutableStateOf<String?>(null) }
    var part by rememberSaveable { mutableStateOf<Part?>(null) }
    val chatsScroll = rememberLazyListState()
    val contactsScroll = rememberLazyListState()
    val incoming = remember(state.contacts) { state.contacts.count { it.pending && !it.outgoing } }
    val unread = remember(state.chats) { state.chats.sumOf { it.unread } }

    fun select(next: Tab) {
        query = null
        tab = next
    }
    fun add() {
        query = null
        adding = true
    }

    val settings = @Composable {
        Settings(part, { part = it }, requireNotNull(state.profile), state.theme, state.busy, actions::setTheme, actions::updateProfile,
            state.shownPhrase, state.phraseReset, state.findable, state.chats, state.newDevices, actions)
    }
    when {
        state.dialogKey != null -> key(state.dialogKey) { Conversation(state, actions) }
        state.card != null -> ContactCard(state.card, state.busy, actions, state.presence(state.card.contact))
        grouping -> NewGroupScreen(state.contacts, state.busy, { name, keys -> grouping = false; actions.createGroup(name, keys) }) {
            grouping = false
        }
        adding -> InviteScreen(state, actions) {
            adding = false
            actions.clearInvite()
            if (it) select(Tab.CONTACTS)
        }
        tab == Tab.SETTINGS && part != null -> settings()
        else -> Column(Modifier.fillMaxSize()) {
            BackHandler(query != null || tab != Tab.CHATS) {
                if (query != null) query = null else select(Tab.CHATS)
            }
            if (query == null) {
                ScreenHeader(tr(tab.title)) {
                    val hasData = if (tab == Tab.CHATS) state.chats.isNotEmpty() else state.contacts.isNotEmpty()
                    if (tab != Tab.SETTINGS && hasData) {
                        IconButton(onClick = { query = "" }) { Icon(Icons.Default.Search, tr("Поиск")) }
                    }
                    if (tab == Tab.CHATS && state.contacts.any { !it.pending }) {
                        IconButton(onClick = { grouping = true }) { Icon(painterResource(R.drawable.ic_group_add), tr("Новая группа")) }
                    }
                    if (tab != Tab.SETTINGS && hasData) {
                        IconButton(onClick = ::add) { Icon(Icons.Default.Add, tr("Добавить контакт")) }
                    }
                }
            } else {
                val focus = remember { FocusRequester() }
                LaunchedEffect(Unit) { focus.requestFocus() }
                Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    OutlinedTextField(
                        value = query.orEmpty(), onValueChange = { query = it }, singleLine = true,
                        modifier = Modifier.weight(1f).focusRequester(focus), shape = RoundedCornerShape(16.dp),
                        leadingIcon = { Icon(Icons.Default.Search, null) },
                        placeholder = { Text(tr("Поиск по имени")) },
                    )
                    IconButton(onClick = { query = null }) { Icon(Icons.Default.Close, tr("Закрыть поиск")) }
                }
            }
            if (tab == Tab.CHATS && query == null) {
                UpdateCard()
                BackgroundCard()
            }
            Box(Modifier.weight(1f).fillMaxWidth()) {
                val filter = query.orEmpty().trim()
                when (tab) {
                    Tab.CHATS -> {
                        val chats = remember(state.chats, filter) {
                            state.chats.filter { it.name.contains(filter, ignoreCase = true) }
                        }
                        when {
                            filter.isNotEmpty() && chats.isEmpty() -> Hint(tr("Ничего не найдено"), Modifier.align(Alignment.Center))
                            state.chats.isEmpty() && state.groupInvites.isEmpty() -> {
                                val hasContacts = state.contacts.isNotEmpty()
                                EmptyList(
                                    tr("Здесь появятся ваши чаты"),
                                    if (hasContacts) tr("Выберите контакт, чтобы начать переписку.")
                                    else tr("Обменяйтесь приглашением с другом."),
                                    if (hasContacts) tr("К контактам") else tr("Добавить контакт"),
                                ) { if (hasContacts) select(Tab.CONTACTS) else add() }
                            }
                            else -> LazyColumn(state = chatsScroll, modifier = Modifier.fillMaxSize()) {
                                if (filter.isEmpty()) items(state.groupInvites, key = { "invite:" + it.groupId }) { invite ->
                                    GroupInviteRow(invite, state.busy) { actions.answerGroupInvite(invite, it) }
                                }
                                items(chats, key = { it.dialogKey }) { chat ->
                                    ChatRow(chat, state.presence(chat.contact), !state.busy) { actions.openChat(chat) }
                                }
                            }
                        }
                    }
                    Tab.CONTACTS -> {
                        val contacts = remember(state.contacts, filter) {
                            state.contacts.filter { it.name.contains(filter, ignoreCase = true) }
                                .sortedWith(compareBy<Contact>({ !it.pending }, { it.outgoing }, { it.name.lowercase() }))
                        }
                        when {
                            filter.isNotEmpty() && contacts.isEmpty() -> Hint(tr("Ничего не найдено"), Modifier.align(Alignment.Center))
                            contacts.isEmpty() -> EmptyList(
                                tr("Пока нет контактов"),
                                tr("Отправьте приглашение или вставьте код, который получили от друга."),
                                tr("Добавить контакт"), ::add,
                            )
                            else -> LazyColumn(state = contactsScroll, modifier = Modifier.fillMaxSize()) {
                                items(contacts, key = { it.id }) { contact ->
                                    ContactRow(contact, state.presence(contact), state.busy, actions)
                                }
                            }
                        }
                    }
                    Tab.SETTINGS -> settings()
                }
            }
            if (query == null) {
                // A wide screen shows the app as a column in its middle: a bar of another colour ends in the air there.
                val column = LocalConfiguration.current.screenWidthDp > 680
                ShortNavigationBar(containerColor = if (column) Color.Transparent else MaterialTheme.colorScheme.surface, windowInsets = WindowInsets(0, 0, 0, 0)) {
                    Tab.entries.forEach { item ->
                        val count = when (item) {
                            Tab.CHATS -> unread
                            Tab.CONTACTS -> incoming
                            Tab.SETTINGS -> state.newDevices.size
                        }
                        ShortNavigationBarItem(
                            selected = item == tab, onClick = { select(item) },
                            label = { Text(tr(item.title), maxLines = 1, overflow = TextOverflow.Ellipsis) },
                            icon = {
                                BadgedBox(badge = { if (count > 0) CountBadge(count) }) {
                                    when (item) {
                                        Tab.CHATS -> Icon(painterResource(R.drawable.ui_chat), null)
                                        Tab.CONTACTS -> Icon(Icons.Default.Person, null)
                                        Tab.SETTINGS -> Icon(Icons.Default.Settings, null)
                                    }
                                }
                            },
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun EmptyList(title: String, detail: String, button: String, onClick: () -> Unit) {
    LazyColumn(
        Modifier.fillMaxSize(), verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally, contentPadding = PaddingValues(26.dp),
    ) {
        item {
            Icon(painterResource(R.drawable.ui_chat), null, Modifier.size(52.dp), tint = MaterialTheme.colorScheme.primary)
        }
        item {
            Text(title, Modifier.padding(top = 18.dp), textAlign = TextAlign.Center,
                style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
        }
        item {
            Text(detail, Modifier.widthIn(max = 310.dp).padding(vertical = 12.dp), textAlign = TextAlign.Center,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        item {
            Button(onClick, modifier = Modifier.padding(top = 10.dp).heightIn(min = 48.dp)) { Text(button) }
        }
    }
}

@Composable
internal fun CountBadge(count: Int) {
    Badge(containerColor = MaterialTheme.colorScheme.primary, contentColor = MaterialTheme.colorScheme.onPrimary) {
        Text(if (count > 99) "99+" else count.toString())
    }
}

/** A line of «Чаты» and of «Контакты»: one shape, so nothing moves between the tabs. */
@Composable
private fun PersonRow(
    name: String, seed: String, avatar: AvatarSource?, presence: Presence, enabled: Boolean, onClick: () -> Unit,
    aside: (@Composable () -> Unit)? = null, trailing: (@Composable () -> Unit)? = null,
    second: @Composable RowScope.() -> Unit,
) {
    Row(
        Modifier.fillMaxWidth().clickable(enabled = enabled, onClick = onClick).heightIn(min = 72.dp)
            .padding(start = 18.dp, end = if (trailing == null) 18.dp else 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Avatar(name, seed, source = avatar, presence = presence)
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Name(name, Modifier.weight(1f))
                aside?.invoke()
            }
            Row(verticalAlignment = Alignment.CenterVertically, content = second)
        }
        trailing?.invoke()
    }
}

@Composable
private fun ChatRow(chat: Chat, presence: Presence, enabled: Boolean, onClick: () -> Unit) {
    PersonRow(chat.name, chat.seed, chat.contact?.avatar ?: chat.group?.avatar, presence, enabled, onClick, aside = {
        if (chat.time > 0) Text(
            dateLabel(chat.time, true), Modifier.padding(start = 8.dp),
            color = if (chat.unread > 0) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
            style = MaterialTheme.typography.labelMedium,
        )
    }) {
        Text(chat.preview.ifBlank { tr("Нет сообщений") }, Modifier.weight(1f),
            maxLines = 1, overflow = TextOverflow.Ellipsis,
            color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)
        if (chat.unread > 0) {
            Spacer(Modifier.width(8.dp))
            CountBadge(chat.unread)
        }
    }
}

@Composable
private fun ContactRow(contact: Contact, presence: Presence, busy: Boolean, actions: UiActions) {
    Column {
        PersonRow(contact.name, contact.seed, contact.avatar, presence, !busy && !contact.pending, { actions.startChat(contact) }, trailing = {
            if (!contact.pending) IconButton(onClick = { actions.openCard(contact.id) }, enabled = !busy) {
                Icon(Icons.Default.Info, tr("О контакте"), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }) {
            Text(when {
                contact.pending -> if (contact.outgoing) tr("Заявка отправлена") else tr("Заявка в контакты")
                else -> presenceText(presence)
            }, style = MaterialTheme.typography.bodyMedium, maxLines = 1, color =
                if (presence.online) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (contact.pending && !contact.outgoing) {
            var confirming by remember { mutableStateOf(false) }
            if (confirming) {
                AlertDialog(
                    onDismissRequest = { confirming = false },
                    title = { Text(tr("Отклонить заявку?")) },
                    text = { Text(tr("Вы заблокируете личные сообщения и звонки от этого контакта.")) },
                    dismissButton = { TextButton(onClick = { confirming = false }) { Text(tr("Отмена")) } },
                    confirmButton = {
                        TextButton(
                            onClick = {
                                confirming = false
                                actions.decline(contact.id)
                            },
                            enabled = !busy,
                        ) { Text(tr("Заблокировать"), color = MaterialTheme.colorScheme.error) }
                    },
                )
            }
            Row(Modifier.fillMaxWidth().padding(horizontal = 18.dp).padding(bottom = 8.dp), horizontalArrangement = Arrangement.End) {
                TextButton(onClick = { confirming = true }, enabled = !busy) { Text(tr("Отклонить")) }
                FilledTonalButton(onClick = { actions.approve(contact.id) }, enabled = !busy) { Text(tr("Принять")) }
            }
        }
    }
}

@Composable
private fun Name(name: String, modifier: Modifier) {
    Text(name, modifier, fontWeight = FontWeight.SemiBold, style = MaterialTheme.typography.titleMedium,
        maxLines = 1, overflow = TextOverflow.Ellipsis)
}

internal val ClockFormat: DateTimeFormatter = DateTimeFormatter.ofPattern("HH:mm")

/** A date as the app's language writes it: «5 дек.», “Dec 5”, „5. Dez.“. */
private fun dated(skeleton: String) =
    DateTimeFormatter.ofPattern(android.text.format.DateFormat.getBestDateTimePattern(Loc.locale, skeleton), Loc.locale)

internal fun dateLabel(time: Long, showTime: Boolean): String {
    val date = Instant.ofEpochMilli(time).atZone(ZoneId.systemDefault())
    val today = LocalDate.now()
    return when (date.toLocalDate()) {
        today -> if (showTime) ClockFormat.format(date) else tr("Сегодня")
        today.minusDays(1) -> tr("Вчера")
        else -> dated(if (date.year == today.year) "dMMM" else "dMMMyyyy").format(date)
    }
}
