package org.omni.android.ui

import androidx.compose.ui.draw.clip
import org.omni.android.R
import org.omni.android.core.counted
import org.omni.android.core.tr
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.dp
import org.omni.android.core.Contact
import org.omni.android.core.GroupInfo
import org.omni.android.core.GroupInvite
import org.omni.android.core.Member

/** A new group: its name and the contacts to invite — the same two steps as on the desktop. */
@Composable
internal fun NewGroupScreen(contacts: List<Contact>, busy: Boolean, create: (String, List<String>) -> Unit, back: () -> Unit) {
    var name by rememberSaveable { mutableStateOf("") }
    var picked by rememberSaveable { mutableStateOf(listOf<String>()) }
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Новая группа"), onBack = back)
        Column(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(name, { name = groupName(it) }, Modifier.fillMaxWidth(), singleLine = true,
                label = { Text(tr("Название группы")) })
            Hint(tr("Кого пригласить. Пока в группе будете только вы — пригласить людей можно и потом."))
        }
        ContactPicker(contacts, picked, { picked = it }, Modifier.weight(1f))
        Button(enabled = name.isNotBlank() && !busy, onClick = { create(name, picked) },
            modifier = Modifier.fillMaxWidth().padding(16.dp)) { Text(tr("Создать")) }
    }
}

/** Approved contacts to tick; the ones in [exclude] are already in or invited. */
@Composable
private fun ContactPicker(contacts: List<Contact>, picked: List<String>, pick: (List<String>) -> Unit,
                          modifier: Modifier, exclude: Set<String> = emptySet()) {
    val choices = remember(contacts, exclude) {
        contacts.filter { !it.pending && it.dialogKey != null && it.dialogKey !in exclude }.sortedBy { it.name.lowercase() }
    }
    if (choices.isEmpty()) {
        Box(modifier.fillMaxWidth(), contentAlignment = Alignment.Center) { Hint(tr("Некого приглашать: нет подтверждённых контактов.")) }
        return
    }
    LazyColumn(modifier.fillMaxWidth()) {
        items(choices, key = { it.id }) { contact ->
            val key = checkNotNull(contact.dialogKey)
            val on = key in picked
            Row(Modifier.fillMaxWidth().clickable { pick(if (on) picked - key else picked + key) }
                .padding(horizontal = 16.dp, vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                Avatar(contact.name, contact.seed, 40.dp, contact.avatar)
                Spacer(Modifier.width(12.dp))
                Text(contact.name, Modifier.weight(1f))
                Checkbox(on, onCheckedChange = null)
            }
        }
    }
}

/** An invitation into a group, at the top of the chats. */
@Composable
internal fun GroupInviteRow(invite: GroupInvite, busy: Boolean, answer: (Boolean) -> Unit) {
    Surface(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp), shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.secondaryContainer) {
        Column(Modifier.padding(horizontal = 14.dp, vertical = 10.dp)) {
            Text(tr("Приглашение в группу «{0}»", invite.name), fontWeight = FontWeight.Medium)
            Hint(if (invite.accepted) tr("Вступаю — ждём ответа участника группы…")
                else tr("Приглашение от {0}. Вступив, вы увидите сообщения с момента входа. Участники группы увидят ваше имя.", invite.inviter))
            if (!invite.accepted) Row {
                TextButton(enabled = !busy, onClick = { answer(true) }) { Text(tr("Вступить")) }
                TextButton(enabled = !busy, onClick = { answer(false) }) { Text(tr("Отклонить")) }
            }
        }
    }
}

