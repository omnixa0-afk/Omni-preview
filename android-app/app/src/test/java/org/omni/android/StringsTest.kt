package org.omni.android

import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Test

/** The Russian text in the code is the key of its translation: a new one comes with English and German. */
class StringsTest {
    private val quoted = Regex("\"((?:[^\"\\\\\\n]|\\\\.)*)\"")
    private val russian = Regex("[а-яёА-ЯЁ]")

    private fun table(path: String): Map<String, String> =
        Regex("\"((?:[^\"\\\\]|\\\\.)*)\"\\s*:\\s*\"((?:[^\"\\\\]|\\\\.)*)\"").findAll(File(path).readText())
            .associate { it.groupValues[1] to it.groupValues[2] }

    private fun texts(): Set<String> = File("src/main/java").walk().filter { it.extension == "kt" }.flatMap { file ->
        val code = file.readText().replace(Regex("/\\*.*?\\*/", RegexOption.DOT_MATCHES_ALL), "")
            .lineSequence().map { it.replace(Regex("(^|\\s)//.*"), "") }.joinToString("\n")
        quoted.findAll(code).map { it.groupValues[1] }.filter { russian.containsMatchIn(it) }
    }.toSet() - "Русский" - "йцукенгшщзхъфывапролджэячсмитьбю.ё" // The language's own name; the rows of its keys.

    @Test fun every_text_is_translated() {
        val desktop = "../../windows-app/src/Omni.Windows.App/Assets/Strings"
        for (language in listOf("en", "de")) {
            val known = table("$desktop/$language.json") + table("src/main/strings/$language.json")
            assertEquals("no $language translation", emptyList<String>(), texts().filter { it !in known })
        }
    }

    @Test fun a_text_takes_its_values_and_does_not_glue_them_in() {
        assertEquals("use tr(\"… {0}\", value)", emptyList<String>(), texts().filter { "$" in it })
    }

    @Test fun a_translation_takes_the_same_values() {
        val values = Regex("\\{\\d+\\}")
        for (language in listOf("en", "de")) {
            val wrong = table("src/main/strings/$language.json").filter { (key, text) ->
                values.findAll(key).map { it.value }.toSet() != values.findAll(text).map { it.value }.toSet()
            }
            assertEquals(emptyMap<String, String>(), wrong)
        }
    }
}
