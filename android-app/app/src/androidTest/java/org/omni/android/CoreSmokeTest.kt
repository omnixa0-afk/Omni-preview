package org.omni.android

import android.content.Context
import android.content.ContextWrapper
import android.content.ContentValues
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.ExifInterface
import android.provider.MediaStore
import org.omni.android.core.preparePicture
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import android.os.ParcelFileDescriptor
import org.omni.android.core.Transfer
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Test
import org.omni.android.core.OmniCore
import org.omni.android.core.Leaving
import org.omni.android.core.NativeBridge

/** Run only on a disposable emulator. Never use the app's actual database for this test. */
class CoreSmokeTest {
    @Test fun boundedPictureHonoursOrientationAndDropsLocation() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext
        val resolver = app.contentResolver
        val row = ContentValues().apply {
            put(MediaStore.Images.Media.DISPLAY_NAME, "omni-test-${System.nanoTime()}.jpg")
            put(MediaStore.Images.Media.MIME_TYPE, "image/jpeg")
            put(MediaStore.Images.Media.IS_PENDING, 1)
        }
        val uri = checkNotNull(resolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, row))
        try {
            val bitmap = Bitmap.createBitmap(3000, 1500, Bitmap.Config.ARGB_8888)
            checkNotNull(resolver.openOutputStream(uri)).use {
                check(bitmap.compress(Bitmap.CompressFormat.JPEG, 90, it))
            }
            bitmap.recycle()
            checkNotNull(resolver.openFileDescriptor(uri, "rw")).use {
                val exif = ExifInterface(it.fileDescriptor)
                exif.setAttribute(ExifInterface.TAG_ORIENTATION, "6")
                exif.setAttribute(ExifInterface.TAG_GPS_LATITUDE, "1/1,2/1,3/1")
                exif.setAttribute(ExifInterface.TAG_GPS_LATITUDE_REF, "N")
                exif.saveAttributes()
            }
            preparePicture(app, uri).use { file ->
                val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                BitmapFactory.decodeFileDescriptor(file.fileDescriptor, null, bounds)
                check(bounds.outWidth == 1280 && bounds.outHeight == 2560)
                check(ExifInterface(file.fileDescriptor).getAttribute(ExifInterface.TAG_GPS_LATITUDE) == null)
            }
        } finally {
            resolver.delete(uri, null, null)
        }
    }

    private class Sandbox(context: Context, val subdir: String = "instrumentation") : ContextWrapper(context) {
        override fun getApplicationContext(): Context = this
        override fun getNoBackupFilesDir(): File =
            File(super.getNoBackupFilesDir(), subdir).apply { mkdirs() }
    }

    @Test fun recoverSameIdentityWithoutReplacingAnExistingProfile() = runBlocking {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val directory = java.nio.file.Files.createTempDirectory(context.noBackupFilesDir.toPath(), "restore").toFile()
        val original = OmniCore(Sandbox(context, directory.name + "/source"))
        val restored = OmniCore(Sandbox(context, directory.name + "/destination"))
        try {
            check(original.open() == null)
            val abandoned = original.prepare()
            original.close()
            check(original.open() == null)
            val words = original.prepare()
            check(abandoned != words)
            check(original.profile() == null)
            original.restore("Source", words)
            check(runCatching { original.prepare() }.isFailure)
            val id = checkNotNull(original.profile()).id
            original.close()
            check(restored.open() == null)
            check(runCatching { restored.restore("Mobile", "invalid") }.isFailure)
            check(restored.profile() == null)
            check(restored.restore("Mobile", words.replace(" ", "  ")).id == id)
            check(runCatching { restored.restore("Replacement", words) }.isFailure)
            restored.close()
            check(restored.open()?.id == id)
        } finally {
            original.close()
            restored.close()
            directory.deleteRecursively()
        }
        Unit
    }

    /** The phrase, a backup, sign-out with the phrase back in, delete, and the backup restored. */
    // A group on one phone: what the bindings and parsing of groups need, without a second member.
    @Test fun groupIsCreatedWrittenRenamedAndDeleted() = runBlocking {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val directory = java.nio.file.Files.createTempDirectory(context.noBackupFilesDir.toPath(), "group").toFile()
        val core = OmniCore(Sandbox(context, directory.name + "/phone"))
        try {
            check(core.open() == null)
            core.restore("Admin", core.prepare())
            val group = core.createGroup("Друзья")
            check(group.dialogKey == org.omni.android.core.GROUP_PREFIX + group.id && group.admin)
            val chat = core.chats().single { it.group != null }
            check(chat.contact == null && chat.name == "Друзья" && chat.group?.status == "member")

            // The group's own line («Группа «Друзья» создана») comes as a core text, shown decoded.
            val created = core.messages(group.dialogKey).first { it.system }
            check("Друзья" in created.text && !created.text.startsWith('\uE000') && created.sender == null)

            core.send(group.dialogKey, "Привет, группа")
            val line = core.messages(group.dialogKey).last { !it.system }
            check(line.outgoing && line.body == "Привет, группа" && line.sender == null)
            core.react(line.id, "👍")
            check(core.messages(group.dialogKey).last { !it.system }.reactions.single().mine)
            core.markRead(group.dialogKey)

            // A file from the phone goes into the group (the descriptor path routes `group:` keys).
            val note = File(directory, "note.txt").apply { writeText("в группу") }
            ParcelFileDescriptor.open(note, ParcelFileDescriptor.MODE_READ_ONLY).use {
                core.sendDescriptor(group.dialogKey, "note.txt", it)
            }
            val file = core.messages(group.dialogKey).last { it.attachment != null }
            check(file.outgoing && file.attachment?.name == "note.txt" && file.attachment.size == note.length())

            val me = core.members(group.id).single()
            check(me.me && me.admin && me.status == "member")
            check(core.sentInvites(group.id).isEmpty() && core.groupInvites().isEmpty())

            core.renameGroup(group.id, "Семья")
            core.setNewcomerHistory(group.id, false)
            val renamed = core.chats().single { it.group != null }
            check(renamed.name == "Семья" && renamed.group?.newcomerHistory == false)

            core.deleteGroup(group.id)
            check(core.chats().none { it.group?.id == group.id && it.group.status == "member" })
        } finally {
            core.close()
            directory.deleteRecursively()
        }
    }

    @Test fun profileLeavesAndComesBackFromItsBackup() = runBlocking {
        val context = InstrumentationRegistry.getInstrumentation().targetContext
        val directory = java.nio.file.Files.createTempDirectory(context.noBackupFilesDir.toPath(), "lifecycle").toFile()
        val core = OmniCore(Sandbox(context, directory.name + "/phone"))
        val copy = File(directory, "copy.omnibackup")
        try {
            check(core.open() == null)
            val words = core.prepare()
            val id = core.restore("Life", words).id
            // The account's one device is this phone, named by its model.
            val device = core.ownDevices().single()
            check(device.thisDevice && !device.revoked && !device.new && device.label == org.omni.android.core.deviceLabel())
            check(!core.takenBack())
            check((core.recoveryPhrase() as org.omni.android.core.PhraseAccess.Shown).phrase == words)
            core.exportBackup(android.net.Uri.fromFile(copy))
            check(copy.length() > 0)

            core.leave(core.prepareLeaving(Leaving.SIGN_OUT))
            check(core.profile() == null && core.closedProfile() == "Life")
            core.close()
            check(core.open() == null && core.closedProfile() == "Life")
            check(runCatching { core.recoveryPhrase() }.isFailure)
            check(runCatching { core.unlock(words.split(" ").reversed().joinToString(" ")) }.isFailure)
            check(core.unlock(words).id == id)

            core.leave(core.prepareLeaving(Leaving.DELETE))
            check(core.profile() == null && core.closedProfile() == null)
            core.close()
            check(core.open() == null && core.closedProfile() == null)

            val picked = core.stageBackup(android.net.Uri.fromFile(copy))
            check(core.importBackup(picked, words).id == id)
            check(!picked.exists())
            core.close()
            check(core.open()?.id == id)
        } finally {
            core.close()
            directory.deleteRecursively()
        }
        Unit
    }

    /** Disposable emulator on Wi-Fi, without a system VPN. Inject only interface
     * observations, leaving routing and all Android settings untouched. */
    @Test fun adaptersFollowTunnelAndClearOnStop() = runBlocking {
        val base = InstrumentationRegistry.getInstrumentation().targetContext
        val dir = java.nio.file.Files.createTempDirectory(base.noBackupFilesDir.toPath(), "adapters").toFile()
        val core = OmniCore(Sandbox(base, dir.name))
        try {
            check(core.open() == null)
            core.restore("Adapter test", core.prepare())
            core.startMesh()
            val initial = core.networkAdapters()
            val route = initial.getString("status_ipv4")
            val interfaces = initial.getJSONArray("adapters")
            check(route.isNotBlank() && (0 until interfaces.length()).any {
                interfaces.getJSONObject(it).getString("ipv4") == route
            })
            val lan = "192.168.72.53"
            check(lan != route)
            val tunnel = """{"name":"tun0","hardware":false,"gateways":[],"addresses":["$route"]}"""
            val card = """{"name":"wlan0","hardware":true,"gateways":["192.168.1.1:0"],"addresses":["$lan"]}"""
            suspend fun expect(snapshot: String, address: String) {
                check(NativeBridge.adapters(snapshot.encodeToByteArray()))
                withTimeout(12_000) {
                    while (core.networkAdapters().getString("status_ipv4") != address) delay(250)
                }
            }
            expect("[$tunnel,$card]", lan)
            expect("[$tunnel]", route)
            // A split route already using Wi-Fi must ignore an unrelated VPN.
            expect("[$card,${tunnel.replace(route, "172.19.0.1")}]", route)
            core.stopMesh()
            check(core.networkAdapters().getJSONArray("adapters").length() == 0)
            core.startMesh()
            check(core.networkAdapters().getString("status_ipv4") == route)
            if (InstrumentationRegistry.getArguments().getString("cycleWifi") == "true") {
                check(android.os.Build.MODEL.contains("sdk", ignoreCase = true))
                val shell = InstrumentationRegistry.getInstrumentation().uiAutomation
                fun wifi(action: String) {
                    ParcelFileDescriptor.AutoCloseInputStream(
                        shell.executeShellCommand("svc wifi $action")
                    ).use { it.readBytes() }
                }
                suspend fun waitForWifi(available: Boolean) = withTimeout(30_000) {
                    while (true) {
                        val rows = core.networkAdapters().getJSONArray("adapters")
                        val found = (0 until rows.length()).any {
                            rows.getJSONObject(it).getString("ipv4") == route
                        }
                        if (found == available) break
                        delay(250)
                    }
                }
                try {
                    wifi("disable")
                    waitForWifi(false)
                } finally {
                    wifi("enable")
                }
                waitForWifi(true)
            }
        } finally {
            core.close()
            dir.deleteRecursively()
        }
        Unit
    }

    @Test fun profileAndDirectMesh() = runBlocking {
        val internet = InstrumentationRegistry.getArguments().getString("internet") == "true"
        val base = InstrumentationRegistry.getInstrumentation().targetContext
        val temporary = if (internet) java.nio.file.Files.createTempDirectory(
            base.noBackupFilesDir.toPath(), "internet").toFile() else null
        val context = Sandbox(base, temporary?.name ?: "instrumentation")
        val core = OmniCore(context)
        try {
            val name = "Android 🚀"
            if (core.open() == null) core.restore(name, core.prepare())
            val profile = checkNotNull(core.profile())
            check(profile.name == name && profile.id.isNotBlank())
            core.close()
            check(core.open() == profile)
            core.startMesh(allowInternet = internet)
            check(core.internet == internet)
            check(core.invite().startsWith("om4:"))
            core.contacts()
            val existing = core.chats().map { it.dialogKey }.toSet()
            val token = InstrumentationRegistry.getArguments().getString("peerInvite")
            if (token != null) {
                val revision = NativeBridge.waitNotes(0, 0)
                core.acceptInvite(token)
                withTimeout(120_000) {
                    while (true) {
                        val chat = core.chats().firstOrNull {
                            it.dialogKey !in existing && it.preview == "Windows → Android 🚀"
                        }
                        if (chat != null && core.messages(chat.dialogKey).any { !it.outgoing && it.text == chat.preview }) {
                            check(NativeBridge.waitNotes(revision, 2000) != revision)
                            check(core.takeNotes().any { it.key == chat.dialogKey })
                            check(core.takeNotes().isEmpty())
                            core.markRead(chat.dialogKey)
                            val source = core.messages(chat.dialogKey).last { !it.outgoing }
                            val card = core.card(checkNotNull(chat.contact).id)
                            check(card.contact.accountId == checkNotNull(chat.contact).accountId)
                            check(core.card(checkNotNull(chat.contact).id, verify = true).number == card.number)
                            check(source.body == chat.preview && !source.isCall)
                            core.react(source.id, "👍")
                            check(core.messages(chat.dialogKey).first { it.id == source.id }
                                .reactions.any { it.emoji == "👍" && it.mine })
                            core.send(chat.dialogKey, "Android reply", source.id)
                            val reply = core.messages(chat.dialogKey).last { it.outgoing }.reply
                            check(reply?.id == source.id && reply.text == source.text)
                            val reaction = InstrumentationRegistry.getArguments().getString("peerReaction")
                            if (reaction == null) delay(5_000) else {
                                while (core.messages(chat.dialogKey).last { it.outgoing }.reactions
                                        .none { !it.mine && it.emoji == reaction }) delay(500)
                            }
                            if (InstrumentationRegistry.getArguments().getString("documents") == "true") {
                                exchangeFiles(core, chat.dialogKey, context)
                            }
                            if (InstrumentationRegistry.getArguments().getString("paging") == "true") {
                                // Dedicated test peer only. Put the quoted message beyond the first page.
                                repeat(OmniCore.PAGE_SIZE) { core.send(chat.dialogKey, "page-$it") }
                                val recent = core.messages(chat.dialogKey)
                                check(recent.size == OmniCore.PAGE_SIZE)
                                check(recent.map { it.text }.toSet() == (0 until OmniCore.PAGE_SIZE).map { "page-$it" }.toSet())
                                val earlier = core.messages(chat.dialogKey, recent.first())
                                check(earlier.size == 2 && earlier.first().id == source.id)
                                check(earlier.last().reply?.id == source.id)
                                check(earlier.first().reactions.any { it.mine && it.emoji == "👍" })
                            }
                            if (InstrumentationRegistry.getArguments().getString("actions") == "true") {
                                core.pin(source.id, true)
                                check(core.changes(chat.dialogKey).pinned.any { it.id == source.id })
                                core.pin(source.id, false)
                                check(core.changes(chat.dialogKey).pinned.none { it.id == source.id })
                                core.forward(chat.dialogKey, listOf(source))
                                val sent = core.messages(chat.dialogKey).last { it.outgoing }
                                check(sent.body == source.body && sent.reply == null && sent.id != source.id)
                                core.deleteMessage(sent.id, everyone = false)
                                check(sent.id in core.changes(chat.dialogKey).deleted)
                                check(core.messages(chat.dialogKey).none { it.id == sent.id })
                            }
                            break
                        }
                        delay(1_000)
                    }
                }
            }
            if (internet) {
                core.startMesh(allowInternet = false)
                check(!core.internet)
            }
            core.stopMesh()
        } finally {
            core.close()
            temporary?.deleteRecursively()
        }
    }

    private suspend fun exchangeFiles(core: OmniCore, key: String, context: Context) {
        val file = File.createTempFile("exchange", ".bin", context.cacheDir)
        try {
            val block = ByteArray(65536) { (it % 251).toByte() }
            file.outputStream().use { stream -> repeat(17) { stream.write(block) } }
            check(core.messages(key).none { it.attachment != null })
            ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY).use {
                core.sendDescriptor(key, "Android 📎.bin", it)
            }
            val outgoing = core.messages(key).last { it.outgoing }
            check(outgoing.attachment?.local == true)
            while (core.messages(key).none { !it.outgoing && it.attachment != null }) delay(500)
            val incoming = core.messages(key).last { !it.outgoing && it.attachment != null }
            check(incoming.attachment?.name == "Ответ.bin")
            core.transfer(incoming.id, Transfer.DOWNLOAD, shown = false)
            while (core.messages(key).none { it.id == incoming.id && it.attachment?.local == true }) delay(500)
            core.close()
            checkNotNull(core.open())
            for (message in listOf(incoming, outgoing)) {
                ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_WRITE_ONLY or ParcelFileDescriptor.MODE_TRUNCATE).use {
                    core.saveDescriptor(message.id, it)
                }
                file.inputStream().buffered().use { stream ->
                    val expected = if (message.outgoing) block else block.reversedArray()
                    repeat(17) {
                        val bytes = ByteArray(expected.size)
                        java.io.DataInputStream(stream).readFully(bytes)
                        check(bytes.contentEquals(expected))
                    }
                    check(stream.read() == -1)
                }
            }
            core.startMesh()
        } finally {
            file.delete()
        }
    }
}