/** The group's own screen: its people, invitations, and what an admin can change. */
@Composable
internal fun GroupScreen(group: GroupInfo, details: GroupDetails, contacts: List<Contact>, busy: Boolean, actions: UiActions) {
    var inviting by rememberSaveable { mutableStateOf(false) }
    var renaming by remember { mutableStateOf<String?>(null) }
    var leaving by remember { mutableStateOf<Boolean?>(null) }
    val member = group.status == "member"
    if (inviting) {
        var picked by rememberSaveable { mutableStateOf(listOf<String>()) }
        val already = remember(details) { details.invited.map { it.dialogKey }.toSet() }
        Column(Modifier.fillMaxSize()) {
            ScreenHeader(tr("Пригласить в группу"), onBack = { inviting = false })
            ContactPicker(contacts, picked, { picked = it }, Modifier.weight(1f), already)
            Button(enabled = picked.isNotEmpty() && !busy, onClick = { actions.inviteToGroup(picked); inviting = false },
                modifier = Modifier.fillMaxWidth().padding(16.dp)) { Text(tr("Пригласить")) }
        }
        return
    }
    renaming?.let { draft ->
        AlertDialog(
            onDismissRequest = { renaming = null },
            title = { Text(tr("Название группы")) },
            text = { OutlinedTextField(draft, { renaming = groupName(it) }, singleLine = true) },
            confirmButton = { TextButton(enabled = draft.isNotBlank() && !busy, onClick = { actions.renameGroup(draft); renaming = null }) { Text(tr("Сохранить")) } },
            dismissButton = { TextButton(onClick = { renaming = null }) { Text(tr("Отмена")) } },
        )
    }
    leaving?.let { everyone ->
        AlertDialog(
            onDismissRequest = { leaving = null },
            title = { Text(if (everyone) tr("Удалить группу для всех?") else tr("Выйти из группы?")) },
            text = { Text(if (everyone) tr("«{0}» перестанет работать у всех участников: писать в неё больше нельзя. У вас чат удалится сразу, у остальных останется до тех пор, пока они его не удалят.", group.name)
                else tr("Вы выйдете на всех своих устройствах, и переписка группы с них удалится. Вернуться можно только по новому приглашению.")) },
            confirmButton = {
                TextButton(enabled = !busy, onClick = { actions.leaveGroup(everyone); leaving = null }) {
                    Text(if (everyone) tr("Удалить") else tr("Выйти из группы"), color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = { TextButton(onClick = { leaving = null }) { Text(tr("Отмена")) } },
        )
    }
    val present = details.members.filter { it.status == "member" }
    // The core keeps a group with an admin: the last one hands the rights over first.
    val soleAdmin = group.admin && present.size > 1 && present.count { it.admin } == 1
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(group.name, onBack = actions::closeGroup, subtitle = participants(present.size)) {
            if (group.admin && member) IconButton(onClick = { renaming = group.name }) {
                Icon(Icons.Default.Edit, tr("Переименовать группу"))
            }
        }
        val changes = group.admin && member
        LazyColumn(Modifier.weight(1f).fillMaxWidth()) {
            item {
                Column(Modifier.fillMaxWidth().padding(top = 8.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    if (changes) AvatarEditor(group.name, group.id, group.avatar, 88.dp, !busy, { actions.setGroupPhoto(it) }) { actions.setGroupPhoto(null) }
                    else Avatar(group.name, group.id, 88.dp, group.avatar)
                }
            }
            if (!member) item {
                Hint(if (group.status == "dissolved") tr("Группу удалили. Переписка осталась только у вас.")
                    else tr("Вас удалили из группы. Переписка осталась только у вас."), Modifier.padding(16.dp))
            }
            item { Section(tr("Участники")) }
            item {
                Card {
                    if (member) Row(Modifier.fillMaxWidth().clickable(enabled = !busy) { inviting = true }
                        .padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                        Box(Modifier.size(40.dp), contentAlignment = Alignment.Center) {
                            Icon(painterResource(R.drawable.ic_group_add), null, tint = MaterialTheme.colorScheme.primary)
                        }
                        Text(tr("Пригласить контакты"), Modifier.padding(start = 12.dp), color = MaterialTheme.colorScheme.primary)
                    }
                    present.forEach { person ->
                        key(person.pub) { MemberRow(person, canManage = group.admin && member && !person.me, busy, actions) }
                    }
                    if (present.size <= 1) Hint(tr("В группе пока только вы."), Modifier.padding(horizontal = 16.dp, vertical = 8.dp))
                }
            }
            if (details.invited.isNotEmpty()) {
                item { Section(tr("Приглашены")) }
                item {
                    Card {
                        details.invited.forEach { invite ->
                            Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                                Text(invite.name, Modifier.weight(1f))
                                TextButton(enabled = !busy, onClick = { actions.cancelGroupInvite(invite.dialogKey) }) { Text(tr("Отозвать")) }
                            }
                        }
                    }
                }
            }
            if (group.admin && member) item {
                Spacer(Modifier.height(12.dp))
                Card { Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(tr("Показывать новичкам историю"))
                        Hint(tr("Тот, кто вступит, получит недавние сообщения группы."))
                    }
                    Switch(group.newcomerHistory, enabled = !busy, onCheckedChange = actions::setNewcomerHistory)
                } }
            }
            item {
                Column(Modifier.padding(horizontal = 8.dp, vertical = 8.dp)) {
                    if (soleAdmin && member) Hint(tr("Чтобы выйти, сначала сделайте админом кого-то из участников (меню у его имени). Или удалите группу для всех."),
                        Modifier.padding(horizontal = 8.dp))
                    TextButton(enabled = !busy && !(soleAdmin && member), onClick = { leaving = false }) {
                        Text(if (member) tr("Выйти из группы") else tr("Удалить переписку"), color = MaterialTheme.colorScheme.error)
                    }
                    if (group.admin && member) TextButton(enabled = !busy, onClick = { leaving = true }) {
                        Text(tr("Удалить группу для всех"), color = MaterialTheme.colorScheme.error)
                    }
                }
            }
        }
    }
}

