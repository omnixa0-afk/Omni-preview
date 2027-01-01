package org.omni.android

import android.app.Application
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.widget.Toast
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import org.omni.android.core.*
import org.omni.android.ui.*

/** UI state for the shared profile. No secrets in saved state. */
class OmniModel(app: Application) : AndroidViewModel(app), UiActions {
    private val session = app as OmniApplication
    private val core = session.core
    private var pendingRoute: String? = null
    private val preferences = app.getSharedPreferences("appearance", 0)
    private val initialTheme = ThemeMode.entries.find { it.name == preferences.getString("theme", null) }
    private val mutable = MutableStateFlow(UiState(theme = initialTheme ?: ThemeMode.SYSTEM))
    val state = mutable.asStateFlow()
    private var screen: UiState
        get() = mutable.value
        set(value) { mutable.value = value }

    private val operations = session.operations
    private val drafts = mutableMapOf<String, String>()
    private val replies = mutableMapOf<String, Quote>()
    /** Members chosen in the list of names, by chat; they go with the message if their name is still in it. */
    private val mentions = mutableMapOf<String, List<Member>>()
    private var lastPage: List<Message>? = null
    private var lastDeleted: Set<String> = emptySet()
    private var pendingName = ""
    private var foreground = false
    private var cleared = false
    private var refresh: Job? = null
    private var backupFile: java.io.File? = null
    private var suspendNetwork: Job? = null
    private var inviteGeneration = 0

    init {
        session.unsent = { drafts.values.any { it.isNotBlank() } || screen.documents.isNotEmpty() }
        retry()
    }

    override fun retry() {
        if (screen.busy) return
        screen = screen.copy(loading = !session.parked, busy = true, startupError = null)
        viewModelScope.launch {
            operations.withLock {
                try {
                    val profile = core.open()
                    val closed = if (profile == null) core.closedProfile() else null
                    session.parked = false
                    // Keep the one-time backup screen until the user confirms it.
                    screen = screen.copy(profile = profile.takeIf { screen.phrase == null }, closed = closed,
                        loading = false, busy = false)
                    observe()
                } catch (e: IllegalStateException) {
                    if (e is CancellationException) throw e
                    screen = screen.copy(loading = false, busy = false, startupError = e.message)
                }
            }
        }
    }

    /** For the open chat: left meanwhile, there is nothing to do it to. */
    private fun act(block: suspend () -> Unit) {
        val selectedKey = screen.dialogKey
        settle { if (selectedKey == screen.dialogKey) block() }
    }

    /** What was asked for is done though the chat, or the app, is left meanwhile: [block] names its chat itself. */
    private fun settle(block: suspend () -> Unit) {
        if (screen.busy) return
        screen = screen.copy(busy = true, notice = null)
        session.finish {
            try {
                operations.withLock {
                    block()
                }
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                failed(e)
            } finally {
                screen = screen.copy(busy = false)
            }
        }
    }

    override fun create(name: String) = act {
        val phrase = core.prepare()
        pendingName = name
        screen = screen.copy(phrase = phrase)
    }

    override fun cancelRecovery() {
        if (screen.busy) return
        pendingName = ""
        screen = screen.copy(phrase = null, notice = null)
    }

    override fun restore(name: String, phrase: String) = act {
        val restored = core.restore(name, phrase)
        screen = screen.copy(profile = restored)
        observe()
    }

    override fun finishRecovery() = act {
        val profile = core.restore(pendingName, screen.phrase ?: return@act, new = true)
        pendingName = ""
        screen = screen.copy(profile = profile, phrase = null)
        observe()
    }

    /** Open the core again if needed and show its profile as it is; a failure offers «Повторить». */
    private suspend fun reread() {
        try {
            val profile = core.open()
            screen = screen.copy(profile = profile, closed = if (profile == null) core.closedProfile() else null,
                startupError = null)
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            screen = screen.copy(profile = null, startupError = e.message)
        }
    }

    /** A read for the settings screen: not an action, so it neither waits for one nor blocks the screen. */
    override fun readFindable() {
        viewModelScope.launch {
            try {
                val findable = operations.withLock { core.findable() }
                screen = screen.copy(findable = findable)
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
            }
        }
    }

