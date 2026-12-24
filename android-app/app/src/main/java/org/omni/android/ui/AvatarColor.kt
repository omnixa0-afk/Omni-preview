package org.omni.android.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import kotlin.math.abs
import kotlin.math.pow
import kotlin.math.roundToInt

// The colour of an avatar without a photo, the same as on Windows (AvatarPalette.cs): the hue comes from
// the account id (a group's from its id), so a person has one colour on every device. Every hue is brought
// to the same luminance: none glares, and white initials read on all of them.

/** FNV-1a over the UTF-8 bytes. Hues 45–85 (mustard, olive) are muddy under white text: skipped. */
internal fun avatarHue(seed: String?): Int {
    if (seed.isNullOrEmpty()) return 215 // the app's slate blue
    var hash = 2166136261u
    for (byte in seed.encodeToByteArray()) hash = (hash xor byte.toUByte().toUInt()) * 16777619u
    val hue = (hash % 320u).toInt()
    return if (hue >= 45) hue + 40 else hue
}

/** 0xRRGGBB. */
internal fun avatarRgb(hue: Int, dark: Boolean): Int {
    val saturation = if (dark) 0.40 else 0.55
    val target = if (dark) 0.11 else 0.22
    // The lightness that gives this luminance at this hue: luminance grows with lightness.
    var low = 0.0
    var high = 1.0
    repeat(24) {
        val middle = (low + high) / 2
        if (luminanceOf(hslToRgb(hue, saturation, middle)) < target) low = middle else high = middle
    }
    return hslToRgb(hue, saturation, low)
}

internal fun luminanceOf(rgb: Int): Double {
    fun channel(shift: Int): Double {
        val value = (rgb shr shift and 0xFF) / 255.0
        return if (value <= 0.03928) value / 12.92 else ((value + 0.055) / 1.055).pow(2.4)
    }
    return 0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

private fun hslToRgb(hue: Int, saturation: Double, lightness: Double): Int {
    val chroma = (1 - abs(2 * lightness - 1)) * saturation
    val sector = hue / 60.0
    val second = chroma * (1 - abs(sector % 2 - 1))
    val (red, green, blue) = when (sector.toInt()) {
        0 -> Triple(chroma, second, 0.0)
        1 -> Triple(second, chroma, 0.0)
        2 -> Triple(0.0, chroma, second)
        3 -> Triple(0.0, second, chroma)
        4 -> Triple(second, 0.0, chroma)
        else -> Triple(chroma, 0.0, second)
    }
    fun byte(part: Double) = ((part + lightness - chroma / 2) * 255).roundToInt()
    return (byte(red) shl 16) or (byte(green) shl 8) or byte(blue)
}

@Composable
internal fun avatarColor(seed: String?): Color {
    val dark = MaterialTheme.colorScheme.surface.luminance() < 0.5f
    return remember(seed, dark) { Color(0xFF000000 or avatarRgb(avatarHue(seed), dark).toLong()) }
}
