package org.omni.android.core

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.util.Base64
import java.io.File
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener

data class Profile(val name: String, val id: String, val account: String, val avatar: AvatarSource? = null)
/** A mailbox (rendezvous courier): `kind` ntfy · nostr · dht; `mode` publish_read · read · off. */
data class Courier(
    val id: Long, val url: String, val kind: String, val source: String, val mode: String,
    val pooled: Boolean, val status: String, val detail: String, val ageSecs: Long?,
)
/** A network entry node or relay; `status` online · offline · mesh_off · hint. */
data class NetNode(
    val id: Long, val address: String?, val label: String, val source: String, val status: String,
    val shared: Boolean, val bundle: String?, val bundleVersion: Long?,
)
data class PublicRelay(
    val nodeId: String, val name: String, val udp: List<String>, val tcp: List<String>,
    val load: String, val senioritySecs: Long, val foundOn: List<String>,
)
/** `status` found · nobody · unreachable. */
data class RelaySearch(val status: String, val answered: List<String>, val relays: List<PublicRelay>)
data class PinnedRelay(
    val nodeId: String, val name: String, val udp: String, val tcp: String?, val always: Boolean,
    val keepAddressHidden: Boolean,
)
data class PinState(val relay: PinnedRelay?, val linked: Boolean, val lostSecs: Long?)
data class Waiting(val dialogKey: String, val pending: Int, val failed: Int)
/** This node and the messages that wait: what «Состояние» says. `node` is the core's connectivity kind. */
data class Health(
    val node: String, val contacts: Int, val linked: Int, val waiting: Int, val failed: Int,
    val byChat: List<Waiting>,
)
enum class Leaving { SIGN_OUT, DELETE }
/** The phrase, or: the screen-lock key is gone, and the phrase must protect the profile anew. */
sealed interface PhraseAccess {
    data class Shown(val phrase: String) : PhraseAccess
    data object NeedsPhrase : PhraseAccess
}
/** «Кто может вас найти»: by Omni-ID, and by name (only while findable by Omni-ID: a name leads to it). */
data class Findable(val byId: Boolean, val byName: Boolean)
/** One person who published a name; the photo is the small JPEG of their beacon. */
data class FoundPerson(val omniId: String, val name: String, val photo: ByteArray?,
    val isContact: Boolean, val isSelf: Boolean)
/** `found` · `nobody` · `unreachable` (no courier answered) · `too_short`. */
data class NameSearch(val query: String, val status: String, val people: List<FoundPerson>)
/** What signing out or deleting the profile does, as the core words it, and its confirmation. */
data class Danger(val kind: Leaving, val title: String, val summary: String,
    val consequences: List<String>, val token: String?)
/** One message notification as the core prepared it under the profile's preview setting. */
data class Note(val key: String, val sound: String?, val title: String, val text: String?)
/** One chat's notifications as the core keeps them: muted (until when; null — for good) and its own sound. */
data class ChatNotice(val muted: Boolean, val until: Long?, val sound: String?)
data class AvatarSource(val hash: String, val path: String)
data class Card(val contact: Contact, val omniId: String?, val trust: String,
    val fingerprint: String?, val number: String?)
data class MessageChanges(val pinned: List<Quote>, val deleted: Set<String>)
data class Contact(
    val id: String,
    val name: String,
    val pending: Boolean,
    val dialogKey: String?,
    val outgoing: Boolean = false,
    val accountId: String? = null,
    val avatar: AvatarSource? = null,
    /** Heard within the last minutes; whether there is a link now is [Presence]'s own question. */
    val recent: Boolean = false,
) {
    /** What the avatar's colour is picked by ([org.omni.android.ui.avatarHue]), as on Windows. */
    val seed get() = accountId?.takeIf { it.isNotBlank() } ?: id
}
/** The dot at a contact's photo, by the rules of the desktop (`MapContactPresenceDotKind`). */
enum class Presence {
    NONE, RECENT, ROUTED, DIRECT;

    val online get() = this == ROUTED || this == DIRECT
}
/** A 1:1 chat with [contact], or a group chat ([group]). */
data class Chat(
    val dialogKey: String,
    val name: String,
    val preview: String,
    val unread: Int,
    val time: Long,
    val contact: Contact?,
    val group: GroupInfo? = null,
) {
    val seed get() = contact?.seed ?: group?.id ?: dialogKey
}
/** `status` member · removed (taken out) · dissolved (deleted by an admin). */
data class GroupInfo(
    val id: String, val name: String, val dialogKey: String, val admin: Boolean, val status: String,
    val members: Int, val newcomerHistory: Boolean, val avatar: AvatarSource? = null,
)
/** An invitation into a group; `accepted` — joining, waiting for the group to let us in. */
data class GroupInvite(val groupId: String, val name: String, val inviter: String, val accepted: Boolean)
/** `status` member · left · removed. */
data class Member(
    val pub: String, val name: String, val admin: Boolean, val status: String, val me: Boolean,
    val account: String = "", val avatar: AvatarSource? = null,
) {
    val seed get() = account.ifBlank { pub }
}
/** A contact invited and not in yet. */
data class SentInvite(val dialogKey: String, val name: String)
data class Quote(val id: String, val outgoing: Boolean, val text: String)
data class Reaction(val emoji: String, val count: Int, val mine: Boolean)
/** How a picked file goes: shown in the chat (a photo is re-made without its metadata), or as it is. */
enum class SendAs { PHOTO, VIDEO, FILE }
data class PickedDocument(val uri: Uri, val name: String, val size: Long?, val kind: SendAs = SendAs.FILE)
data class Attachment(
    val name: String, val size: Long, val state: String, val transferred: Long, val local: Boolean,
    /** photo · video · voice · video_note; null — a plain file. */
    val kind: String?, val preview: String?, val duration: Int,
    val width: Int = 0, val height: Int = 0, val waveform: String? = null,
    /** The file inside Omni's storage, encrypted: only the core reads it. */
    val path: String? = null, val album: String? = null, val albumIndex: Int = 0,
    val program: Boolean = false,
) {
    val shown get() = kind == "photo" || kind == "video"
}
enum class Transfer { DOWNLOAD, PAUSE, RESUME, CANCEL }
data class Message(
    val id: String,
    val text: String,
    val outgoing: Boolean,
    val time: Long,
    val status: String,
    val reply: Quote?,
    val reactions: List<Reaction>,
    val attachment: Attachment?,
    val body: String = text,
    val isCall: Boolean = false,
    /** In a group: who wrote it (null for one's own); a group's system line has [system]. */
    val sender: String? = null,
    val system: Boolean = false,
)

/** One owner for an installation. All I/O and calls into Rust run off the UI thread. */
class OmniCore(context: Context) {
    private val app = context.applicationContext
    private var handle = 0L
    private var running = false
    /** The profile the mesh was started for: what [takenBack] looks for among the phone's profiles. */
    private var meshProfile: String? = null
    private val courier = CourierBinding(app)
    private val adapters = MeshAdapters(app)
    var internet = false
        private set
    private var tail: Tail? = null

    private class Tail(val key: String, val revision: String, val changedId: String,
                       val attachmentId: String, val messages: List<Message>)

    fun changedMessageId(key: String): String? = tail?.takeIf { it.key == key }?.changedId
    fun changedAttachmentId(key: String): String? = tail?.takeIf { it.key == key }?.attachmentId

    companion object {
        const val PAGE_SIZE = 80
        private const val DIRECT = "direct-only"
        // Rust's platform key is process-wide. Serialise initialisation and teardown too.
        private val lock = Mutex()
        private var active = false
    }

    private suspend fun <T> runSafely(message: String, block: () -> T): T =
        withContext(Dispatchers.IO) {
            lock.withLock {
                try {
                    block()
                } catch (e: CancellationException) {
                    throw e
                } catch (_: LinkageError) {
                    throw IllegalStateException(tr("Не удалось загрузить ядро Omni для этого устройства."))
                } catch (_: Exception) {
                    // Parsing and FFI errors can include request bodies or secret material.
                    throw IllegalStateException(tr(message))
                }
            }
        }

    /**
     * A call that waits on the network for seconds. It takes the lock only to read the handle, so the
     * chat keeps polling meanwhile; a handle freed in between is refused by the core, never reused.
     */
    internal suspend fun <T> runLong(message: String, block: (Long) -> T): T {
        val current = runSafely(message) { check(handle != 0L); handle }
        return withContext(Dispatchers.IO) {
            try {
                block(current)
            } catch (e: CancellationException) {
                throw e
            } catch (_: LinkageError) {
                throw IllegalStateException(tr("Не удалось загрузить ядро Omni для этого устройства."))
            } catch (_: Exception) {
                throw IllegalStateException(tr(message))
            }
        }
    }

    /** Null while the core is closed. */
    internal suspend fun <T> ifOpen(block: (Long) -> T): T? = runSafely("Не удалось прочитать звонки.") {
        if (handle == 0L) null else block(handle)
    }

    suspend fun findable(): Findable = runSafely("Не удалось прочитать настройки поиска.") {
        Findable(NativeBridge.discoverMode(handle).json() == "public", NativeBridge.nameFindable(handle).json() == true)
    }

    /** «По имени» is kept as set while «по Omni-ID» is off (it works only with it), as on Windows. */
    suspend fun setFindable(value: Findable) = runSafely("Не удалось изменить настройки поиска.") {
        NativeBridge.setDiscoverMode(handle, JSONObject().put("mode", if (value.byId) "public" else "off").bytes()).json()
        NativeBridge.setNameFindable(handle, JSONObject().put("on", value.byName).bytes()).json()
    }

