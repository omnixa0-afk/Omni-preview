package org.omni.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.omni.android.ui.avatarHue
import org.omni.android.ui.avatarRgb
import org.omni.android.ui.luminanceOf

class AvatarColorTest {
    /** The values the Windows formula (AvatarPalette.cs) gives: one person, one colour on every device. */
    @Test fun an_account_has_the_colour_it_has_on_windows() {
        for ((seed, hue, dark, light) in listOf(
            Case("acct-4d3ea570a8bf86d645e43995c2426847", 313, 0x913E7F, 0xCC51B2),
            Case("g-1", 232, 0x4956AA, 0x6D7AD5),
            Case("Группа", 109, 0x38682D, 0x3E922B),
            Case("", 215, 0x3D5E8E, 0x4E82CC),
        )) {
            assertEquals(seed, hue, avatarHue(seed))
            assertEquals(seed, dark, avatarRgb(hue, true))
            assertEquals(seed, light, avatarRgb(hue, false))
        }
        assertEquals(215, avatarHue(null))
    }

    @Test fun white_initials_read_on_every_hue() {
        for (hue in 0 until 360) for (dark in listOf(true, false)) {
            val contrast = 1.05 / (luminanceOf(avatarRgb(hue, dark)) + 0.05)
            assertTrue("$hue $dark $contrast", contrast >= 3.5)
        }
    }

    private data class Case(val seed: String, val hue: Int, val dark: Int, val light: Int)
}
