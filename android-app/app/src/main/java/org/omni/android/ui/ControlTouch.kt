package org.omni.android.ui

import kotlin.math.abs
import kotlin.math.hypot
import org.omni.android.core.MouseButton

/** A finger on the screen, in pixels. */
internal data class Finger(val id: Long, val x: Float, val y: Float)

/** What the fingers do to the computer and to its picture. */
internal interface ControlHand {
    /** Moves the cursor by so many pixels of our screen. */
    fun move(dx: Float, dy: Float, ms: Long)
    /** Puts the cursor under the finger. */
    fun moveTo(x: Float, y: Float)
    fun button(button: MouseButton, down: Boolean)
    /** Notches, up and to the right positive. */
    fun wheel(right: Int, up: Int)
    fun zoom(by: Float, x: Float, y: Float, dx: Float, dy: Float)
    fun felt()
}

/**
 * Fingers into a mouse. [mouse]: the screen is a touchpad — one finger leads the cursor, a tap clicks where
 * it is, a tap and a drag at once drags, two fingers scroll or zoom. Otherwise the finger is the pointer:
 * a tap clicks there, a drag scrolls, two fingers move and zoom the picture. In both a held finger is the
 * right button, or a drag if it moves then; two fingers' tap is the right button, three fingers' — the middle.
 */
internal class ControlTouch(private val hand: ControlHand, density: Float) {
    var mouse = true
    /** When [time] must be called even if no finger moves; null — not at all. */
    var due: Long? = null
        private set
    private val slop = 8 * density
    private val notch = 32 * density
    private val near = 26 * density
    private var began = 0L
    private var last = 0L
    private var most = 0
    private var start = Finger(0, 0f, 0f)
    private var at = start
    private var moving = false
    private var held = false
    private var dragging = false
    /** Touchpad: the left button is down after a tap, waiting whether a drag follows. */
    private var tapped = false
    private var again = false
    private var pair = Pair.NONE
    private var middleX = 0f
    private var middleY = 0f
    private var apart = 0f
    private var restX = 0f
    private var restY = 0f
    private var clickAt: Finger? = null
    private var clickTime = 0L

    private enum class Pair { NONE, SCROLL, ZOOM }

    fun fingers(down: List<Finger>, now: Long) {
        if (down.isEmpty()) return lifted(now)
        if (most == 0) first(down[0], now)
        if (down.size > most) {
            most = down.size
            if (most > 1) join(down)
        }
        when {
            most == 1 -> one(down[0], now)
            most == 2 && down.size == 2 -> two(down)
        }
        last = now
    }

    private fun first(finger: Finger, now: Long) {
        began = now
        last = now
        start = finger
        at = finger
        moving = false
        held = false
        dragging = false
        pair = Pair.NONE
        again = tapped
        due = if (again) null else now + HOLD_MS
    }

    private fun one(finger: Finger, now: Long) {
        if (finger.id != at.id) at = finger
        if (!moving) {
            if (hypot(finger.x - start.x, finger.y - start.y) < slop) return
            moving = true
            due = null
            if (held) drag()
            else if (again) { tapped = false; dragging = true }
            else if (!mouse) hand.moveTo(start.x, start.y)
            restX = 0f
            restY = 0f
        }
        val dx = finger.x - at.x
        val dy = finger.y - at.y
        at = finger
        when {
            mouse -> hand.move(dx, dy, now - last)
            dragging -> hand.moveTo(finger.x, finger.y)
            else -> scroll(dx, dy)
        }
    }

    private fun drag() {
        dragging = true
        hand.button(MouseButton.LEFT, true)
    }

    /** More fingers: what one of them began is over. */
    private fun join(down: List<Finger>) {
        due = null
        if (dragging || tapped) hand.button(MouseButton.LEFT, false)
        dragging = false
        tapped = false
        if (moving || held) began = 0
        measure(down)
        restX = 0f
        restY = 0f
    }

    private fun measure(down: List<Finger>) {
        middleX = (down[0].x + down[1].x) / 2
        middleY = (down[0].y + down[1].y) / 2
        apart = hypot(down[0].x - down[1].x, down[0].y - down[1].y)
    }

    private fun two(down: List<Finger>) {
        val x = middleX
        val y = middleY
        val before = apart
        if (pair == Pair.NONE) {
            val far = hypot(down[0].x - down[1].x, down[0].y - down[1].y)
            val dx = (down[0].x + down[1].x) / 2 - x
            val dy = (down[0].y + down[1].y) / 2 - y
            pair = when {
                abs(far - before) > slop * 1.5f -> Pair.ZOOM
                hypot(dx, dy) > slop -> if (mouse) Pair.SCROLL else Pair.ZOOM
                else -> return
            }
        }
        measure(down)
        if (pair == Pair.SCROLL) scroll(middleX - x, middleY - y)
        else hand.zoom(if (before > 0) apart / before else 1f, middleX, middleY, middleX - x, middleY - y)
    }