    /** People who published this name (verified, one per account), as on Windows. */
    suspend fun searchByName(query: String): NameSearch = runLong("Не удалось спросить сеть. Попробуйте чуть позже.") { current ->
        val reply = NativeBridge.searchByName(current, JSONObject().put("query", query).bytes()).json() as JSONObject
        val people = reply.getJSONArray("people").objects().map {
            FoundPerson(
                it.getString("omni_id"), it.getString("display_name"),
                it.optional("photo_jpeg_b64")?.let { photo ->
                    try { android.util.Base64.decode(photo, android.util.Base64.DEFAULT) } catch (_: IllegalArgumentException) { null }
                },
                it.getBoolean("is_contact"), it.getBoolean("is_self"),
            )
        }
        NameSearch(query, reply.getString("status"), people)
    }

    /** Find someone by their Omni-ID through the couriers and send them a contact request. */
    suspend fun findByOmniId(omniId: String, name: String) = runLong(
        tr("Не нашли. Проверьте Omni-ID: собеседник должен быть в сети со включённой связью через интернет.")
    ) { current ->
        val request = JSONObject().put("omni_id", omniId).put("petname", name).bytes()
        NativeBridge.findByOmniId(current, request).json()
    }

    suspend fun open(): Profile? = runSafely(
        tr("Не удалось открыть защищённое хранилище. Разблокируйте устройство и повторите попытку.")
    ) { openLocked() }

    private val databaseDirectory get() = File(app.noBackupFilesDir, "omni")
    private val databaseConfig get() =
        JSONObject().put("db_path", File(databaseDirectory, "omni.db").absolutePath).bytes()

    private fun openLocked(): Profile? {
        if (handle == 0L) {
            check(!active)
            val directory = databaseDirectory
            val raw = ProfileKey.load(app.noBackupFilesDir, directory)
            try {
                check(directory.isDirectory || directory.mkdirs())
                handle = NativeBridge.open(raw, databaseConfig)
                check(handle != 0L)
                active = true
            } finally {
                raw.fill(0)
            }
        }
        return readProfile()
    }

    /** The current profile's lock, or null with none: a signed-out profile waits for its phrase. */
    private fun gate(): JSONObject? = NativeBridge.gate(handle).json() as? JSONObject

    private fun readProfile(): Profile? {
        check(handle != 0L)
        if (gate()?.getBoolean("requires_unlock") == true) return null
        val snapshot = NativeBridge.profile(handle).json()
        if (snapshot === JSONObject.NULL) return null
        val account = snapshot as JSONObject
        val descriptor = account.getJSONObject("descriptor")
        val id = NativeBridge.omniId(handle).json() as String
        check(id.startsWith("omni:"))
        return Profile(descriptor.getString("display_name"), id, descriptor.getString("account_id"), account.avatarSource())
    }

    /**
     * A profile photo's picture. Omni's storage is encrypted at rest (the file starts `OMNIFIL1`), so
     * the core reads it, as for the Windows app; decoding the file directly failed for every avatar.
     */
    suspend fun avatarBytes(path: String): ByteArray? = try {
        runSafely("Не удалось прочитать фото профиля.") {
            val request = JSONObject().put("path", path).put("file_name", "").bytes()
            val reply = NativeBridge.readMediaFile(handle, request).json() as JSONObject
            android.util.Base64.decode(reply.getString("bytes_b64"), android.util.Base64.DEFAULT)
        }
    } catch (_: IllegalStateException) {
        null
    }

    /**
     * The name and photo contacts see (the core sends them to every contact). [photo] is a picked
     * picture: oriented and scaled here, normalized to a 256 px JPEG by the core, as on Windows.
     */
    suspend fun updateProfile(name: String, photo: Uri?, clearPhoto: Boolean): Profile? =
        runSafely(if (photo != null) tr("Не удалось поставить фото. Выберите другой снимок.") else tr("Не удалось сохранить профиль.")) {
            val request = JSONObject().put("display_name", name.trim()).put("clear_avatar", clearPhoto)
            if (photo == null) {
                request.put("avatar_source_path", JSONObject.NULL)
                NativeBridge.updateProfile(handle, request.bytes()).json()
            } else preparePicture(app, photo, 1024).use { file ->
                // The core reads the picture by path; the unlinked temporary file is reached through
                // this process's descriptor table.
                request.put("avatar_source_path", "/proc/self/fd/${file.fd}")
                NativeBridge.updateProfile(handle, request.bytes()).json()
            }
            readProfile()
        }

    suspend fun profile(): Profile? = runSafely("Не удалось прочитать профиль.") { readProfile() }

    /** The user must record these words before an identity is persisted. */
    suspend fun prepare(): String = runSafely("Не удалось создать фразу восстановления.") {
        check(readProfile() == null)
        (NativeBridge.prepare(handle).json() as String).also {
            check(it.split(' ').size == 24)
        }
    }

    /** [new]: the phrase came from [prepare] just now, so the account is new and the name its real one. */
    suspend fun restore(name: String, phrase: String, new: Boolean = false): Profile = runSafely(
        tr("Не удалось войти. Проверьте имя, слова и их порядок.")
    ) {
        check(readProfile() == null)
        require(name.isNotBlank())
        val request = JSONObject().put("display_name", name.trim()).put("device_label", deviceLabel())
            .put("mnemonic", phrase.trim().split(Regex("\\s+")).joinToString(" ")).put("new_account", new).bytes()
        try {
            NativeBridge.restore(handle, request).json()
            checkNotNull(readProfile())
        } finally {
            request.fill(0)
        }
    }

    /** The name of the signed-out profile on this phone, or null when none waits for its phrase. */
    suspend fun closedProfile(): String? = runSafely("Не удалось прочитать профиль.") {
        check(handle != 0L)
        val gate = gate()?.takeIf { it.getBoolean("requires_unlock") } ?: return@runSafely null
        val id = gate.getString("profile_id")
        val list = (NativeBridge.profiles(handle).json() as JSONObject).getJSONArray("profiles").objects()
        list.find { it.getString("profile_id") == id }?.getString("display_name") ?: ""
    }

    /** Sign the signed-out profile in again with its phrase. */
    suspend fun unlock(phrase: String): Profile = runSafely("Фраза не подходит к этому профилю. Проверьте слова и их порядок.") {
        val request = JSONObject().put("mnemonic", phrase.trim().split(Regex("\\s+")).joinToString(" ")).bytes()
        try {
            NativeBridge.unlock(handle, request).json()
        } finally {
            request.fill(0)
        }
        checkNotNull(readProfile())
    }

    /** What leaving does; shown before the user confirms, as on Windows. */
    suspend fun prepareLeaving(kind: Leaving): Danger = runSafely("Не удалось подготовить подтверждение.") {
        val preview = when (kind) {
            Leaving.SIGN_OUT -> NativeBridge.prepareSignOut(handle)
            Leaving.DELETE -> NativeBridge.prepareDelete(handle)
        }.json() as JSONObject
        val consequences = preview.getJSONArray("consequences")
        Danger(kind, coreText(preview.getString("title")), coreText(preview.getString("summary")),
            List(consequences.length()) { coreText(consequences.getString(it)) },
            preview.optional("confirmation_token"))
    }

    /** Sign out or delete. The mesh stops first; afterwards no profile is open here. */
    suspend fun leave(danger: Danger) = runSafely(
        if (danger.kind == Leaving.DELETE) tr("Не удалось удалить профиль.") else tr("Не удалось выйти из профиля.")
    ) {
        stop()
        val request = JSONObject().put("confirmation_token", danger.token ?: JSONObject.NULL).bytes()
        when (danger.kind) {
            Leaving.SIGN_OUT -> NativeBridge.confirmSignOut(handle, request)
            Leaving.DELETE -> NativeBridge.confirmDelete(handle, request)
        }.json()
        if (danger.kind == Leaving.DELETE) ScreenLockKey.forget(app.noBackupFilesDir)
        Trace.line("android/core", "profile ${danger.kind.name.lowercase()}")
    }

    private fun phraseOf(reply: ByteArray): String {
        val phrase = (reply.json() as JSONObject).getString("mnemonic")
        check(phrase.split(' ').size == 24)
        return phrase
    }

    private fun passwordEnabled(profileId: String): Boolean {
        val summary = NativeBridge.passwordSummary(handle, JSONObject().put("profile_id", profileId).bytes()).json()
        return (summary as? JSONObject)?.getBoolean("enabled") == true
    }

