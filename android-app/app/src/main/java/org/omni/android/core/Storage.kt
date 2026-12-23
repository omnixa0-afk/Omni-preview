package org.omni.android.core

import org.json.JSONArray
import org.json.JSONObject

/** What deleting some files takes away, and what of it can be had again. */
data class FilesGone(val files: Long, val bytes: Long, val again: Long, val lost: Long, val lostBytes: Long)

data class ChatStorage(
    val key: String, val lines: Long, val media: Long, val voice: Long, val files: Long, val total: Long, val attachments: Long,
    /** The chat's own term, in days (0: always); null — as every chat. */
    val days: Int?,
)

data class Storage(
    val database: Long, val attachments: Long, val free: Long?, val low: Boolean, val chats: List<ChatStorage>,
    /** How long messages and files are kept, in days; 0: always. */
    val historyDays: Int, val filesDays: Int,
)

/** How long things are kept: [what] is `history`, `files` or `chat` (then [key]); null [days] — as every chat. */
data class Term(val what: String, val days: Int?, val key: String? = null)

private fun JSONObject.gone() =
    FilesGone(getLong("files"), getLong("bytes"), getLong("again_files"), getLong("lost_files"), getLong("lost_bytes"))

private fun filter(key: String, before: Long?, atLeast: Long?) = JSONObject().put("dialog_key", key)
    .put("up_to_unix_ms", before ?: JSONObject.NULL).put("at_least_bytes", atLeast ?: JSONObject.NULL).bytes()

private fun Term.request() = JSONObject().put("what", what).put("days", days ?: JSONObject.NULL)
    .put("dialog_key", key ?: JSONObject.NULL).bytes()

suspend fun OmniCore.storage(): Storage = runLong("Не удалось прочитать хранилище.") { handle ->
    val all = NativeBridge.storageOverview(handle).json() as JSONObject
    Storage(all.getLong("database_bytes"), all.getLong("attachments_folder_bytes"), all.optLongOrNull("disk_free_bytes"),
        all.optBoolean("disk_low"), (all.get("chats") as JSONArray).objects().map {
            val media = it.getLong("media_bytes")
            val voice = it.getLong("voice_bytes")
            val files = it.getLong("file_bytes")
            ChatStorage(it.getString("dialog_key"), it.getLong("lines"), media, voice, files,
                it.getLong("text_bytes") + media + voice + files, it.getLong("attachments"), it.optLongOrNull("history_days")?.toInt())
        }, all.getInt("history_days"), all.getInt("files_days"))
}

suspend fun OmniCore.chatFiles(key: String, before: Long?, atLeast: Long?): FilesGone = runLong("Не удалось посчитать файлы.") {
    (NativeBridge.chatFiles(it, filter(key, before, atLeast)).json() as JSONObject).gone()
}

suspend fun OmniCore.deleteChatFiles(key: String, before: Long?, atLeast: Long?) = runLong("Не удалось удалить файлы.") {
    NativeBridge.deleteChatFiles(it, filter(key, before, atLeast)).json()
}

/** [forBoth]: the other side is asked to clear theirs too. */
suspend fun OmniCore.clearHistory(key: String, before: Long?, forBoth: Boolean) = runLong("Не удалось очистить историю.") {
    NativeBridge.clearChat(it, JSONObject().put("dialog_key", key).put("for_both", forBoth)
        .put("up_to_unix_ms", before ?: JSONObject.NULL).bytes()).json()
}

/** Messages and files that go at once if the term is taken. */
suspend fun OmniCore.termTakes(term: Term): Pair<Long, FilesGone> = runLong("Не удалось посчитать.") {
    val takes = NativeBridge.retentionPreview(it, term.request()).json() as JSONObject
    takes.getLong("lines") to takes.getJSONObject("files").gone()
}

suspend fun OmniCore.keepFor(term: Term) = runLong("Не удалось сохранить срок.") {
    NativeBridge.setRetention(it, term.request()).json()
}
