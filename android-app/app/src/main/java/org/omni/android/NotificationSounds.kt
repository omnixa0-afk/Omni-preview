package org.omni.android

import android.content.Context
import android.media.AudioAttributes
import android.media.MediaPlayer
import android.net.Uri
import org.omni.android.core.tr

/** Omni's message sounds, the same ids and names as on Windows (`res/raw/message_*`). */
object NotificationSounds {
    const val NONE = "none"
    const val DEFAULT = "message-barkhat"

    val messages = listOf(
        "message-puzyrek" to "Пузырёк", "message-kaplya" to "Капля", "message-farfor" to "Фарфор",
        "message-kivok" to "Кивок", "message-shelk" to "Шёлк", "message-bambuk" to "Бамбук",
        "message-svet" to "Свет", "message-barkhat" to "Бархат", "message-iskra" to "Искра",
        "message-vydokh" to "Выдох",
    )

    /** The ends of the ids of the call sounds: `incoming-…` rings, `outgoing-…` waits for an answer. */
    private val rings = listOf(
        "puls" to "Пульс", "rosa" to "Роса", "fetr" to "Фетр", "orbita" to "Орбита", "priliv" to "Прилив",
        "bambuk" to "Бамбук", "oreol" to "Ореол", "barkhat" to "Бархат", "prizma" to "Призма", "ekho" to "Эхо",
    )
    val incoming = rings.map { (id, name) -> "incoming-$id" to name }
    val outgoing = rings.map { (id, name) -> "outgoing-$id" to name }

    fun name(id: String?) = tr(when (id) {
        null -> "Как в настройках"
        NONE -> "Без звука"
        else -> (messages + incoming + outgoing).find { it.first == id }?.second ?: "Бархат"
    })

    /** The raw resource of a sound, or 0 for an id this build does not carry. */
    @android.annotation.SuppressLint("DiscouragedApi") // kept by res/raw/keep.xml
    fun resource(context: Context, id: String): Int =
        if (messages.none { it.first == id }) 0
        else context.resources.getIdentifier(id.replace('-', '_'), "raw", context.packageName)

    fun uri(context: Context, id: String): Uri? =
        resource(context, id).takeIf { it != 0 }?.let { Uri.parse("android.resource://${context.packageName}/$it") }

    val attributes: AudioAttributes = AudioAttributes.Builder()
        .setUsage(AudioAttributes.USAGE_NOTIFICATION)
        .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
        .build()

    /** Any sound, over and over until released; null when this build does not carry it. */
    fun loop(context: Context, id: String, attributes: AudioAttributes): MediaPlayer? {
        val player = MediaPlayer()
        return try {
            player.setAudioAttributes(attributes)
            source(context, id).use { player.setDataSource(it) }
            player.isLooping = true
            player.prepare()
            player.start()
            player
        } catch (_: java.io.IOException) {
            player.release()
            null
        }
    }

    // The call sounds are the desktop app's own files (assets/sounds), the message ones resources.
    private fun source(context: Context, id: String): android.content.res.AssetFileDescriptor {
        val resource = resource(context, id)
        return if (resource != 0) context.resources.openRawResourceFd(resource) else context.assets.openFd("sounds/$id.mp3")
    }

    private var preview: MediaPlayer? = null

    /** Play a sound once when it is picked. */
    fun play(context: Context, id: String?) {
        preview?.release()
        preview = null
        if (id == null || id == NONE) return
        preview = loop(context, id, attributes)?.apply {
            isLooping = false
            setOnCompletionListener { it.release(); if (preview === it) preview = null }
            setOnErrorListener { player, _, _ -> player.release(); if (preview === player) preview = null; true }
        }
    }
}