    /**
     * The phrase of the open profile; the caller has just confirmed the phone's screen lock. The first
     * time it also puts the account root under the screen-lock key (the profile's password on Android).
     * A phone without a screen lock has nothing to guard it with: the phrase opens as it is.
     */
    suspend fun recoveryPhrase(): PhraseAccess = runSafely("Не удалось открыть фразу восстановления.") {
        val base = app.noBackupFilesDir
        val profileId = checkNotNull(gate()).getString("profile_id")
        val enabled = passwordEnabled(profileId)
        if (!ScreenLockKey.secure(app)) {
            // The screen lock was removed: Android destroyed the key with it.
            return@runSafely if (enabled) PhraseAccess.NeedsPhrase
            else PhraseAccess.Shown(phraseOf(NativeBridge.recoveryPhrase(handle)))
        }
        val password = if (enabled) {
            ScreenLockKey.read(base) ?: return@runSafely PhraseAccess.NeedsPhrase
        } else {
            val created = try {
                ScreenLockKey.create(base)
            } catch (e: android.security.keystore.UserNotAuthenticatedException) {
                throw e
            } catch (e: Exception) {
                // A Keystore that cannot make such a key: the profile stays as it was, guarded by the
                // device key, and the phrase opens as on a phone without a screen lock.
                if (e is kotlinx.coroutines.CancellationException) throw e
                ScreenLockKey.forget(base)
                Trace.line("android/core", "screen-lock key unavailable: ${e.javaClass.simpleName}")
                return@runSafely PhraseAccess.Shown(phraseOf(NativeBridge.recoveryPhrase(handle)))
            }
            val request = JSONObject().put("profile_id", profileId).put("password", created).bytes()
            try {
                NativeBridge.setPassword(handle, request).json()
            } catch (e: Exception) {
                ScreenLockKey.forget(base)
                throw e
            } finally {
                request.fill(0)
            }
            Trace.line("android/core", "root under the screen lock")
            created
        }
        val request = JSONObject().put("password", password).bytes()
        try {
            PhraseAccess.Shown(phraseOf(NativeBridge.revealWithPassword(handle, request)))
        } catch (e: IllegalStateException) {
            // The secret opened, but it is not this profile's password: the phrase sets it up anew.
            Trace.line("android/core", "screen-lock secret refused")
            PhraseAccess.NeedsPhrase
        } finally {
            request.fill(0)
        }
    }

    /** The account's devices, this one first, then the new ones (Windows «Устройства»). */
    suspend fun ownDevices(): List<OwnDevice> = runSafely("Не удалось получить список устройств.") {
        (NativeBridge.ownDevices(handle).json() as JSONArray).objects().map {
            OwnDevice(it.getString("device_id"), it.getString("device_label"), it.getBoolean("is_this_device"),
                it.getBoolean("revoked"), it.optLongOrNull("revoked_at_unix_ms"), it.getBoolean("online"),
                it.getBoolean("is_new"))
        }.sortedWith(compareByDescending<OwnDevice> { it.thisDevice }.thenByDescending { it.new })
    }

    /** The owner has seen the account's devices: none is "new" any more. */
    suspend fun acknowledgeDevices() = runSafely("Не удалось сохранить.") {
        NativeBridge.acknowledgeDevices(handle).json()
    }

    /** Out of the list only (one, or with null all of them); the revocation stays. */
    suspend fun hideRevoked(deviceId: String?) = runSafely("Не удалось убрать из списка.") {
        NativeBridge.hideRevokedDevices(handle, JSONObject().put("device_id", deviceId ?: JSONObject.NULL).bytes()).json()
    }

    /**
     * Take a device of the account back. A protected profile signs it with its password, the
     * screen-lock key here: the caller has just confirmed the screen lock. False when that key is gone
     * (the screen lock was removed) — the phrase sets the protection up again first.
     */
    suspend fun revokeDevice(deviceId: String): Signed<Unit> = runSafely("Не удалось отозвать устройство.") {
        signed { password ->
            val request = JSONObject().put("device_id", deviceId).put("password", password ?: JSONObject.NULL).bytes()
            try {
                NativeBridge.revokeDevice(handle, request).json()
            } finally {
                request.fill(0)
            }
            Unit
        }
    }

    /**
     * «Ключ аккаунта украден»: the account moves to a new working key and keeps the listed devices.
     * The phrase is needed only where this phone does not hold the account's root. Null when the
     * screen-lock key is gone, as for [revokeDevice].
     */
    suspend fun moveAccountKey(keep: List<String>, phrase: String?): Signed<KeyMove> = runSafely(
        tr("Не удалось перейти на новый ключ. Если профиль восстановлен на этом телефоне не по фразе, введите фразу.")
    ) {
        signed { password ->
            val request = JSONObject().put("keep_device_ids", JSONArray(keep))
                .put("phrase", phrase?.trim()?.split(Regex("\\s+"))?.joinToString(" ")?.ifBlank { null } ?: JSONObject.NULL)
                .put("password", password ?: JSONObject.NULL).bytes()
            try {
                val summary = NativeBridge.moveAccountKey(handle, request).json() as JSONObject
                KeyMove(summary.getLong("new_working_key_version"), summary.getInt("kept_devices"))
            } finally {
                request.fill(0)
            }
        }
    }

    /**
     * An act the account key signs: with the profile's password, the screen-lock key here, when the
     * profile has one. The key is gone with a removed screen lock, and opens only for a short while
     * after the screen lock was confirmed.
     */
    private fun <T> signed(act: (password: String?) -> T): Signed<T> {
        val profileId = checkNotNull(gate()).getString("profile_id")
        if (!passwordEnabled(profileId)) return Signed.Done(act(null))
        if (!ScreenLockKey.secure(app)) return Signed.NeedsPhrase
        val password = try {
            ScreenLockKey.read(app.noBackupFilesDir)
        } catch (_: android.security.keystore.UserNotAuthenticatedException) {
            return Signed.NeedsScreenLock
        } ?: return Signed.NeedsPhrase
        return Signed.Done(act(password))
    }

    /**
     * The account took this phone back and the core erased the profile (it does so on the mesh tick,
     * `wipe_profile_if_taken_back`). True when that happened: the mesh is stopped and the screen-lock
     * key forgotten, as after «Удалить профиль».
     */
    suspend fun takenBack(): Boolean = runSafely("Не удалось прочитать профиль.") {
        val profile = meshProfile
        if (!running || profile == null || gate() != null) return@runSafely false
        // No open profile is not enough (a failed read answers so too): the profile must be gone
        // from the phone's list, which answers or throws.
        val listed = (NativeBridge.profiles(handle).json() as JSONObject).getJSONArray("profiles").objects()
        if (listed.any { it.getString("profile_id") == profile }) return@runSafely false
        // The core stops its own mesh when it erases; ours follows, whatever the core answers.
        if (runCatching { stop() }.isFailure) {
            tail = null
            running = false
            adapters.stop()
            courier.close()
        }
        ScreenLockKey.forget(app.noBackupFilesDir)
        Trace.line("android/core", "profile erased: the account took this device back")
        true
    }

    /** The phrase in place of a screen-lock key that is gone; the next «Показать фразу» seals it anew. */
    suspend fun resetProtection(phrase: String) = runSafely("Фраза не подходит к этому профилю. Проверьте слова и их порядок.") {
        resetProtectionLocked(phrase)
    }

    private fun resetProtectionLocked(phrase: String) {
        val request = JSONObject().put("mnemonic", phrase.trim().split(Regex("\\s+")).joinToString(" "))
            .put("new_password", JSONObject.NULL).bytes()
        try {
            NativeBridge.resetPassword(handle, request).json()
        } finally {
            request.fill(0)
        }
        ScreenLockKey.forget(app.noBackupFilesDir)
    }

    /**
     * An encrypted backup of the profile: messages, contacts and files. The core writes it into the
     * app's cache (it finishes the file under a temporary name beside it), then it is copied to [uri].
     */
    suspend fun exportBackup(uri: Uri) = runLong("Не удалось сохранить резервную копию.") { current ->
        val folder = File(app.cacheDir, "backup-out")
        folder.deleteRecursively()
        check(folder.mkdirs())
        try {
            val file = File(folder, "omni.omnibackup")
            NativeBridge.exportBackup(current, JSONObject().put("destination_path", file.absolutePath).bytes()).json()
            checkNotNull(app.contentResolver.openOutputStream(uri, "wt")).use { output ->
                file.inputStream().use { it.copyTo(output) }
            }
        } catch (e: Exception) {
            // The picker made the file empty; a copy that did not finish leaves nothing behind.
            try {
                android.provider.DocumentsContract.deleteDocument(app.contentResolver, uri)
            } catch (_: Exception) {
            }
            throw e
        } finally {
            folder.deleteRecursively()
        }
    }

    /** A picked backup, copied where the core can open it by path. */
    suspend fun stageBackup(uri: Uri): File = runSafely("Не удалось прочитать файл резервной копии.") {
        val folder = File(app.cacheDir, "backup-in")
        folder.deleteRecursively()
        check(folder.mkdirs())
        val file = File(folder, "picked.omnibackup")
        try {
            checkNotNull(app.contentResolver.openInputStream(uri)).use { input ->
                file.outputStream().use { input.copyTo(it) }
            }
        } catch (e: Exception) {
            folder.deleteRecursively()
            throw e
        }
        file
    }

    fun dropBackup() {
        File(app.cacheDir, "backup-in").deleteRecursively()
    }

    /**
     * Replace this phone's (empty) database with the backup, as Windows does: the phrase opens the
     * file, the core closes, the copy takes the database's place, the core opens it.
     */
    suspend fun importBackup(file: File, phrase: String): Profile = runSafely(
        tr("Не удалось восстановить копию. Проверьте файл и фразу.")
    ) {
        check(readProfile() == null && gate() == null)
        val inspect = JSONObject().put("backup_db_path", file.absolutePath)
            .put("mnemonic", phrase.trim().split(Regex("\\s+")).joinToString(" ")).bytes()
        val token = try {
            (NativeBridge.inspectBackup(inspect).json() as JSONObject).getString("inspection_token")
        } finally {
            inspect.fill(0)
        }
        closeLocked()
        val request = JSONObject().put("backup_db_path", file.absolutePath).put("inspection_token", token).bytes()
        // The core opens again whatever happened: a failed import leaves the database as it was.
        val imported = runCatching { NativeBridge.importBackup(databaseConfig, request).json() }
        file.parentFile?.deleteRecursively()
        val profile = openLocked()
        imported.getOrThrow()
        checkNotNull(profile)
        // A backup of a protected profile came with a password whose key stayed in the old phone's
        // Keystore: the phrase just typed takes its place.
        val profileId = checkNotNull(gate()).getString("profile_id")
        if (passwordEnabled(profileId)) resetProtectionLocked(phrase)
        profile
    }