    override fun setFindable(value: Findable) = act {
        try {
            core.setFindable(value)
        } finally {
            screen = screen.copy(findable = core.findable())
        }
        screen = screen.copy(notice = tr("Изменится через пару минут."))
    }

    override fun searchByName(query: String) = act {
        screen = screen.copy(search = null)
        core.startMesh(session.internet.value)
        screen = screen.copy(search = core.searchByName(query.trim()))
    }

    override fun clearSearch() {
        screen = screen.copy(search = null)
    }

    override fun addFound(person: FoundPerson) = act {
        core.startMesh(session.internet.value)
        core.findByOmniId(person.omniId, person.name)
        val search = screen.search
        screen = screen.copy(
            notice = tr("«{0}» получит заявку, как только поднимется связь.", person.name),
            search = search?.copy(people = search.people.map { if (it.omniId == person.omniId) it.copy(isContact = true) else it }),
        )
        refreshLists()
    }

    override fun unlock(phrase: String) = act {
        val profile = core.unlock(phrase)
        screen = screen.copy(profile = profile, closed = null)
        observe()
    }

    override fun prepareLeaving(kind: Leaving) = act {
        screen = screen.copy(danger = core.prepareLeaving(kind))
    }

    override fun dismissLeaving() {
        screen = screen.copy(danger = null)
    }

    override fun confirmLeaving() = act {
        val danger = screen.danger ?: return@act
        screen = screen.copy(danger = null)
        refresh?.cancel()
        try {
            core.leave(danger)
        } catch (e: IllegalStateException) {
            // The core may have left already: show what is true now.
            reread()
            observe()
            throw e
        }
        // Nothing is left to deliver in the background, and no notification of the profile stays.
        session.setDelivery(false)
        drafts.clear()
        replies.clear()
        mentions.clear()
        lastPage = null
        lastDeleted = emptySet()
        val closed = core.closedProfile()
        screen = UiState(
            loading = false, busy = true, theme = screen.theme, closed = closed,
            notice = if (danger.kind == Leaving.DELETE) tr("Профиль удалён с этого телефона.") else tr("Вы вышли из профиля."),
        )
    }

    /** The account took this phone back and the core erased the profile: back to the start, as after deleting it. */
    private fun takenBack() {
        session.setDelivery(false)
        drafts.clear()
        replies.clear()
        mentions.clear()
        lastPage = null
        lastDeleted = emptySet()
        screen = UiState(loading = false, theme = screen.theme, takenBack = true)
        refresh?.cancel()
    }

    override fun closeTakenBack() {
        screen = screen.copy(takenBack = false)
    }

    override fun showPhrase() = act {
        screen = when (val access = core.recoveryPhrase()) {
            is PhraseAccess.Shown -> screen.copy(shownPhrase = access.phrase)
            PhraseAccess.NeedsPhrase -> screen.copy(phraseReset = true)
        }
    }

    override fun resetProtection(phrase: String) = act {
        core.resetProtection(phrase)
        screen = screen.copy(phraseReset = false,
            notice = tr("Готово. Откройте фразу ещё раз — она снова закроется блокировкой экрана."))
    }

    override fun devicesSeen() {
        screen = screen.copy(newDevices = emptyList())
    }

    override fun needPhraseReset() {
        screen = screen.copy(phraseReset = true)
    }

    override fun cancelReset() {
        screen = screen.copy(phraseReset = false)
    }

    override fun hidePhrase() {
        screen = screen.copy(shownPhrase = null)
    }

    override fun exportBackup(uri: Uri) = act {
        core.exportBackup(uri)
        screen = screen.copy(notice = tr("Копия сохранена. Открыть её можно только фразой восстановления."))
    }

    override fun pickBackup(uri: Uri) = act {
        backupFile = core.stageBackup(uri)
        screen = screen.copy(backup = true)
    }

    override fun cancelBackup() {
        if (screen.busy) return
        core.dropBackup()
        backupFile = null
        screen = screen.copy(backup = false)
    }

