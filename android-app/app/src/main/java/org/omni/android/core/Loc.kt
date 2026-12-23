package org.omni.android.core

import android.app.LocaleManager
import android.content.Context
import android.content.res.Resources
import android.os.Build
import android.os.LocaleList
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.util.Locale
import org.json.JSONObject

/**
 * The app's language. The Russian text in the code is the key; the tables are the desktop app's own
 * (assets/strings/{en,de}.json) with what only the phone says on top (assets/strings/phone.{en,de}.json).
 * A text without a translation is shown in Russian. Read in a composition, a text changes with the language.
 */
object Loc {
    /** The choice: null — as the phone. */
    var chosen by mutableStateOf<String?>(null)
        private set
    private var table by mutableStateOf<Map<String, String>>(emptyMap())
    var code = "ru"
        private set
    val locale: Locale get() = Locale.forLanguageTag(code)

    /** Each language in its own words. */
    val names = mapOf("ru" to "Русский", "en" to "English", "de" to "Deutsch")
    private val codes = names.keys

    /** Since Android 13 the choice is the system's own: the phone's settings show and change it too. */
    private fun kept(context: Context): String? = (if (Build.VERSION.SDK_INT >= 33)
        context.getSystemService(LocaleManager::class.java).applicationLocales.takeIf { !it.isEmpty }?.get(0)?.language
        else preferences(context).getString("language", null))?.takeIf { it in codes }

    fun choose(context: Context, language: String?) {
        if (Build.VERSION.SDK_INT >= 33) context.getSystemService(LocaleManager::class.java).applicationLocales =
            if (language == null) LocaleList.getEmptyLocaleList() else LocaleList.forLanguageTags(language)
        else preferences(context).edit().apply { if (language == null) remove("language") else putString("language", language) }.apply()
        use(context, language)
    }

    /** At the start, and when a screen comes back: the language may have changed meanwhile. */
    fun refresh(context: Context) = use(context, kept(context))

    private fun use(context: Context, language: String?) {
        chosen = language
        val phone = Resources.getSystem().configuration.locales[0].language
        val next = language ?: phone.takeIf { it in codes } ?: "en"
        if (next == code) return
        code = next
        table = if (next == "ru") emptyMap() else read(context, next) + read(context, "phone.$next")
    }

    private fun read(context: Context, name: String): Map<String, String> {
        val json = JSONObject(context.assets.open("strings/$name.json").use { it.readBytes().decodeToString() })
        return buildMap(json.length()) { json.keys().forEach { put(it, json.getString(it)) } }
    }

    private fun preferences(context: Context) = context.getSharedPreferences("appearance", 0)

    fun text(key: String, values: Array<out Any?>): String {
        val template = table[key] ?: key
        if (values.isEmpty()) return template
        return Placeholder.replace(template) { match ->
            val index = match.groupValues[1].toInt()
            if (index < values.size) values[index].toString() else match.value
        }
    }

    private val Placeholder = Regex("\\{(\\d+)\\}")
}

/** A count and its word: Russian has three forms, English and German the first and the last. */
fun counted(count: Int, one: String, few: String, many: String): String {
    val word = if (Loc.code != "ru") { if (count == 1) one else many } else when {
        count % 100 in 11..14 -> many
        count % 10 == 1 -> one
        count % 10 in 2..4 -> few
        else -> many
    }
    return "$count ${tr(word)}"
}

/** The text in the app's language; `{0}`, `{1}` take the values. */
fun tr(key: String, vararg values: Any?): String = Loc.text(key, values)