    suspend fun takeNotes(): List<Note> = runSafely("Не удалось прочитать уведомления.") {
        check(handle != 0L)
        val request = JSONObject().put("action", "take").bytes()
        (NativeBridge.notifications(handle, request).json() as JSONArray).objects().map {
            val text = if (it.isNull("text")) null else coreText(it.getString("text"))
            Note(
                it.getString("dialog_key"),
                it.optional("sound"),
                coreText(it.getString("title")),
                // In a group: who wrote it.
                it.optional("sender")?.let { sender -> text?.let { "${coreText(sender)}: $text" } } ?: text,
            )
        }
    }

    /** What a message notification shows: "full", "name" or "nothing" (the core's setting). */
    suspend fun notificationPreview(): String = runSafely("Не удалось прочитать настройки уведомлений.") {
        check(handle != 0L)
        val request = JSONObject().put("action", "get_settings").bytes()
        (NativeBridge.notifications(handle, request).json() as JSONObject).getString("preview")
    }

    suspend fun setNotificationPreview(preview: String) = runSafely("Не удалось изменить уведомления.") {
        check(handle != 0L)
        val settings = NativeBridge.notifications(handle, JSONObject().put("action", "get_settings").bytes()).json() as JSONObject
        val request = JSONObject().put("action", "set_settings").put("settings", settings.put("preview", preview)).bytes()
        NativeBridge.notifications(handle, request).json()
    }

    /** The general message sound: an id of [NotificationSounds] or `none`. */
    // «Связь»: mailboxes, network nodes and relays, public relays, and the state of it all.

    suspend fun health(): Health = runSafely("Не удалось прочитать состояние связи.") {
        val queue = NativeBridge.queueDiagnostics(handle).json() as JSONObject
        val byChat = queue.getJSONArray("pending_by_dialog").objects().map {
            Waiting(it.getString("peer_addr"), it.getInt("pending_count"), it.getInt("failed_count"))
        }.filter { it.pending + it.failed > 0 }
        val waiting = queue.getInt("queued_count") + queue.getInt("retrying_count")
        if (!running) return@runSafely Health("not_started", 0, 0, waiting, queue.getInt("failed_count"), byChat)
        val state = NativeBridge.connectionState(handle).json() as JSONObject
        val contacts = state.getJSONArray("contacts").objects()
        Health(
            state.getJSONObject("node").getString("kind"), contacts.size,
            contacts.count { it.optString("link") in setOf("online_direct", "online_via_relay") },
            waiting, queue.getInt("failed_count"), byChat,
        )
    }

    suspend fun couriers(): List<Courier> = runSafely("Не удалось прочитать почтовые ящики.") {
        (NativeBridge.couriers(handle).json() as JSONArray).objects().map {
            Courier(
                it.getLong("id"), it.getString("url"), it.getString("kind"), it.getString("source"),
                it.getString("mode"), it.optBoolean("pooled"), it.getString("status"), it.optString("status_detail"),
                if (it.isNull("status_age_secs")) null else it.getLong("status_age_secs"),
            )
        }
    }

    suspend fun addCourier(url: String) = runSafely("Не удалось добавить. Адрес: https://… для ntfy или wss://… для реле Nostr.") {
        NativeBridge.addCourier(handle, url.trim().encodeToByteArray()).done()
    }

    suspend fun removeCourier(id: Long) = runSafely("Не удалось удалить ящик.") {
        NativeBridge.removeCourier(handle, id).done()
    }

    /** At least one mailbox has to stay «Читать и публиковать»: the core refuses the last one. */
    suspend fun setCourierMode(id: Long, mode: String) = runSafely(
        tr("Не удалось изменить. Хотя бы один ящик должен читать и публиковать.")
    ) {
        NativeBridge.setCourierMode(handle, id, mode.encodeToByteArray()).done()
    }

    suspend fun nodes(): List<NetNode> = runSafely("Не удалось прочитать узлы сети.") {
        (NativeBridge.nodes(handle).json() as JSONArray).objects().map {
            NetNode(
                it.getLong("id"), it.optional("endpoint") ?: it.optional("node_address_hex"), it.getString("label"),
                it.getString("source"), it.getString("status"), it.optBoolean("shared"), it.optional("bundle_id"),
                if (it.isNull("bundle_version")) null else it.optLong("bundle_version"),
            )
        }
    }

    /**
     * A relay by `IP:порт` or `узел@IP:порт`, with its TCP listener if it has one; or a pasted `om3relay:`
     * set of relays. The count of relays added.
     */
    suspend fun addNode(address: String, tcp: String, label: String): Int = runSafely(
        tr("Не удалось добавить. Адрес: IP:порт, узел@IP:порт или набор om3relay:…")
    ) {
        val token = address.trim()
        if (token.startsWith("om3relay:")) {
            (NativeBridge.importRelays(handle, token.encodeToByteArray()).json() as Number).toInt()
        } else {
            val entry = if (tcp.isBlank()) token else "$token|tcp=${tcp.trim()}"
            NativeBridge.addNode(handle, entry.encodeToByteArray(), label.trim().encodeToByteArray()).json()
            1
        }
    }

    suspend fun removeNode(id: Long) = runSafely("Не удалось удалить узел.") {
        NativeBridge.removeNode(handle, id).done()
    }

    suspend fun shareNode(id: Long, shared: Boolean) = runSafely("Не удалось изменить.") {
        NativeBridge.shareNode(handle, id, shared).done()
    }

    /** Asks the mailboxes for the relays their owners opened to everyone: takes a while. */
    suspend fun searchRelays(): RelaySearch = runLong("Не удалось спросить почтовые ящики. Попробуйте чуть позже.") { current ->
        val reply = NativeBridge.searchRelays(current).json() as JSONObject
        RelaySearch(
            reply.getString("status"), reply.getJSONArray("answered").strings(),
            reply.getJSONArray("relays").objects().map {
                PublicRelay(
                    it.getString("node_id"), it.optString("name"), it.getJSONArray("udp").strings(),
                    it.getJSONArray("tcp").strings(), it.optString("load"), it.optLong("seniority_secs"),
                    it.getJSONArray("found_on").strings(),
                )
            },
        )
    }

    suspend fun pinState(): PinState = runSafely("Не удалось прочитать закреплённый релей.") {
        val state = NativeBridge.pinnedRelay(handle).json() as JSONObject
        val relay = state.optJSONObject("relay")?.let {
            PinnedRelay(
                it.getString("node_id"), it.optString("name"), it.getString("udp"), it.optional("tcp"),
                it.optBoolean("always"), it.optBoolean("keep_address_hidden"),
            )
        }
        PinState(relay, state.optBoolean("linked"), if (state.isNull("lost_secs")) null else state.getLong("lost_secs"))
    }

    suspend fun pin(relay: PinnedRelay) = runSafely("Не удалось закрепить релей.") {
        val request = JSONObject().put("node_id", relay.nodeId).put("name", relay.name).put("udp", relay.udp)
            .put("tcp", relay.tcp ?: JSONObject.NULL).put("always", relay.always)
            .put("keep_address_hidden", relay.keepAddressHidden)
        NativeBridge.pinRelay(handle, request.bytes()).json()
    }

    suspend fun unpin() = runSafely("Не удалось открепить релей.") {
        NativeBridge.unpinRelay(handle).json()
    }

    suspend fun messageSound(): String = runSafely("Не удалось прочитать настройки уведомлений.") {
        val request = JSONObject().put("action", "get_settings").bytes()
        (NativeBridge.notifications(handle, request).json() as JSONObject).getString("message_sound")
    }

    suspend fun setMessageSound(sound: String) = runSafely("Не удалось изменить звук.") {
        val settings = NativeBridge.notifications(handle, JSONObject().put("action", "get_settings").bytes()).json() as JSONObject
        val request = JSONObject().put("action", "set_settings").put("settings", settings.put("message_sound", sound)).bytes()
        NativeBridge.notifications(handle, request).json()
    }

    private fun JSONObject.chatNotice() = ChatNotice(
        getBoolean("muted"), if (isNull("muted_until_unix_ms")) null else getLong("muted_until_unix_ms"), optional("sound"),
    )

    suspend fun chatNotice(key: String): ChatNotice = runSafely("Не удалось прочитать уведомления чата.") {
        val request = JSONObject().put("action", "get_chat").put("dialog_key", key).bytes()
        (NativeBridge.notifications(handle, request).json() as JSONObject).chatNotice()
    }

    /** Mute for [minutes]; null — until turned back on; 0 — back on. */
    suspend fun muteChat(key: String, minutes: Int?): ChatNotice = runSafely("Не удалось изменить уведомления чата.") {
        val request = JSONObject().put("action", "mute_chat").put("dialog_key", key)
            .put("minutes", minutes ?: JSONObject.NULL).bytes()
        (NativeBridge.notifications(handle, request).json() as JSONObject).chatNotice()
    }

    /** The chat's own sound; null — the general one. */
    suspend fun setChatSound(key: String, sound: String?): ChatNotice = runSafely("Не удалось изменить звук чата.") {
        val request = JSONObject().put("action", "set_chat_sound").put("dialog_key", key)
            .put("sound", sound ?: JSONObject.NULL).bytes()
        (NativeBridge.notifications(handle, request).json() as JSONObject).chatNotice()
    }

    suspend fun background(value: Boolean) = runSafely("Не удалось изменить режим доставки.") {
        NativeBridge.background(value)
        if (value) tail = null
    }