    override fun importBackup(phrase: String) = act {
        val file = backupFile ?: return@act
        val profile = try {
            core.importBackup(file, phrase)
        } catch (e: IllegalStateException) {
            // A wrong phrase keeps the picked file for another try; a failed restore has used it up,
            // and the core may be closed or hold the restored profile: show what is true now.
            if (!file.exists()) {
                backupFile = null
                screen = screen.copy(backup = false)
                reread()
                observe()
            }
            throw e
        }
        backupFile = null
        screen = screen.copy(profile = profile, backup = false, notice = tr("Копия восстановлена."))
        observe()
    }

    override fun updateProfile(name: String, photo: Uri?, clearPhoto: Boolean) = act {
        if (name.isBlank()) return@act
        core.updateProfile(name, photo, clearPhoto)?.let { screen = screen.copy(profile = it) }
    }

    override fun setTheme(mode: ThemeMode) {
        screen = screen.copy(theme = mode)
        preferences.edit().putString("theme", mode.name).apply()
    }

    fun visible(value: Boolean) {
        foreground = value
        session.activity(value)
        suspendNetwork?.cancel()
        if (value) {
            if (session.parked) retry() else observe()
            screen.dialogKey?.let { session.notices.clear(it) }
        } else {
            refresh?.cancel()
            screen = screen.copy(shownPhrase = null)
            suspendNetwork = viewModelScope.launch {
                delay(15_000)
                if (!foreground) clearInvite()
            }
        }
    }

    fun openNotification(token: String?) {
        if (token == null) return
        pendingRoute = token
        if (foreground && screen.profile != null) {
            refresh?.cancel()
            observe()
        }
    }

    private fun observe() {
        if (!foreground || screen.profile == null) return
        session.calls.watch()
        if (refresh?.isActive == true) return
        refresh = viewModelScope.launch {
            var lastFailure: String? = null
            var lastLists = 0L
            var lastLink = 0L
            while (isActive) {
                val seen = session.data.value
                try {
                    operations.withLock {
                        if (lastLists == 0L) core.background(false)
                        val key = screen.dialogKey.takeIf { screen.card == null }
                        val now = android.os.SystemClock.elapsedRealtime()
                        if (key == null || lastLists == 0L || now - lastLists >= 10_000L) {
                            refreshLists()
                            lastLists = now
                        }
                        if (key != null) updateMessages(key)
                        core.startMesh(session.internet.value)
                        if (key != null && now - lastLink >= 3_000L) {
                            updateLink(key)
                            lastLink = now
                        }
                    }
                    lastFailure = null
                } catch (e: IllegalStateException) {
                    if (e is CancellationException) throw e
                    if (lastFailure != e.message) screen = screen.copy(notice = e.message)
                    lastFailure = e.message
                }
                if (lastFailure != null) {
                    delay(5_000)
                    continue
                }
                // The core says when there is something new ([OmniApplication.data]); what it does not
                // tell of (a link gone quiet, a day that turned) is found by looking now and then.
                val chat = (screen.dialogKey != null && screen.card == null) || screen.invite != null
                delay(if (chat) 1_000 else 2_000)
                withTimeoutOrNull(if (chat) 2_000 else 3_000) { session.data.first { it != seen } }
            }
        }
    }

    private suspend fun refreshLists() {
        if (core.takenBack()) {
            takenBack()
            return
        }
        // The core changes it too: the photo made small enough to send gets a new file, and another device
        // of ours may bring a new name or photo.
        core.profile()?.let { screen = screen.copy(profile = it) }
        val contacts = core.contacts()
        val chats = core.chats()
        val invites = core.groupInvites()
        val current = contacts.find { it.id == screen.dialogContact?.id } ?: screen.dialogContact
        val group = screen.dialogGroup?.let { open -> chats.find { it.group?.id == open.id }?.group ?: open }
        screen = screen.copy(contacts = contacts, chats = chats, dialogContact = current, dialogGroup = group,
            groupInvites = invites, dialogName = current?.name ?: group?.name ?: screen.dialogName)
        // «Добавлено устройство» must not wait for a visit to Settings: a badge on the tab, as on Windows.
        try {
            screen = screen.copy(online = core.online())
            screen = screen.copy(newDevices = core.ownDevices().filter { it.new && !it.revoked }.map { it.label })
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
        }
        // The group's screen follows the group: who joined, who was made an admin elsewhere.
        if (screen.groupDetails != null) readGroup()
        val route = pendingRoute
        if (route != null && foreground) {
            pendingRoute = null
            chats.find { session.notices.matches(it.dialogKey, route) }?.let { showChat(it) }
        }
    }