    /** The page goes with the finger, a whole notch at a time: not every program takes less. */
    private fun scroll(dx: Float, dy: Float) {
        restX += dx
        restY += dy
        val right = (restX / notch).toInt()
        val up = (restY / notch).toInt()
        if (right == 0 && up == 0) return
        restX -= right * notch
        restY -= up * notch
        // One way at a time: a finger never goes quite straight.
        if (abs(up) >= abs(right)) { restX = 0f; hand.wheel(0, up) } else { restY = 0f; hand.wheel(-right, 0) }
    }

    private fun lifted(now: Long) {
        val fingers = most
        most = 0
        due = null
        if (fingers == 0) return
        if (fingers > 1) {
            if (pair == Pair.NONE && now - began < TAP_MS) {
                if (!mouse) hand.moveTo(start.x, start.y)
                click(if (fingers == 2) MouseButton.RIGHT else MouseButton.MIDDLE)
            }
            return
        }
        when {
            dragging -> hand.button(MouseButton.LEFT, false)
            moving -> Unit
            held -> click(MouseButton.RIGHT)
            mouse && again -> {
                // The second tap of a double click: the first one's button is still down.
                tapped = false
                hand.button(MouseButton.LEFT, false)
                click(MouseButton.LEFT)
            }
            mouse -> {
                tapped = true
                hand.button(MouseButton.LEFT, true)
                due = now + AGAIN_MS
            }
            else -> {
                // Two taps beside each other are a double click: the computer wants them at one place.
                val twice = clickAt?.takeIf { now - clickTime < DOUBLE_MS && hypot(it.x - start.x, it.y - start.y) < near }
                if (twice == null) hand.moveTo(start.x, start.y)
                clickAt = twice ?: start
                clickTime = now
                click(MouseButton.LEFT)
            }
        }
    }

    private fun click(button: MouseButton) {
        hand.button(button, true)
        hand.button(button, false)
    }

    /** [due] has come. */
    fun time(now: Long) {
        if (now < (due ?: return)) return
        due = null
        if (most == 0) {
            if (tapped) hand.button(MouseButton.LEFT, false)
            tapped = false
        } else if (most == 1 && !moving) {
            held = true
            if (!mouse) hand.moveTo(start.x, start.y)
            hand.felt()
        }
    }

    /** The screen goes: nothing stays pressed. */
    fun release() {
        if (dragging || tapped) hand.button(MouseButton.LEFT, false)
        dragging = false
        tapped = false
        most = 0
        due = null
    }

    private companion object {
        const val HOLD_MS = 420L
        const val TAP_MS = 300L
        const val AGAIN_MS = 180L
        const val DOUBLE_MS = 400L
    }
}

/** Where the computer's screen stands on ours. All in pixels; the cursor 0..1 across the picture. */
internal data class ControlView(
    val width: Float, val height: Float, val pictureWidth: Float, val pictureHeight: Float,
    /** The height the keyboard leaves. */
    val seen: Float = height,
    val zoom: Float = 1f, val left: Float = 0f, val top: Float = 0f,
) {
    /** Pixels of ours for one of the picture's, unzoomed: the whole of it fits. */
    val fit get() = if (pictureWidth <= 0 || pictureHeight <= 0) 1f else minOf(width / pictureWidth, height / pictureHeight)
    val shownWidth get() = pictureWidth * fit * zoom
    val shownHeight get() = pictureHeight * fit * zoom

    /** Smaller than the screen it stands in the middle, larger it leaves no gap. */
    fun placed() = copy(left = place(left, shownWidth, width), top = place(top, shownHeight, seen))

    private fun place(at: Float, size: Float, room: Float) = if (size <= room) (room - size) / 2 else at.coerceIn(room - size, 0f)

    fun zoomed(by: Float, x: Float, y: Float, dx: Float, dy: Float): ControlView {
        val next = (zoom * by).coerceIn(1f, ZOOM_MAX)
        val real = next / zoom
        return copy(zoom = next, left = x - (x - left) * real + dx, top = y - (y - top) * real + dy).placed()
    }

    /** So that the cursor is seen, with some of what is around it. */
    fun following(x: Float, y: Float): ControlView {
        fun shift(at: Float, room: Float): Float {
            val edge = room * EDGE
            return if (at < edge) edge - at else if (at > room - edge) room - edge - at else 0f
        }
        return copy(left = left + shift(left + x * shownWidth, width), top = top + shift(top + y * shownHeight, seen)).placed()
    }

    fun across(x: Float) = ((x - left) / shownWidth).coerceIn(0f, 1f)
    fun down(y: Float) = ((y - top) / shownHeight).coerceIn(0f, 1f)

    companion object {
        const val ZOOM_MAX = 8f
        private const val EDGE = .22f
    }
}