    suspend fun startMesh(allowInternet: Boolean = internet): Unit =
        runSafely("Не удалось запустить сеть Omni. Проверьте подключение.") {
        if (running && internet != allowInternet) stop()
        if (!running) {
            check(handle != 0L)
            val mode = if (allowInternet) "auto" else DIRECT
            try {
                if (allowInternet) courier.connect()
                check(NativeBridge.privacy(handle, mode.encodeToByteArray()) == null)
                check(NativeBridge.getPrivacy(handle).json() == mode)
                adapters.start()
                // The congestion controller is chosen when the mesh starts. A failed report keeps
                // the core's Android default (Cubic), so it must not stop the mesh.
                val cost = linkCost(app)
                NativeBridge.linkCost(cost.encodeToByteArray())
                Trace.line("android/mesh", "start internet=$allowInternet cost=$cost")
                check(NativeBridge.startMesh(handle) == null)
                internet = allowInternet
                meshProfile = gate()?.optString("profile_id")?.takeIf { it.isNotEmpty() }
                running = true
            } finally {
                if (!running) {
                    adapters.stop()
                    courier.close()
                }
            }
        }
    }

    internal suspend fun networkAdapters() = runSafely("Не удалось прочитать сетевые адаптеры.") {
        NativeBridge.networkAdapters(handle).json() as JSONObject
    }

    private fun stop() {
        tail = null
        if (running) {
            Trace.line("android/mesh", "stop")
            check(NativeBridge.stopMesh(handle) == null)
            running = false
            adapters.stop()
            courier.close()
        }
    }

    /**
     * The default network changed. The mesh keeps its socket, port and links (it listens on every
     * address and follows the adapters itself); the core only looks for unlinked contacts now.
     */
    suspend fun networkMoved() = runSafely("Не удалось обновить сеть.") {
        if (running) NativeBridge.networkMoved()
    }

    suspend fun stopMesh() = runSafely("Не удалось остановить сеть.") { stop() }

    suspend fun close(): Unit = runSafely("Не удалось закрыть профиль.") { closeLocked() }

    private fun closeLocked() {
        if (handle != 0L) {
            Trace.line("android/core", "close")
            try {
                stop()
            } finally {
                adapters.stop()
                NativeBridge.close(handle)
                courier.close()
                running = false
                active = false
                handle = 0L
            }
        }
    }

    /** Whether a call to this contact would reach them now. */
    suspend fun reaches(accountId: String): Boolean = runSafely("Не удалось прочитать состояние связи.") {
        running && (NativeBridge.connectionState(handle).json() as JSONObject).optJSONArray("contacts")?.objects()
            ?.find { it.optString("account_id") == accountId }?.optString("link").orEmpty().startsWith("online")
    }

    /** The contacts (by account) a message reaches now, and whether directly or through other nodes. */
    suspend fun online(): Map<String, Presence> = runSafely("Не удалось прочитать состояние связи.") {
        if (!running) return@runSafely emptyMap()
        (NativeBridge.connectionState(handle).json() as JSONObject).optJSONArray("contacts")?.objects().orEmpty()
            .filter { it.optString("link").startsWith("online") }
            .associate { it.optString("account_id") to if (it.optString("link") == "online_direct") Presence.DIRECT else Presence.ROUTED }
    }

    /** The link to this contact right now in words, or null before the mesh runs. */
    suspend fun link(accountId: String): LinkLine? = runSafely("Не удалось прочитать состояние связи.") {
        if (!running) return@runSafely null
        val state = NativeBridge.connectionState(handle).json() as JSONObject
        val contact = state.optJSONArray("contacts")?.objects()
            ?.find { it.optString("account_id") == accountId } ?: return@runSafely null
        when (contact.optString("link")) {
            "online_direct" ->
                if (contact.optString("transport") == "lan") LinkLine(tr("В сети · локальная сеть"), tr("Локальная сеть"), Presence.DIRECT)
                else LinkLine(tr("В сети · напрямую"), tr("Напрямую"), Presence.DIRECT)
            "online_via_relay" -> contact.optString("relay_via").takeIf(String::isNotBlank)
                ?.let { LinkLine(tr("В сети · через «{0}»", it), tr("Через «{0}»", it), Presence.ROUTED) }
                ?: LinkLine(tr("В сети · через другой узел"), tr("Через узел"), Presence.ROUTED)
            "searching" -> LinkLine(tr("Ищем связь…"))
            "will_deliver_later" -> LinkLine(tr("Не в сети · доставим позже"), tr("Не в сети"))
            "cannot_reach" -> when (contact.optString("cannot_reach_reason")) {
                "not_approved" -> LinkLine(tr("Контакт ещё не подтверждён"), tr("Не подтверждён"))
                "rendezvous_disabled" -> LinkLine(tr("Не в сети · связь через интернет выключена"), tr("Не в сети"))
                "no_route_both_unreachable" -> LinkLine(tr("Нет прямого пути · нужен посредник"), tr("Нет пути"))
                "no_common_address_family" -> LinkLine(tr("Нет общего пути · нужен посредник"), tr("Нет пути"))
                "verification_failed" -> LinkLine(tr("Не удалось проверить собеседника"), tr("Не проверен"))
                else -> LinkLine(tr("Не в сети"))
            }
            else -> null
        }
    }

    suspend fun invite(): String = runSafely("Не удалось создать приглашение. Проверьте сеть.") {
        check(running)
        (NativeBridge.invite(handle).json() as String).also { check(it.startsWith("om4:")) }
    }

    suspend fun acceptInvite(token: String) = runSafely(
        tr("Не удалось принять приглашение. Проверьте сеть и попросите новый код.")
    ) {
        val code = token.trim()
        check(running)
        require(code.startsWith("om4:") && code.length <= 65536)
        val bytes = code.encodeToByteArray()
        try {
            check(NativeBridge.acceptInvite(handle, bytes) == null)
        } finally {
            bytes.fill(0)
        }
    }

    suspend fun contacts(): List<Contact> = runSafely("Не удалось обновить контакты.") {
        (NativeBridge.contacts(handle).json() as JSONArray).objects().mapNotNull { it.toContact() }
    }

    suspend fun card(id: String, verify: Boolean = false) = runSafely("Не удалось открыть контакт.") {
        val data = if (verify) NativeBridge.verification(handle, contactRequest(id))
            else NativeBridge.card(handle, contactRequest(id))
        val card = data.json() as JSONObject
        val keys = card.getJSONObject("verification")
        val contact = checkNotNull(card.getJSONObject("contact").toContact())
        check(contact.id == id && !contact.pending)
        Card(contact, card.optional("omni_id"), card.getString("trust_state"),
            keys.optional("current_fingerprint"), keys.optional("current_safety_number"))
    }

    suspend fun rename(id: String, name: String) = runSafely("Не удалось изменить имя.") {
        val request = JSONObject().put("contact_id", id).put("petname", name.trim())
        check((NativeBridge.rename(handle, request.bytes()).json() as JSONObject).getString("contact_id") == id)
    }

    suspend fun remove(id: String, block: Boolean) = runSafely("Не удалось изменить контакт.") {
        val data = if (block) NativeBridge.block(handle, contactRequest(id))
            else NativeBridge.forget(handle, contactRequest(id))
        check((data.json() as JSONObject).getString("contact_id") == id)
        tail = null
    }

    suspend fun myVerification() = runSafely("Не удалось получить данные для сверки.") {
        (NativeBridge.myVerification(handle).json() as JSONObject).toString()
    }

    suspend fun verify(card: Card, data: String) = runSafely("Проверьте данные собеседника. Ключи не сверены.") {
        val payload = JSONObject(data)
        check(payload.getJSONObject("account").getString("account_id") == card.contact.accountId)
        check(payload.getString("fingerprint") == card.fingerprint && payload.getString("safety_number") == card.number)
        val request = JSONObject().put("contact_id", card.contact.id)
            .put("payload", payload).put("method", "manual_compare")
        check((NativeBridge.confirmVerification(handle, request.bytes()).json() as JSONObject)
            .getString("trust_state") == "verified")
    }

    suspend fun approve(id: String) = runSafely("Не удалось принять заявку.") {
        val updated = NativeBridge.approve(handle, contactRequest(id)).json() as JSONObject
        check(updated.getString("contact_id") == id && updated.getString("relationship_state") == "approved")
    }

    suspend fun decline(id: String) = runSafely("Не удалось отклонить заявку.") {
        val updated = NativeBridge.decline(handle, contactRequest(id)).json() as JSONObject
        check(updated.getString("contact_id") == id && updated.getString("relationship_state") == "declined")
    }

    suspend fun startChat(id: String): String = runSafely("Не удалось открыть чат.") {
        (NativeBridge.startChat(handle, contactRequest(id)).json() as JSONObject).getString("dialog_key")
    }

    suspend fun chats(): List<Chat> = runSafely("Не удалось обновить чаты.") {
        val people = (NativeBridge.chats(handle).json() as JSONArray).objects().mapNotNull { thread ->
            val contact = thread.getJSONObject("contact").toContact() ?: return@mapNotNull null
            if (contact.pending) return@mapNotNull null
            val last = thread.optJSONObject("last_message")
            val key = contact.dialogKey ?: last?.getString("peer_addr") ?: return@mapNotNull null
            Chat(
                key, contact.name, last?.messageText().orEmpty(), thread.getInt("unread_count"),
                last?.getLong("created_at_unix_ms") ?: 0L, contact,
            )
        }
        val groups = (NativeBridge.groups(handle).json() as JSONArray).objects().mapNotNull { it.toGroup() }.map {
            Chat(it.first.dialogKey, it.first.name, it.second, it.third.first, it.third.second, null, it.first)
        }
        (people + groups).sortedByDescending { it.time }
    }

