package org.omni.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.omni.android.ui.links

class LinksTest {
    private fun found(text: String) = links(text).map { text.substring(it) }

    @Test fun an_address_ends_where_the_sentence_goes_on() {
        assertEquals(
            listOf("https://omni.example/a?b=c&d=1", "HTTP://пример.рф", "http://192.0.2.7:8080/x"),
            found("Смотри https://omni.example/a?b=c&d=1, HTTP://пример.рф! (или http://192.0.2.7:8080/x)."),
        )
        assertEquals(listOf("https://example.org/wiki/Omni_(app)"), found("(https://example.org/wiki/Omni_(app))"))
        assertEquals(emptyList<String>(), found("example.org, a.b, https://, http://. и xhttps://example.org"))
    }

    @Test fun a_long_text_made_to_be_slow_is_not() {
        val began = System.nanoTime()
        for (piece in listOf("a.", "http://", "http://a.", "https://a)", "https://a)))) ")) links(piece.repeat(16_384 / piece.length))
        links("https://a" + ")".repeat(16_384))
        val ms = (System.nanoTime() - began) / 1_000_000
        assertTrue("$ms ms", ms < 1_000)
    }
}