    override fun generateInvite() = act {
        val generation = ++inviteGeneration
        core.startMesh(session.internet.value)
        val token = core.invite()
        if (generation == inviteGeneration) screen = screen.copy(invite = token)
    }

    override fun clearInvite() {
        inviteGeneration++
        screen = screen.copy(invite = null)
    }

    override fun acceptInvite(token: String, onSuccess: () -> Unit) = act {
        core.startMesh(session.internet.value)
        core.acceptInvite(token)
        onSuccess()
        screen = screen.copy(notice = tr("Код принят, соединяемся. Не получится за минуту — введите его ещё раз."))
        refreshLists()
    }

    override fun findByOmniId(omniId: String, name: String, onSuccess: () -> Unit) = act {
        core.startMesh(session.internet.value)
        core.findByOmniId(omniId, name)
        onSuccess()
        screen = screen.copy(notice = tr("Заявка отправлена. Ожидаем подтверждения контакта."))
        refreshLists()
    }

    override fun approve(id: String) = act { core.approve(id); refreshLists() }
    override fun decline(id: String) = act { core.decline(id); refreshLists() }

    override fun openCard(id: String) = act {
        val key = screen.dialogKey
        val card = core.card(id)
        if (screen.dialogKey == key) screen = screen.copy(card = card)
    }

    override fun closeCard() { screen = screen.copy(card = null) }

    override fun rename(name: String) = act {
        val id = screen.card?.contact?.id ?: return@act
        core.rename(id, name)
        val updated = core.card(id)
        if (screen.card?.contact?.id == id) screen = screen.copy(card = updated)
        refreshLists()
    }

    override fun myVerification(copy: (String) -> Unit) = act {
        val card = screen.card ?: return@act
        val data = core.myVerification()
        if (foreground && screen.card == card) copy(data)
    }

    override fun verify(data: String) = act {
        val card = screen.card ?: return@act
        val id = card.contact.id
        val fresh = core.card(id, verify = true)
        check(fresh.number == card.number && fresh.fingerprint == card.fingerprint) {
            tr("Ключ изменился. Откройте контакт заново.")
        }
        core.verify(fresh, data)
        val updated = core.card(id)
        if (screen.card == card) screen = screen.copy(card = updated, notice = tr("Ключи сверены"))
    }

    override fun removeContact(block: Boolean) = act {
        val contact = screen.card?.contact ?: return@act
        core.remove(contact.id, block)
        val key = screen.dialogKey ?: contact.dialogKey
        if (key != null) {
            drafts.remove(key)
            replies.remove(key)
            mentions.remove(key)
            session.notices.clear(key)
        }
        closeCard()
        closeChat()
        refreshLists()
    }

    override fun startChat(contact: Contact) = act {
        if (screen.dialogContact?.id == contact.id) closeCard()
        else showChat(contact.dialogKey ?: core.startChat(contact.id), contact, null)
    }

    override fun openChat(chat: Chat) = act { showChat(chat) }

    private suspend fun showChat(chat: Chat) = showChat(chat.dialogKey, chat.contact, chat.group)

    private suspend fun showChat(key: String, contact: Contact?, group: GroupInfo?) {
        session.notices.clear(key)
        lastPage = null
        screen = screen.copy(
            dialogKey = key, dialogName = contact?.name ?: group?.name.orEmpty(), dialogLink = null,
            draft = drafts[key].orEmpty(), draftSet = screen.draftSet + 1,
            dialogContact = contact, dialogGroup = group, groupDetails = null, card = null, pinned = emptyList(),
            reply = replies[key], documents = emptyList(),
            messages = emptyList(), hasOlder = false, chatNotice = null, people = emptyList(),
        )
        updateMessages(key)
        try {
            screen = screen.copy(chatNotice = core.chatNotice(key))
            if (group?.status == "member") {
                val people = core.members(group.id).filter { it.status == "member" && !it.me && it.account.isNotEmpty() }
                if (screen.dialogKey == key) screen = screen.copy(people = people.distinctBy { it.account })
            }
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
        }
    }