    // Groups: the core's own calls; reactions, pins, deletion, reading and files go as in a 1:1 chat.

    suspend fun groupInvites(): List<GroupInvite> = runSafely("Не удалось прочитать приглашения в группы.") {
        (NativeBridge.groupInvites(handle).json() as JSONArray).objects().map {
            GroupInvite(it.getString("group_id"), coreText(it.getString("name")), coreText(it.getString("inviter_name")),
                it.optString("status") == "accepted")
        }
    }

    suspend fun createGroup(name: String): GroupInfo = runSafely("Не удалось создать группу.") {
        checkNotNull((NativeBridge.createGroup(handle, JSONObject().put("name", name.trim()).bytes()).json() as JSONObject)
            .toGroup()).first
    }

    suspend fun inviteToGroup(groupId: String, dialogKeys: List<String>) = runSafely("Не удалось пригласить.") {
        val request = JSONObject().put("group_id", groupId).put("dialog_keys", JSONArray(dialogKeys))
        NativeBridge.inviteToGroup(handle, request.bytes()).json()
    }

    suspend fun answerGroupInvite(groupId: String, accept: Boolean) = runSafely("Не удалось ответить на приглашение.") {
        val request = group(groupId)
        (if (accept) NativeBridge.acceptGroup(handle, request) else NativeBridge.declineGroup(handle, request)).json()
    }

    suspend fun members(groupId: String): List<Member> = runSafely("Не удалось прочитать участников.") {
        (NativeBridge.groupMembers(handle, group(groupId)).json() as JSONArray).objects().map {
            Member(it.getString("member_pub"), coreText(it.getString("display_name")), it.optString("role") == "admin",
                it.optString("status"), it.optBoolean("is_me"), it.optString("account_id"), it.pictureSource())
        }
    }

    suspend fun sentInvites(groupId: String): List<SentInvite> = runSafely("Не удалось прочитать приглашения.") {
        (NativeBridge.sentGroupInvites(handle, group(groupId)).json() as JSONArray).objects().map {
            SentInvite(it.getString("dialog_key"), coreText(it.getString("display_name")))
        }
    }

    suspend fun cancelGroupInvite(groupId: String, dialogKey: String) = runSafely("Не удалось отозвать приглашение.") {
        NativeBridge.cancelGroupInvite(handle, JSONObject().put("group_id", groupId).put("dialog_key", dialogKey).bytes()).json()
    }

    /** Out of the group, and its chat goes from this phone. */
    suspend fun leaveGroup(groupId: String) = runSafely("Не удалось выйти из группы.") {
        NativeBridge.leaveGroup(handle, group(groupId)).json()
        tail = null
    }

    /** An admin: the group is deleted for every member. */
    suspend fun deleteGroup(groupId: String) = runSafely("Не удалось удалить группу.") {
        NativeBridge.deleteGroup(handle, group(groupId)).json()
        tail = null
    }

    suspend fun removeMember(groupId: String, member: String) = runSafely("Не удалось удалить участника.") {
        NativeBridge.removeMember(handle, JSONObject().put("group_id", groupId).put("member_pub", member).bytes()).json()
    }

    suspend fun renameGroup(groupId: String, name: String) = runSafely("Не удалось переименовать группу.") {
        NativeBridge.renameGroup(handle, JSONObject().put("group_id", groupId).put("name", name.trim()).bytes()).json()
    }

    /** [photo] null: the group goes without one. */
    suspend fun setGroupPhoto(groupId: String, photo: Uri?) = runSafely("Не удалось поставить фото. Выберите другой снимок.") {
        val request = JSONObject().put("group_id", groupId)
        if (photo == null) NativeBridge.setGroupAvatar(handle, request.put("source_path", JSONObject.NULL).bytes()).json()
        else preparePicture(app, photo, 1024).use {
            NativeBridge.setGroupAvatar(handle, request.put("source_path", "/proc/self/fd/${it.fd}").bytes()).json()
        }
    }

    suspend fun setAdmin(groupId: String, member: String, admin: Boolean) = runSafely("Не удалось изменить права.") {
        val request = JSONObject().put("group_id", groupId).put("member_pub", member).put("admin", admin)
        NativeBridge.setGroupAdmin(handle, request.bytes()).json()
    }

    suspend fun setNewcomerHistory(groupId: String, on: Boolean) = runSafely("Не удалось изменить настройку группы.") {
        NativeBridge.setNewcomerHistory(handle, JSONObject().put("group_id", groupId).put("on", on).bytes()).json()
    }

    private fun group(groupId: String) = JSONObject().put("group_id", groupId).bytes()

    /** A group's lines, all of them (the core does not page them), with who wrote each. */
    private fun groupMessages(dialogKey: String): List<Message> {
        val request = group(dialogKey.removePrefix(GROUP_PREFIX))
        return (NativeBridge.groupMessages(handle, request).json() as JSONArray).objects().map { item ->
            val system = item.optString("kind") == "system"
            val outgoing = item.getBoolean("is_mine")
            // A system line is a core text (a template with its values), as the group's preview is; a
            // member's line is shown as written.
            val text = item.messageText().let { if (system) coreText(it) else it }
            Message(
                item.getString("message_id"), text, outgoing, item.getLong("created_at_unix_ms"),
                item.getString("status"), item.optJSONObject("reply")?.quote(), item.reactions(), item.attachment(),
                if (system) text else item.getString("body"),
                sender = if (outgoing || system) null else coreText(item.optString("sender_name")),
                system = system,
            )
        }
    }

    suspend fun messages(dialogKey: String, before: Message? = null): List<Message> =
        runSafely("Не удалось загрузить переписку.") {
            val request = JSONObject().put("dialog_key", dialogKey)
            // Skip paging and JSON decoding when the last page has not changed.
            val summary = if (before == null) {
                NativeBridge.summary(handle, request.bytes()).json() as JSONObject
            } else {
                request.put("before_created_at_unix_ms", before.time)
                request.put("before_message_id", before.id)
                null
            }
            val revision = summary?.toString()
            val cached = tail
            if (cached != null && cached.key == dialogKey && cached.revision == revision) {
                return@runSafely cached.messages
            }
            val messages = if (dialogKey.startsWith(GROUP_PREFIX)) {
                if (before != null) return@runSafely emptyList() // a group comes whole
                groupMessages(dialogKey)
            } else {
                request.put("limit", PAGE_SIZE)
                val page = NativeBridge.messages(handle, request.bytes()).json() as JSONObject
                page.getJSONArray("messages").objects().map { item ->
                    Message(
                        item.getString("id"), item.messageText(), item.getString("direction") == "outgoing",
                        item.getLong("created_at_unix_ms"), item.getString("status"),
                        item.optJSONObject("reply")?.quote(), item.reactions(), item.attachment(),
                        item.getString("body"), !item.isNull("call_history_event") || item.getString("id").startsWith("call-history:"),
                    )
                }
            }
            if (summary != null) tail = Tail(dialogKey, checkNotNull(revision), summary.optString("latest_message_id"),
                summary.optString("last_attachment_message_id"), messages)
            messages
        }

