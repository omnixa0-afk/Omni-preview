package org.omni.android.ui

import org.omni.android.core.Chat
import org.omni.android.core.GroupInfo
import org.omni.android.core.GroupInvite
import org.omni.android.core.Member
import org.omni.android.core.SentInvite
import org.omni.android.core.Card
import org.omni.android.core.Contact
import org.omni.android.core.MediaFile
import org.omni.android.core.Message
import org.omni.android.core.Profile
import org.omni.android.core.Danger
import org.omni.android.core.Leaving
import org.omni.android.core.Findable
import org.omni.android.core.FoundPerson
import org.omni.android.core.NameSearch
import org.omni.android.core.ChatNotice
import org.omni.android.core.Quote
import org.omni.android.core.PickedDocument
import org.omni.android.core.Transfer
import android.net.Uri

enum class ThemeMode { SYSTEM, LIGHT, DARK, AMOLED }

/** Keep only in memory. The recovery phrase and invitation must never reach saved state. */
data class UiState(
    val loading: Boolean = true,
    val busy: Boolean = false,
    val profile: Profile? = null,
    val phrase: String? = null,
    /** The name of the signed-out profile waiting for its phrase. */
    val closed: String? = null,
    /** Sign-out or delete, waiting for the user's confirmation. */
    val danger: Danger? = null,
    /** A backup file was picked and waits for its phrase. */
    val backup: Boolean = false,
    /** The phrase shown from settings after the screen lock; never saved. */
    val shownPhrase: String? = null,
    /** The screen-lock key is gone: the phrase must protect the profile anew. */
    val phraseReset: Boolean = false,
    /** «Кто может вас найти», as the core keeps it; null until read. */
    val findable: Findable? = null,
    /** The last search by name on the add-contact screen. */
    val search: NameSearch? = null,
    /** The open chat's notifications. */
    val chatNotice: ChatNotice? = null,
    val theme: ThemeMode = ThemeMode.SYSTEM,
    val chats: List<Chat> = emptyList(),
    val contacts: List<Contact> = emptyList(),
    val card: Card? = null,
    val dialogContact: Contact? = null,
    /** The open chat is this group's. */
    val dialogGroup: GroupInfo? = null,
    /** Invitations into groups waiting for an answer, or joining. */
    val groupInvites: List<GroupInvite> = emptyList(),
    /** The open group's own screen: its people and the invitations out. */
    val groupDetails: GroupDetails? = null,
    /** Devices of the account that appeared and the owner has not seen («Добавлено устройство»). */
    val newDevices: List<String> = emptyList(),
    /** The account took this phone back and the profile was erased: said until the user closes it. */
    val takenBack: Boolean = false,
    val pinned: List<Quote> = emptyList(),
    /** The contacts, by account, that are online now, and how they are reached. */
    val online: Map<String, org.omni.android.core.Presence> = emptyMap(),
    val dialogKey: String? = null,
    val dialogName: String = "",
    val dialogLink: org.omni.android.core.LinkLine? = null,
    val messages: List<Message> = emptyList(), // oldest first
    val hasOlder: Boolean = false,
    val draft: String = "",
    /** Grows when something other than typing sets [draft]: another chat, a name picked, a message sent. */
    val draftSet: Int = 0,
    /** Whom `@` can name in the open group. */
    val people: List<Member> = emptyList(),
    val reply: Quote? = null,
    /** Files that go with the next message. */
    val documents: List<PickedDocument> = emptyList(),
    /** Files on their way into the core, by chat: how much of them is in. */
    val sending: Map<String, Float> = emptyMap(),
    /** What another app handed over, waiting for a chat. */
    val shared: Shared? = null,
    val invite: String? = null,
    val notice: String? = null,
    val startupError: String? = null,
) {
    override fun toString() = "UiState(loading=$loading, busy=$busy, theme=$theme)"
}

interface UiActions : AccountActions {
    fun retry()
    fun closeTakenBack()
    fun restore(name: String, phrase: String)
    fun create(name: String)
    fun finishRecovery()
    fun cancelRecovery()
    fun unlock(phrase: String)
    fun confirmLeaving()
    fun dismissLeaving()
    fun pickBackup(uri: Uri)
    fun importBackup(phrase: String)
    fun cancelBackup()
    fun searchByName(query: String)
    fun clearSearch()
    fun addFound(person: FoundPerson)
    fun muteChat(minutes: Int?)
    fun setChatSound(sound: String?)
    fun setTheme(mode: ThemeMode)
    fun updateProfile(name: String, photo: Uri?, clearPhoto: Boolean)
    fun generateInvite()
    fun clearInvite()
    fun acceptInvite(token: String, onSuccess: () -> Unit)
    fun findByOmniId(omniId: String, name: String, onSuccess: () -> Unit)
    fun approve(id: String)
    fun decline(id: String)
    fun openCard(id: String)
    fun closeCard()
    fun rename(name: String)
    fun removeContact(block: Boolean)
    fun verify(data: String)
    fun myVerification(copy: (String) -> Unit)
    fun pin(id: String, pinned: Boolean)
    fun deleteMessages(ids: List<String>, everyone: Boolean)
    fun forward(ids: List<String>, key: String)
    fun startChat(contact: Contact)
    fun openChat(chat: Chat)
    fun closeChat()
    fun loadOlder()
    fun editDraft(text: String)
    /** Name [member] where the draft ends with the start of a name. */
    fun mention(member: Member)
    fun pickDocuments(uris: List<Uri>, asFiles: Boolean)
    /** Pictures and videos chosen in the gallery go at once, with [caption]. */
    fun sendMedia(uris: List<Uri>, caption: String)
    fun dropDocument(document: PickedDocument)
    fun shareInto(key: String?)
    suspend fun openMedia(id: String): MediaFile?
    suspend fun readAvatar(path: String): ByteArray?
    fun sendVoice(recording: android.os.ParcelFileDescriptor, waveform: ByteArray, sent: () -> Unit)
    fun sendVideoNote(recording: android.os.ParcelFileDescriptor, sent: () -> Unit)
    fun transfer(id: String, action: Transfer)
    fun saveToPhone(id: String)
    fun replyTo(message: Message?)
    fun react(message: Message, emoji: String)
    fun send()
    fun dismissNotice()
    fun createGroup(name: String, dialogKeys: List<String>)
    fun answerGroupInvite(invite: GroupInvite, accept: Boolean)
    fun openGroup()
    fun closeGroup()
    fun inviteToGroup(dialogKeys: List<String>)
    fun cancelGroupInvite(dialogKey: String)
    fun renameGroup(name: String)
    fun setGroupPhoto(photo: Uri?)
    fun setAdmin(member: Member, admin: Boolean)
    fun removeMember(member: Member)
    fun setNewcomerHistory(on: Boolean)
    fun leaveGroup(forEveryone: Boolean)
}

data class Shared(val uris: List<Uri>, val text: String)

data class GroupDetails(val members: List<Member>, val invited: List<SentInvite>)