    override fun muteChat(minutes: Int?) = act {
        val key = screen.dialogKey ?: return@act
        screen = screen.copy(chatNotice = core.muteChat(key, minutes))
    }

    override fun setChatSound(sound: String?) = act {
        val key = screen.dialogKey ?: return@act
        screen = screen.copy(chatNotice = core.setChatSound(key, sound))
    }

    private suspend fun updateMessages(key: String, changedId: String? = null) {
        // Pins and remote deletions can change without advancing the message cursor.
        val changes = core.changes(key)
        if (screen.dialogKey != key || !foreground) return
        if (screen.pinned != changes.pinned) screen = screen.copy(pinned = changes.pinned)
        if (replies[key]?.id in changes.deleted) {
            replies.remove(key)
            screen = screen.copy(reply = null)
        }
        val page = core.messages(key)
        val current = screen
        if (current.dialogKey != key || !foreground) return
        val old = current.messages
        val unread = current.chats.any { it.dialogKey == key && it.unread > 0 }
        // A cached tail is the identical list instance. Don't copy older pages on each poll.
        if (lastPage === page && !unread && changedId == null && lastDeleted == changes.deleted) return
        val overlap = if (page.isEmpty()) -1 else old.indexOfFirst { it.id == page.first().id }
        val keepOlder = overlap > 0 && page.size == OmniCore.PAGE_SIZE
        val merged = if (keepOlder) {
            val older = old.take(overlap).toMutableList()
            for (target in setOfNotNull(changedId, core.changedMessageId(key), core.changedAttachmentId(key))) {
                val index = older.indexOfFirst { it.id == target }
                if (index < 0) continue
                val refreshed = core.messages(key, old[index + 1]).lastOrNull { it.id == target }
                if (screen.dialogKey != key || !foreground) return
                if (refreshed != null) older[index] = refreshed
            }
            older + page
        } else page
        val visible = if (changes.deleted.isEmpty()) merged else merged.filterNot { it.id in changes.deleted }
        lastPage = page
        lastDeleted = changes.deleted
        if (visible != old) {
            screen = screen.copy(
                messages = visible,
                hasOlder = if (keepOlder) current.hasOlder else page.size == OmniCore.PAGE_SIZE,
            )
        }
        if (unread || (visible.lastOrNull()?.outgoing == false && visible.last().id != old.lastOrNull()?.id)) {
            core.markRead(key)
            screen = screen.copy(chats = screen.chats.map { if (it.dialogKey == key) it.copy(unread = 0) else it })
        }
    }

    private suspend fun updateLink(key: String) {
        val account = screen.dialogContact?.accountId
        // The header line is a hint: a failed read must not raise a notice or slow the chat.
        val link = try {
            account?.let { core.link(it) }
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            null
        }
        if (screen.dialogKey == key && screen.dialogLink != link) screen = screen.copy(dialogLink = link)
    }

    override fun closeChat() {
        lastPage = null
        screen = screen.copy(
            dialogContact = null, dialogGroup = null, groupDetails = null, pinned = emptyList(),
            dialogKey = null, dialogName = "", dialogLink = null, messages = emptyList(), hasOlder = false,
            draft = "", draftSet = screen.draftSet + 1, reply = null, documents = emptyList(),
            chatNotice = null,
        )
    }

    // Groups.

    override fun createGroup(name: String, dialogKeys: List<String>) = act {
        val group = core.createGroup(name)
        refreshLists()
        showChat(group.dialogKey, null, screen.chats.find { it.group?.id == group.id }?.group ?: group)
        // The group is there whatever happens to the invitations; a failed one says so on its own.
        if (dialogKeys.isNotEmpty()) core.inviteToGroup(group.id, dialogKeys)
    }

