package org.omni.android

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.omni.android.core.ControlInput
import org.omni.android.core.Key
import org.omni.android.core.MouseButton
import org.omni.android.ui.ControlHand
import org.omni.android.ui.ControlTouch
import org.omni.android.ui.ControlView
import org.omni.android.ui.Finger

class ControlTest {
    private val done = mutableListOf<String>()
    private val touch = ControlTouch(object : ControlHand {
        override fun move(dx: Float, dy: Float, ms: Long) { if (done.lastOrNull() != "move") done += "move" }
        override fun moveTo(x: Float, y: Float) { done += "to ${x.toInt()},${y.toInt()}" }
        override fun button(button: MouseButton, down: Boolean) { done += button.wire + if (down) "+" else "-" }
        override fun wheel(right: Int, up: Int) { done += "wheel $right,$up" }
        override fun zoom(by: Float, x: Float, y: Float, dx: Float, dy: Float) { if (done.lastOrNull() != "zoom") done += "zoom" }
        override fun felt() { done += "felt" }
    }, density = 1f)
    private fun one(x: Float, y: Float, now: Long) = touch.fingers(listOf(Finger(1, x, y)), now)
    private fun two(y: Float, apart: Float, now: Long) =
        touch.fingers(listOf(Finger(1, 100f - apart, y), Finger(2, 100f + apart, y)), now)
    private fun up(now: Long) = touch.fingers(emptyList(), now)

    @Test fun a_tap_on_the_touchpad_clicks_where_the_cursor_is() {
        one(10f, 10f, 0); up(80)
        assertEquals(listOf("left+"), done)
        touch.time(touch.due!!)
        assertEquals(listOf("left+", "left-"), done)
        assertNull(touch.due)
    }

    @Test fun two_quick_taps_are_a_double_click() {
        one(10f, 10f, 0); up(80); one(12f, 10f, 160); up(220)
        assertEquals(listOf("left+", "left-", "left+", "left-"), done)
    }

    @Test fun a_tap_and_a_stroke_drag_with_the_button_held() {
        one(10f, 10f, 0); up(80); one(10f, 10f, 160); one(60f, 10f, 200); one(90f, 10f, 230); up(300)
        assertEquals(listOf("left+", "move", "left-"), done)
    }

    @Test fun a_stroke_leads_the_cursor_and_presses_nothing() {
        one(10f, 10f, 0); one(60f, 10f, 40); up(300)
        assertEquals(listOf("move"), done)
    }

    @Test fun a_held_finger_is_the_right_button_or_a_drag() {
        one(10f, 10f, 0); touch.time(touch.due!!); up(600)
        assertEquals(listOf("felt", "right+", "right-"), done)
        done.clear()
        one(10f, 10f, 1000); touch.time(touch.due!!); one(80f, 10f, 1600); up(1700)
        assertEquals(listOf("felt", "left+", "move", "left-"), done)
    }

    @Test fun two_fingers_scroll_with_the_page_and_zoom_apart() {
        two(100f, 40f, 0); two(115f, 40f, 20); two(180f, 40f, 40); up(400)
        assertEquals(listOf("wheel 0,2"), done)
        done.clear()
        two(100f, 40f, 1000); two(100f, 70f, 1020); up(1100)
        assertEquals(listOf("zoom"), done)
    }

    @Test fun two_fingers_tap_is_the_right_button() {
        one(60f, 100f, 0); two(100f, 40f, 20); one(60f, 100f, 90); up(100)
        assertEquals(listOf("right+", "right-"), done)
    }

    @Test fun a_finger_that_is_the_pointer_clicks_at_its_place_and_twice_at_the_same() {
        touch.mouse = false
        one(10f, 10f, 0); up(60); one(14f, 12f, 200); up(260)
        assertEquals(listOf("to 10,10", "left+", "left-", "left+", "left-"), done)
    }

    @Test fun the_picture_stands_whole_and_zooms_around_the_fingers() {
        val whole = ControlView(1080f, 2400f, 1920f, 1080f).placed()
        assertEquals(1080f, whole.shownWidth, .5f)
        assertEquals((2400 - whole.shownHeight) / 2, whole.top, .5f)
        val near = whole.zoomed(4f, 270f, 1200f, 0f, 0f)
        assertEquals(whole.across(270f), near.across(270f), .001f)
        assertEquals(1f, near.zoomed(.1f, 0f, 0f, 0f, 0f).zoom, 0f)
        val right = near.following(1f, .5f)
        assertEquals(1080f, right.left + right.shownWidth, .5f)
    }

    @Test fun a_press_goes_with_the_place_it_was_made_at_and_nothing_stays_held() {
        val sent = CopyOnWriteArrayList<String>()
        val input = ControlInput { at, events ->
            events.forEach { sent += "${at?.get(0)} ${it.button?.wire ?: it.vk} ${it.down}" }
        }
        input.point(0f, 0f)
        input.button(MouseButton.LEFT, true)
        input.point(1f, 1f)
        input.button(MouseButton.LEFT, false)
        input.key(Key.CTRL, true)
        input.stop()
        input.join()
        assertEquals(listOf("0 left true", "65535 left false", "65535 17 true", "65535 17 false"), sent.toList())
    }

    @Test fun a_press_made_before_the_cursor_had_a_place_does_not_hold_the_rest() {
        val sent = CopyOnWriteArrayList<String>()
        val (sending, go) = List(2) { CountDownLatch(1) }
        val input = ControlInput { at, events ->
            sending.countDown()
            go.await()
            events.forEach { sent += "${at?.get(0)} ${it.button?.wire} ${it.down}" }
        }
        sending.await()
        input.button(MouseButton.LEFT, true)
        input.point(1f, 1f)
        input.button(MouseButton.LEFT, false)
        input.stop()
        go.countDown()
        input.join()
        assertEquals(listOf("null left true", "65535 left false"), sent.toList())
    }

    @Test fun a_letter_in_any_language_finds_its_key() {
        assertEquals(Key('C'.code), Key.of('с')) // The Russian one.
        assertEquals(Key.of('v'), Key.of('М'))
        assertEquals(Key(0xBA), Key.of('ж'))
        assertTrue(('а'..'я').all { Key.of(it) != null })
        assertNull(Key.of('ü'))
    }
}