    /** What a picked file is; a picture or a video by its type, unless it is to go as a file. */
    suspend fun describe(uri: Uri, asFile: Boolean): PickedDocument = withContext(Dispatchers.IO) {
        try {
            require(uri.scheme == "content")
            val fields = arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
            val type = app.contentResolver.getType(uri).orEmpty()
            val kind = when {
                asFile -> SendAs.FILE
                type.startsWith("image/") && type != "image/gif" && type != "image/svg+xml" -> SendAs.PHOTO
                type.startsWith("video/") -> SendAs.VIDEO
                else -> SendAs.FILE
            }
            app.contentResolver.query(uri, fields, null, null, null).use { cursor ->
                check(cursor != null && cursor.moveToFirst())
                val at = cursor.getColumnIndex(fields[0])
                val name = (if (at < 0) null else cursor.getString(at))
                    .orEmpty().filterNot { it.isISOControl() || it.category == CharCategory.FORMAT || it in "/\\" }
                    .trim().ifBlank { "file" }
                val index = cursor.getColumnIndex(fields[1])
                val size = if (index < 0 || cursor.isNull(index)) null else cursor.getLong(index).takeIf { it >= 0 }
                PickedDocument(uri, name, size, kind)
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            throw IllegalStateException(tr("Не удалось прочитать сведения о файле."))
        }
    }

    /** Takes the files in and sends them as the desktop app does: albums of up to 12, the caption with the first.
     *  Returns what did not go: one that fails stops the rest. */
    suspend fun sendDocuments(key: String, documents: List<PickedDocument>, caption: String, reply: String?,
                              progress: (Float) -> Unit): List<PickedDocument> = coroutineScope {
        val files = JSONArray()
        val watch = launch {
            while (true) {
                progress((files.length() + taken()) / documents.size)
                delay(300)
            }
        }
        try {
            for (document in documents) files.put(runLong(when (document.kind) {
                SendAs.PHOTO -> tr("Не удалось подготовить фотографию. Выберите другой снимок.")
                else -> tr("Не удалось прочитать файл. Проверьте доступ и свободное место.")
            }) { current -> outgoing(current, document) })
        } finally {
            watch.cancel()
        }
        runSafely("Не удалось отправить.") { sendFiles(key, files, caption, reply) }
            .let { sent -> documents.filterIndexed { at, _ -> at !in sent } }
    }

    /** The file being taken in and its size: the core reads on through this very descriptor. */
    @Volatile private var taking: Pair<ParcelFileDescriptor, Long>? = null

    private fun taken(): Float = taking?.let { (file, size) ->
        try {
            Os.lseek(file.fileDescriptor, 0, OsConstants.SEEK_CUR).toFloat() / size
        } catch (_: Exception) {
            1f // Done, and closed meanwhile.
        }
    }?.coerceIn(0f, 1f) ?: 0f

    private fun outgoing(current: Long, document: PickedDocument): JSONObject {
        require(document.uri.scheme == "content")
        if (document.kind == SendAs.PHOTO) return preparePicture(app, document.uri).use {
            outgoing(stage(current, it), document.name.substringBeforeLast('.') + ".jpg").put("as_photo", true)
        }
        val video = if (document.kind == SendAs.VIDEO) videoPresentation(app, document.uri) else null
        return checkNotNull(app.contentResolver.openFileDescriptor(document.uri, "r")).use {
            if (it.statSize > 0) taking = it to it.statSize
            try {
                outgoing(stage(current, it), document.name).put("video", video)
            } finally {
                taking = null
            }
        }
    }

    private fun outgoing(path: String, name: String) =
        JSONObject().put("source_file_path", path).put("display_file_name", name)

    /** The file, encrypted, into the core's storage; the path is what the core sends it by. */
    private fun stage(current: Long, file: ParcelFileDescriptor, kind: String = "file", extra: JSONObject = JSONObject()): String =
        (NativeBridge.stageFile(current, extra.put("kind", kind).bytes(), file.fd).json() as JSONObject).getString("path")

    /** The places in [files] of those that went. */
    private fun sendFiles(key: String, files: JSONArray, caption: String, reply: String?): Set<Int> {
        val request = JSONObject().put("body", caption).put("reply_to", reply).put("files", files)
        val outcome = if (key.startsWith(GROUP_PREFIX)) {
            NativeBridge.sendGroupFiles(handle, request.put("group_id", key.removePrefix(GROUP_PREFIX)).bytes()).json()
        } else {
            NativeBridge.sendFiles(handle, request.put("dialog_key", key).put("media_protection_mode", "e2ee_media").bytes()).json()
        } as JSONObject
        tail = null
        return outcome.getJSONArray("sent").let { sent -> (0 until sent.length()).map(sent::getInt).toSet() }
    }

    /** One file with its kind (`as_photo`, `as_voice`, `as_video_note`). */
    private fun sendFile(key: String, path: String, name: String, kind: String?, caption: String, reply: String?) {
        val request = JSONObject().put("body", caption).put("reply_to", reply).put("source_file_path", path)
            .put("display_file_name", name).put("as_photo", kind == "photo").put("as_voice", kind == "voice")
            .put("as_video_note", kind == "video_note")
        if (key.startsWith(GROUP_PREFIX)) {
            NativeBridge.sendGroupFile(handle, request.put("group_id", key.removePrefix(GROUP_PREFIX)).bytes()).json()
        } else {
            NativeBridge.sendFile(handle, request.put("dialog_key", key).put("media_protection_mode", "e2ee_media").bytes()).json()
        }
        tail = null
    }

    internal suspend fun sendDescriptor(key: String, name: String, file: ParcelFileDescriptor) =
        runSafely("Не удалось отправить файл.") { sendFile(key, stage(handle, file), name, null, "", null) }

    suspend fun sendVoice(key: String, recording: ParcelFileDescriptor, waveform: ByteArray, reply: String?) {
        val message = tr("Не удалось отправить запись. Попробуйте ещё раз.")
        val path = runLong(message) { current ->
            recording.rewind()
            stage(current, recording, "voice", JSONObject().put("waveform_b64", Base64.encodeToString(waveform, Base64.NO_WRAP)))
        }
        runSafely(message) { sendFile(key, path, "voice.ogg", "voice", "", reply) }
    }

    suspend fun sendVideoNote(key: String, recording: ParcelFileDescriptor, reply: String?) {
        val message = tr("Не удалось отправить запись. Попробуйте ещё раз.")
        val path = runLong(message) { current ->
            recording.rewind()
            val preview = JSONObject().put("preview_b64", notePreview(recording).orEmpty())
            recording.rewind()
            stage(current, recording, "video_note", preview)
        }
        runSafely(message) { sendFile(key, path, "video.mp4", "video_note", "", reply) }
    }

    /** A picture, voice or video message the chat shows comes back to where one that asks for itself goes. */
    suspend fun transfer(id: String, action: Transfer, shown: Boolean) = runSafely("Не удалось изменить загрузку файла.") {
        val request = JSONObject().put("message_id", id).bytes()
        val response = when (action) {
            Transfer.DOWNLOAD -> if (shown) NativeBridge.fetchShown(handle, request) else NativeBridge.download(handle, request)
            Transfer.PAUSE -> NativeBridge.pauseDownload(handle, request)
            Transfer.RESUME -> NativeBridge.resumeDownload(handle, request)
            Transfer.CANCEL -> NativeBridge.cancelDownload(handle, request)
        }.json() as JSONObject
        check(response.getString("id") == id)
        tail = null
    }

    /** Into the phone's own gallery (a photo or a video) or its Downloads. */
    suspend fun saveToPhone(id: String, file: Attachment) = runLong("Не удалось сохранить копию файла.") { current ->
        savedCopy(app, file) { exportFile(current, id, it) }
    }

    internal suspend fun saveDescriptor(id: String, file: ParcelFileDescriptor) =
        runLong("Не удалось сохранить файл.") { exportFile(it, id, file) }

    private fun exportFile(current: Long, id: String, file: ParcelFileDescriptor) {
        val request = JSONObject().put("message_id", id)
        check(NativeBridge.exportFile(current, request.bytes(), file.fd).json() === JSONObject.NULL)
    }

    /** A file read from the core by place, also while it is still downloading; null — it cannot be. */
    suspend fun openMedia(id: String): MediaFile? = try {
        runLong("") { current ->
            val opened = NativeBridge.openStream(current, JSONObject().put("message_id", id).bytes()).json() as JSONObject
            MediaFile(opened.getLong("stream"), opened.getLong("size_bytes"))
        }
    } catch (e: CancellationException) {
        throw e
    } catch (_: IllegalStateException) {
        null
    }

    /** Messages on their way to another chat, an album as an album; a file is not copied: both messages share it. */
    suspend fun forward(key: String, messages: List<Message>) {
        var at = 0
        while (at < messages.size) {
            val message = messages[at]
            val file = message.attachment
            val album = file?.album
            val part = if (album == null) listOf(message) else messages.drop(at).takeWhile { it.attachment?.album == album }
            at += part.size
            if (file == null) send(key, message.body)
            else runSafely("Не удалось переслать. Проверьте, скачан ли файл.") {
                if (!file.shown && part.size == 1) return@runSafely sendFile(key, checkNotNull(file.path), file.name, file.kind, message.body, null)
                val files = JSONArray(part.map { again(checkNotNull(it.attachment)) })
                check(sendFiles(key, files, part.firstOrNull { it.body.isNotBlank() }?.body.orEmpty(), null).size == part.size)
            }
        }
    }

    private fun again(file: Attachment) = outgoing(checkNotNull(file.path), file.name).put("as_photo", file.kind == "photo")
        .put("video", if (file.kind != "video") null else JSONObject().put("kind", "video").put("width", file.width)
            .put("height", file.height).put("preview_jpeg_b64", file.preview).put("duration_ms", file.duration))

    suspend fun changes(key: String) = runSafely("Не удалось обновить чат.") {
        val request = JSONObject().put("dialog_key", key)
        val data = NativeBridge.messageActions(handle, request.bytes()).json() as JSONObject
        val deleted = data.getJSONArray("deleted")
        MessageChanges(data.getJSONArray("pinned").objects().map { it.quote() },
            (0 until deleted.length()).mapTo(mutableSetOf()) { deleted.getString(it) })
    }

    suspend fun pin(id: String, pinned: Boolean) = runSafely("Не удалось изменить закрепление.") {
        val request = JSONObject().put("message_id", id).put("pinned", pinned)
        check(NativeBridge.pin(handle, request.bytes()).json() === JSONObject.NULL)
    }

    suspend fun deleteMessage(id: String, everyone: Boolean) = runSafely("Не удалось удалить сообщение.") {
        val request = JSONObject().put("message_id", id).put("for_everyone", everyone)
        check(NativeBridge.deleteMessage(handle, request.bytes()).json() === JSONObject.NULL)
        tail = null
    }

    suspend fun react(id: String, emoji: String) = runSafely("Не удалось изменить реакцию.") {
        val request = JSONObject().put("message_id", id).put("emoji", emoji)
        check(NativeBridge.react(handle, request.bytes()).json() === JSONObject.NULL)
        tail = null
    }

    /** [mentions]: accounts chosen in the list of names; the core binds the names typed by hand. */
    suspend fun send(dialogKey: String, text: String, replyTo: String? = null, mentions: List<String> = emptyList()) = runSafely("Не удалось отправить сообщение.") {
        require(text.isNotBlank())
        if (dialogKey.startsWith(GROUP_PREFIX)) {
            val request = JSONObject().put("group_id", dialogKey.removePrefix(GROUP_PREFIX)).put("body", text)
            if (replyTo != null) request.put("reply_to", replyTo)
            if (mentions.isNotEmpty()) request.put("mentions", JSONArray(mentions))
            NativeBridge.sendGroupText(handle, request.bytes()).json()
            tail = null
            return@runSafely
        }
        val request = JSONObject().put("dialog_key", dialogKey).put("body", text)
        if (replyTo != null) request.put("reply_to", replyTo)
        val message = NativeBridge.send(handle, request.bytes()).json() as JSONObject
        check(message.getString("id").isNotBlank() && message.getString("direction") == "outgoing")
        tail = null
    }

    suspend fun markRead(dialogKey: String) = runSafely("Не удалось отметить чат прочитанным.") {
        val response = NativeBridge.markRead(handle, JSONObject().put("dialog_key", dialogKey).bytes())
        check(response.json() === JSONObject.NULL)
    }
}

/**
 * Whether traffic on the default network is counted: `metered`, `unmetered` or `unknown`.
 * Roaming counts as metered whatever the network says. A VPN reports its own capability,
 * which Android derives from the networks underneath it.
 */
internal fun linkCost(context: Context): String {
    val manager = context.getSystemService(ConnectivityManager::class.java) ?: return "unknown"
    val caps = try {
        manager.activeNetwork?.let(manager::getNetworkCapabilities)
    } catch (_: RuntimeException) {
        null
    } ?: return "unknown"
    val free = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) ||
        (Build.VERSION.SDK_INT >= 30 &&
            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_TEMPORARILY_NOT_METERED))
    val home = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_ROAMING)
    return if (free && home) "unmetered" else "metered"
}