    override fun answerGroupInvite(invite: GroupInvite, accept: Boolean) = act {
        core.answerGroupInvite(invite.groupId, accept)
        refreshLists()
        screen = screen.copy(notice = if (accept) tr("Ждём, пока группа вас примет: нужен кто-то из участников в сети.") else null)
    }

    override fun openGroup() = act { readGroup() }

    private suspend fun readGroup() {
        val group = screen.dialogGroup ?: return
        val details = GroupDetails(core.members(group.id), core.sentInvites(group.id))
        if (screen.dialogGroup?.id == group.id) screen = screen.copy(groupDetails = details)
    }

    override fun closeGroup() { screen = screen.copy(groupDetails = null) }

    override fun inviteToGroup(dialogKeys: List<String>) = act {
        val group = screen.dialogGroup ?: return@act
        core.inviteToGroup(group.id, dialogKeys)
        readGroup()
        screen = screen.copy(notice = tr("Приглашение отправлено. Контакт войдёт, когда примет его."))
    }

    override fun cancelGroupInvite(dialogKey: String) = act {
        val group = screen.dialogGroup ?: return@act
        core.cancelGroupInvite(group.id, dialogKey)
        readGroup()
    }

    override fun renameGroup(name: String) = act {
        val group = screen.dialogGroup ?: return@act
        core.renameGroup(group.id, name)
        refreshLists()
    }

    override fun setGroupPhoto(photo: Uri?) = act {
        val group = screen.dialogGroup ?: return@act
        core.setGroupPhoto(group.id, photo)
        refreshLists()
    }

    override fun setAdmin(member: Member, admin: Boolean) = act {
        val group = screen.dialogGroup ?: return@act
        core.setAdmin(group.id, member.pub, admin)
        readGroup()
    }

    override fun removeMember(member: Member) = act {
        val group = screen.dialogGroup ?: return@act
        core.removeMember(group.id, member.pub)
        readGroup()
    }

    override fun setNewcomerHistory(on: Boolean) = act {
        val group = screen.dialogGroup ?: return@act
        core.setNewcomerHistory(group.id, on)
        refreshLists()
    }

    /** Leave, and the chat goes from this phone; an admin may delete the group for everyone instead. */
    override fun leaveGroup(forEveryone: Boolean) = act {
        val group = screen.dialogGroup ?: return@act
        if (forEveryone) core.deleteGroup(group.id) else core.leaveGroup(group.id)
        drafts.remove(group.dialogKey)
        replies.remove(group.dialogKey)
        closeChat()
        refreshLists()
    }

    override fun loadOlder() = act {
        val key = screen.dialogKey ?: return@act
        val first = screen.messages.firstOrNull() ?: return@act
        val page = core.messages(key, first)
        if (screen.dialogKey == key) {
            screen = screen.copy(messages = page + screen.messages, hasOlder = page.size == OmniCore.PAGE_SIZE)
        }
    }

    override fun mention(member: Member) {
        val key = screen.dialogKey ?: return
        val start = naming(screen.draft) ?: return
        mentions[key] = mentions[key].orEmpty() + member
        setDraft(screen.draft.take(start) + "@${member.name} ")
    }

    override fun editDraft(text: String) {
        val key = screen.dialogKey ?: return
        if (text.isEmpty()) drafts.remove(key) else drafts[key] = text
        screen = screen.copy(draft = text)
    }

    private fun setDraft(text: String) {
        editDraft(text)
        screen = screen.copy(draftSet = screen.draftSet + 1)
    }

    override fun replyTo(message: Message?) {
        val key = screen.dialogKey ?: return
        if (screen.busy) return
        val quote = message?.let { Quote(it.id, it.outgoing, it.text.take(256)) }
        if (quote == null) replies.remove(key) else replies[key] = quote
        screen = screen.copy(reply = quote)
    }

    override fun react(message: Message, emoji: String) = act {
        val key = screen.dialogKey ?: return@act
        val current = screen.messages.find { it.id == message.id } ?: return@act
        core.react(message.id, if (current.reactions.any { it.mine && it.emoji == emoji }) "" else emoji)
        updateMessages(key, message.id)
    }