@Composable
private fun Card(content: @Composable ColumnScope.() -> Unit) =
    Surface(Modifier.fillMaxWidth().padding(horizontal = 16.dp), shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.fillMaxWidth().padding(vertical = 6.dp), content = content)
    }

@Composable
private fun Section(title: String) {
    Text(title, Modifier.padding(start = 22.dp, top = 12.dp, bottom = 4.dp),
        style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
}

@Composable
private fun MemberRow(person: Member, canManage: Boolean, busy: Boolean, actions: UiActions) {
    var menu by remember { mutableStateOf(false) }
    var removing by remember { mutableStateOf(false) }
    if (removing) AlertDialog(
        onDismissRequest = { removing = false },
        title = { Text(tr("Удалить {0} из группы?", person.name)) },
        confirmButton = { TextButton(enabled = !busy, onClick = { actions.removeMember(person); removing = false }) {
            Text(tr("Удалить"), color = MaterialTheme.colorScheme.error) } },
        dismissButton = { TextButton(onClick = { removing = false }) { Text(tr("Отмена")) } },
    )
    Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
        verticalAlignment = Alignment.CenterVertically) {
        Avatar(person.name, person.seed, 40.dp, person.avatar)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Text(if (person.me) tr("{0} (вы)", person.name) else person.name)
            if (person.admin) Hint(tr("админ"))
        }
        if (canManage) Box {
            IconButton(enabled = !busy, onClick = { menu = true }) { Icon(Icons.Default.MoreVert, tr("Действия с участником")) }
            DropdownMenu(menu, { menu = false }) {
                DropdownMenuItem(text = { Text(if (person.admin) tr("Снять права админа") else tr("Сделать админом")) },
                    onClick = { menu = false; actions.setAdmin(person, !person.admin) })
                DropdownMenuItem(text = { Text(tr("Удалить из группы"), color = MaterialTheme.colorScheme.error) },
                    onClick = { menu = false; removing = true })
            }
        }
    }
}

/** The core keeps a group's name within 128 bytes of UTF-8. */
private fun groupName(text: String): String {
    var end = 0
    var bytes = 0
    while (end < text.length) {
        val next = text.offsetByCodePoints(end, 1)
        bytes += text.substring(end, next).toByteArray().size
        if (bytes > 128) break
        end = next
    }
    return text.substring(0, end)
}

internal fun participants(count: Int): String = counted(count, "участник", "участника", "участников")