private fun contactRequest(id: String) = JSONObject().put("contact_id", id).bytes()

internal fun JSONObject.bytes() = toString().encodeToByteArray()

internal fun ByteArray.json(): Any = try {
    val result = JSONTokener(decodeToString(throwOnInvalidSequence = true)).nextValue()
    check(result !is JSONObject || (!result.has("error") && result.opt("ok") != false))
    checkNotNull(result)
} finally {
    fill(0)
}

internal fun JSONArray.objects() = List(length()) { getJSONObject(it) }

/** A reply that is null on success, or an error envelope. */
internal fun ByteArray?.done() {
    this?.json()
}

private fun JSONArray.strings() = List(length()) { getString(it) }

/**
 * A text the core made for people (omni-types `ui_text`): U+E000, then a JSON array of a Russian
 * template with `{0}`, `{1}` and its values. Plain text comes back as it is.
 */
internal fun coreText(text: String): String {
    if (!text.startsWith('\uE000')) return text
    val parts = try { JSONArray(text.substring(1)) } catch (_: org.json.JSONException) { return text }
    if (parts.length() == 0) return ""
    return tr(parts.optString(0), *Array(parts.length() - 1) { coreText(parts.optString(it + 1)) })
}
internal fun JSONObject.optLongOrNull(key: String) = if (!has(key) || isNull(key)) null else getLong(key)

internal fun JSONObject.optional(key: String) = if (isNull(key)) null else getString(key).takeIf { it.isNotBlank() }

/** A group's or a member's photo: the file is named by its content, so the path tells one from another. */
private fun JSONObject.pictureSource() = optional("avatar_path")?.let { AvatarSource(it, it) }

private fun JSONObject.avatarSource() = optional("public_avatar_hash_hex")?.let { hash ->
    optional("public_avatar_image_path")?.let { AvatarSource(hash, it) }
}

private fun JSONObject.quote() = Quote(getString("message_id"), getBoolean("from_me"), getString("text"))

/** A group's dialog key: `group:` and its id. */
const val GROUP_PREFIX = "group:"

private fun JSONObject.reactions() = optJSONArray("reactions")?.objects()?.map {
    Reaction(it.getString("emoji"), it.getInt("count"), it.getBoolean("mine"))
}.orEmpty()

private fun JSONObject.attachment() = optJSONObject("attachment")?.let {
    val media = it.optJSONObject("presentation")
    Attachment(it.getString("file_name"), it.getLong("file_size_bytes"), it.getString("state"),
        it.getLong("bytes_transferred"), it.optBoolean("local_blob_available"),
        media?.optString("kind"), media?.optional("preview_jpeg_b64"),
        media?.optInt("duration_ms") ?: 0, media?.optInt("width") ?: 0, media?.optInt("height") ?: 0,
        media?.optional("waveform_b64"), it.optional("local_copy_path"),
        it.optJSONObject("album")?.getString("id"), it.optJSONObject("album")?.optInt("index") ?: 0,
        it.optBoolean("opens_as_program"))
}

/** A group from the core's list (not one deleted here), its last line, and (unread, last activity). */
private fun JSONObject.toGroup(): Triple<GroupInfo, String, Pair<Int, Long>>? {
    val status = optString("my_status")
    if (status == "deleted") return null
    return Triple(
        GroupInfo(getString("group_id"), coreText(getString("name")), getString("dialog_key"),
            optString("my_role") == "admin", status, optInt("active_member_count", optInt("member_count")),
            optBoolean("newcomer_history", true), pictureSource()),
        coreText(optString("last_message_preview")),
        optInt("unread_count") to optLong("last_activity_unix_ms"),
    )
}

private fun JSONObject.toContact(): Contact? {
    if (!isNull("removed_at_unix_ms") || getBoolean("is_blocked")) return null
    val pending = when (getString("relationship_state")) {
        "pending" -> true
        "approved" -> false
        else -> return null
    }
    // A contact added by Omni-ID without a name is named by its account id until its profile comes:
    // the person's own name is shown over that placeholder, as on Windows.
    val accountId = optional("remote_account_id")
    val name = getString("petname").takeIf { it.isNotBlank() && it != accountId }
        ?: optional("public_display_name") ?: tr("Контакт")

    return Contact(
        getString("contact_id"), name, pending,
        if (isNull("primary_dialog_key")) null else getString("primary_dialog_key"),
        outgoing = pending && optString("pending_request_direction") != "incoming",
        accountId = accountId,
        avatar = avatarSource(),
        recent = !pending && optBoolean("has_met") && optional("remote_instance_id") != null && heardRecently(),
    )
}

private const val RECENT_MS = 5 * 60_000L

private fun JSONObject.heardRecently(): Boolean {
    val heard = optLongOrNull("presence_last_activity_at_unix_ms") ?: optLongOrNull("presence_last_seen_at_unix_ms")
    return optString("presence_state").lowercase() in setOf("online", "recently", "recent") ||
        (heard != null && System.currentTimeMillis() - heard <= RECENT_MS)
}

/** How a call went, in the words of the desktop. */
private fun JSONObject.callText(): String {
    val outgoing = getString("direction") == "outgoing"
    val kind = if (outgoing) tr("Исходящий звонок") else tr("Входящий звонок")
    if (optBoolean("remote_control")) return tr("Сеанс управления")
    val connected = !isNull("connected_at_unix_ms") && !isNull("duration_seconds")
    val said = when (optString("outcome")) {
        "missed" -> if (outgoing) tr("Нет ответа") else tr("Пропущенный звонок")
        "cancelled" -> if (outgoing) tr("Отменённый звонок") else tr("Пропущенный звонок")
        "declined" -> tr("Отклонённый звонок")
        "busy" -> kind + " · " + tr("Занято")
        "connection_lost" -> kind + " · " + tr("связь прервалась")
        "failed" -> tr("Звонок не удался")
        else -> kind
    }
    return if (connected) said + " · " + clock(getLong("duration_seconds")) else said
}

/** 0:38, 1:02:07. */
internal fun clock(seconds: Long): String =
    if (seconds >= 3600) "%d:%02d:%02d".format(seconds / 3600, seconds / 60 % 60, seconds % 60)
    else "%d:%02d".format(seconds / 60, seconds % 60)

private fun JSONObject.messageText(): String {
    val body = getString("body")
    return when {
        !isNull("call_history_event") -> getJSONObject("call_history_event").callText()
        !isNull("attachment") -> {
            val file = getJSONObject("attachment")
            val title = when (file.optJSONObject("presentation")?.optString("kind")) {
                "photo" -> tr("Фото")
                "video" -> tr("Видео")
                "voice" -> tr("Голосовое сообщение")
                "video_note" -> tr("Видеосообщение")
                else -> file.getString("file_name")
            }
            if (body.isBlank()) title else "$title\n$body"
        }
        else -> body
    }
}

/** A device of our own account. */
data class OwnDevice(
    val id: String, val label: String, val thisDevice: Boolean, val revoked: Boolean, val revokedAt: Long?,
    val online: Boolean, val new: Boolean,
)

/** An act signed with the profile's password: done, or what it waits for first. */
sealed interface Signed<out T> {
    data class Done<T>(val value: T) : Signed<T>
    /** The screen-lock key is gone (the screen lock was removed): the phrase sets the protection up. */
    data object NeedsPhrase : Signed<Nothing>
    /** The screen-lock confirmation ran out before the act was signed. */
    data object NeedsScreenLock : Signed<Nothing>
}

/** What moving the account to a new working key did. */
data class KeyMove(val version: Long, val kept: Int)

/** How this phone is named among the account's devices: its model, as a computer by its name. */
internal fun deviceLabel(): String {
    val model = android.os.Build.MODEL.orEmpty().trim()
    val maker = android.os.Build.MANUFACTURER.orEmpty().trim().replaceFirstChar { it.uppercase() }
    return when {
        model.isEmpty() -> "Android"
        maker.isEmpty() || model.startsWith(maker, ignoreCase = true) -> model
        else -> "$maker $model"
    }.take(64)
}

/** How a contact is reached: in full, and in a word or two for where the full line has no room. */
data class LinkLine(val full: String, val short: String = full, val presence: Presence = Presence.NONE)