    override fun pin(id: String, pinned: Boolean) = act {
        val key = screen.dialogKey ?: return@act
        if (screen.messages.none { it.id == id && !it.isCall } && screen.pinned.none { it.id == id }) return@act
        core.pin(id, pinned)
        updateMessages(key)
    }

    override fun deleteMessages(ids: List<String>, everyone: Boolean) {
        val key = screen.dialogKey ?: return
        val messages = screen.messages.filter { it.id in ids && !it.isCall }
        if (everyone && messages.any { !it.outgoing }) return
        settle {
            try {
                messages.forEach { core.deleteMessage(it.id, everyone) }
            } finally {
                if (screen.dialogKey == key) updateMessages(key)
            }
            refreshLists()
        }
    }

    override fun forward(ids: List<String>, key: String) {
        val messages = screen.messages.filter { it.id in ids && !it.isCall }
        settle {
            check(screen.chats.any { it.dialogKey == key }) { tr("Чат недоступен") }
            core.forward(key, messages)
            screen = screen.copy(notice = tr("Сообщение переслано"))
            if (screen.dialogKey == key) updateMessages(key)
            refreshLists()
        }
    }

    override fun pickDocuments(uris: List<Uri>, asFiles: Boolean) = act {
        val key = screen.dialogKey ?: return@act
        val picked = uris.map { core.describe(it, asFiles) }
        if (screen.dialogKey != key) return@act
        screen = screen.copy(documents = (screen.documents + picked).distinctBy { it.uri })
    }

    override fun sendMedia(uris: List<Uri>, caption: String) = act {
        val key = screen.dialogKey ?: return@act
        val picked = uris.map { core.describe(it, asFile = false) }
        if (screen.dialogKey != key) return@act
        // With what was already waiting above the field.
        sendDocuments(key, (screen.documents + picked).distinctBy { it.uri }, caption)
    }

    override fun dropDocument(document: PickedDocument) {
        screen = screen.copy(documents = screen.documents - document)
    }

    /** Another app's «Поделиться»: a chat is asked for, then its composer gets the files and the text. */
    fun share(uris: List<Uri>, text: String) {
        if (uris.isNotEmpty() || text.isNotBlank()) screen = screen.copy(shared = Shared(uris, text))
    }

    override fun shareInto(key: String?) {
        val shared = screen.shared ?: return
        if (key == null) {
            screen = screen.copy(shared = null)
            return
        }
        act {
            val chat = checkNotNull(screen.chats.find { it.dialogKey == key }) { tr("Чат недоступен") }
            val picked = shared.uris.map { core.describe(it, asFile = false) }
            showChat(chat)
            if (shared.text.isNotBlank()) setDraft(listOf(screen.draft, shared.text).filter { it.isNotBlank() }.joinToString("\n"))
            screen = screen.copy(shared = null, documents = picked)
        }
    }

    override fun transfer(id: String, action: Transfer) = act {
        val key = screen.dialogKey ?: return@act
        val file = screen.messages.find { it.id == id }?.attachment ?: return@act
        if (action == Transfer.DOWNLOAD && file.size > getApplication<Application>().noBackupFilesDir.usableSpace) {
            screen = screen.copy(notice = tr("Недостаточно места на устройстве."))
            return@act
        }
        core.transfer(id, action, file.kind != null)
        updateMessages(key, id)
    }

    override fun saveToPhone(id: String) {
        val file = screen.messages.find { it.id == id }?.attachment?.takeIf { it.local } ?: return
        viewModelScope.launch {
            screen = screen.copy(notice = try {
                core.saveToPhone(id, file)
                if (file.shown || file.kind == "video_note") tr("Сохранено в галерею") else tr("Сохранено в загрузки")
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                e.message
            })
        }
    }

    override suspend fun openMedia(id: String): MediaFile? {
        // What is not here yet is played as it comes: the download has to be under way for that.
        val message = screen.messages.find { it.id == id }
        val action = message?.attachment?.next(message.outgoing)
        if (action == Transfer.DOWNLOAD || action == Transfer.RESUME) try {
            operations.withLock { core.transfer(id, action, shown = true) }
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            return null
        }
        return core.openMedia(id)
    }

    override suspend fun readAvatar(path: String): ByteArray? = core.avatarBytes(path)

    override fun sendVoice(recording: ParcelFileDescriptor, waveform: ByteArray, sent: () -> Unit) =
        sendRecording(recording, sent) { key, file, reply -> core.sendVoice(key, file, waveform, reply) }

    override fun sendVideoNote(recording: ParcelFileDescriptor, sent: () -> Unit) =
        sendRecording(recording, sent) { key, file, reply -> core.sendVideoNote(key, file, reply) }

    private fun sendRecording(recording: ParcelFileDescriptor, sent: () -> Unit,
                              send: suspend (String, ParcelFileDescriptor, String?) -> Unit) {
        val key = screen.dialogKey ?: return
        if (screen.busy) return
        // Our own hold on it: leaving the chat drops the recorder's.
        val file = try {
            recording.dup()
        } catch (_: java.io.IOException) {
            screen = screen.copy(notice = tr("Запись недоступна"))
            return
        }
        val reply = replies[key]?.id
        settle {
            file.use { send(key, it, reply) }
            sent()
            sent(key)
        }
    }

    private suspend fun sent(key: String) {
        replies.remove(key)
        if (screen.dialogKey == key) {
            screen = screen.copy(reply = null)
            updateMessages(key)
        }
        refreshLists()
    }

    override fun send() {
        val key = screen.dialogKey ?: return
        val text = screen.draft
        val documents = screen.documents
        if (documents.isNotEmpty()) return sendDocuments(key, documents, text)
        if (text.isBlank()) return
        val reply = replies[key]?.id
        settle {
            core.send(key, text, reply, mentions[key].orEmpty().filter { "@${it.name}" in text }.map { it.account })
            mentions.remove(key)
            if (drafts[key] == text) {
                if (screen.dialogKey == key) setDraft("") else drafts.remove(key)
            }
            sent(key)
        }
    }

    /** A large file takes a while to be taken in: the chat stays usable, and leaving it or the app does not stop this. */
    private fun sendDocuments(key: String, documents: List<PickedDocument>, text: String) {
        if (key in screen.sending) return
        val reply = replies[key]
        drafts.remove(key)
        replies.remove(key)
        screen = screen.copy(documents = emptyList(), draft = "", draftSet = screen.draftSet + 1, reply = null,
            sending = screen.sending + (key to 0f))
        session.finish {
            try {
                val left = core.sendDocuments(key, documents, text, reply?.id) { screen = screen.copy(sending = screen.sending + (key to it)) }
                if (left.isNotEmpty()) {
                    // The text went with the first file; the files that did not go come back.
                    screen = screen.copy(notice = tr("Отправлено {0} из {1}. Остальные файлы остались в поле ввода.", documents.size - left.size, documents.size))
                    if (screen.dialogKey == key) screen = screen.copy(documents = (left + screen.documents).distinctBy { it.uri })
                }
                operations.withLock {
                    if (screen.dialogKey == key) updateMessages(key)
                    refreshLists()
                }
            } catch (e: IllegalStateException) {
                if (e is CancellationException) throw e
                // Nothing was sent: everything goes back to where it was typed.
                if (text.isNotBlank() && key !in drafts) drafts[key] = text
                if (reply != null && key !in replies) replies[key] = reply
                failed(e)
                if (screen.dialogKey == key) screen = screen.copy(draft = drafts[key].orEmpty(), draftSet = screen.draftSet + 1, reply = replies[key],
                    documents = (documents + screen.documents).distinctBy { it.uri })
            } finally {
                screen = screen.copy(sending = screen.sending - key)
            }
        }
    }

    override fun dismissNotice() { screen = screen.copy(notice = null) }

    /** Said on the screen, or over the others when it is gone. */
    private fun failed(e: IllegalStateException) {
        screen = screen.copy(notice = e.message)
        if (cleared) Toast.makeText(session, e.message, Toast.LENGTH_LONG).show()
    }

    override fun onCleared() {
        cleared = true
        session.unsent = { false }
    }
}
