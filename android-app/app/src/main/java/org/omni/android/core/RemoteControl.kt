package org.omni.android.core

import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.thread
import kotlin.concurrent.withLock
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import kotlinx.coroutines.yield
import org.json.JSONObject

/** Control of the other side's screen in the call that goes on. [peer]: what stands in the way there. */
data class ControlState(val allowed: Boolean = false, val peer: String? = null)

/** What the other side copied: a text comes whole, the rest is only named. */
data class Copied(val seq: Long, val text: String?)

/** A contact's computer that lets us control it. [online]: a link with this very one stands now. */
data class RemoteComputer(val id: String, val name: String, val online: Boolean)

suspend fun OmniCore.computers(contactId: String): List<RemoteComputer> = ifOpen { handle ->
    val access = NativeBridge.remoteAccess(handle, JSONObject().put("contact_id", contactId).bytes()).json() as JSONObject
    access.getJSONArray("received").objects().map {
        RemoteComputer(it.getString("device_id"), it.optional("device_label") ?: tr("Устройство"), it.getBoolean("reachable"))
    }
}.orEmpty()

/** Ask for a session with this [computer] of the contact. The core's own words say why it is refused. */
suspend fun OmniCore.askControl(contactId: String, computer: String, name: String) {
    val reply = runLong("Не удалось подключиться к компьютеру.") { handle ->
        JSONObject(NativeBridge.requestControl(handle, JSONObject().put("contact_id", contactId).put("device_id", computer).bytes()).decodeToString())
    }
    if (reply.optBoolean("ok", true) && reply.isNull("error")) return
    throw IllegalStateException(controlRefusal(reply.opt("error")?.toString().orEmpty(), name))
}

/** The same reasons as on Windows. */
internal fun controlRefusal(error: String, name: String): String {
    fun says(text: String) = error.contains(text, ignoreCase = true)
    return when {
        says("no live path") || says("stopped answering") || says("no established session") ->
            tr("Компьютер «{0}» сейчас не в сети. Попробуйте, когда он появится.", name)
        says("already running") ->
            tr("С «{0}» уже идёт звонок: попросите показать экран и разрешить управление прямо в звонке.", name)
        says("has not allowed") -> tr("«{0}» не разрешал управлять своим компьютером.", name)
        says("another call") -> tr("Сначала завершите текущий звонок.")
        else -> tr("Не удалось подключиться к компьютеру.")
    }
}

suspend fun OmniCore.controlState(): ControlState = ifOpen { handle ->
    val state = NativeBridge.controlState(handle).json() as JSONObject
    ControlState(state.optBoolean("peer_grants_me"), state.optional("peer_state")?.takeIf { it != "ready" })
} ?: ControlState()

/** The cursor of the computer we control, as the core tells of it (remote-cursor.md), until cancelled. */
suspend fun OmniCore.followCursor(each: (JSONObject) -> Unit) {
    ifOpen { NativeBridge.watchCursor(it, true) }
    try {
        while (true) {
            val news = withContext(Dispatchers.IO) { NativeBridge.waitCursor(250) }
            yield()
            if (news != null) each(JSONObject(news.decodeToString()))
        }
    } finally {
        withContext(NonCancellable) { ifOpen { NativeBridge.watchCursor(it, false) } }
    }
}

/** Puts [text] into the controlled computer's clipboard; its number, to ask [clipboardThere] about. */
suspend fun OmniCore.sendClipboard(text: String): Long = runLong("Не удалось передать буфер обмена.") { handle ->
    (NativeBridge.sendClipboard(handle, JSONObject().put("text", text).bytes()).json() as Number).toLong()
}

suspend fun OmniCore.clipboardThere(seq: Long): Boolean = ifOpen { handle ->
    (NativeBridge.clipboardState(handle).json() as JSONObject).getLong("acked_seq") >= seq
} == true

/** What the other side copied since; null — nothing new. */
suspend fun OmniCore.takeCopied(): Copied? = ifOpen { handle ->
    val state = NativeBridge.clipboardState(handle).json() as JSONObject
    if (state.getLong("ready_seq") == 0L) return@ifOpen null
    val change = NativeBridge.takeClipboard(handle).json() as? JSONObject ?: return@ifOpen null
    Copied(change.getLong("seq"), if (change.getString("content") == "text") change.optional("text") else null)
}

suspend fun OmniCore.confirmCopied(seq: Long) {
    ifOpen { handle -> NativeBridge.confirmClipboard(handle, JSONObject().put("seq", seq).bytes()).done() }
}

/** The mouse and the keys of the computer we control. */
enum class MouseButton(val wire: String) { LEFT("left"), RIGHT("right"), MIDDLE("middle") }

/** One thing done to the mouse or the keys, as the core takes it. */
data class ControlEvent(
    val kind: String, val button: MouseButton? = null, val down: Boolean = false, val dx: Int = 0, val dy: Int = 0,
    val vk: Int = 0, val scan: Int = 0, val extended: Boolean = false,
) {
    fun json(): JSONObject = JSONObject().put("kind", kind).apply {
        when (kind) {
            "button" -> put("button", button!!.wire).put("down", down)
            "wheel" -> put("dx", dx).put("dy", dy)
            else -> put("vk", vk).put("scan", scan).put("extended", extended).put("down", down)
        }
    }
}

/**
 * Our input on its way to the controlled computer (remote-screen-control.md). One thread sends: the pointer
 * at most every 16 ms, whatever is pressed at once, and something every 100 ms even with nothing new — after
 * a second of silence the other side lets go of what we hold. A press goes with the place it was made at.
 */
class ControlInput(private val send: (at: IntArray?, events: List<ControlEvent>) -> Unit) {
    private class Step(val at: IntArray?, val event: ControlEvent)
    private val lock = ReentrantLock()
    private val news = lock.newCondition()
    private val steps = ArrayDeque<Step>()
    private val buttons = LinkedHashSet<MouseButton>()
    private val keys = LinkedHashMap<Int, Boolean>()
    private var at: IntArray? = null
    private var moved = false
    private var stopped = false
    private val worker = thread(name = "omni-input") { run() }

    /** Both 0..1 across the shared screen. */
    fun point(x: Float, y: Float) = lock.withLock {
        at = intArrayOf((x.coerceIn(0f, 1f) * 65535).toInt(), (y.coerceIn(0f, 1f) * 65535).toInt())
        moved = true
        news.signal()
    }

    fun button(button: MouseButton, down: Boolean) = lock.withLock {
        if (if (down) buttons.add(button) else buttons.remove(button))
            put(ControlEvent("button", button, down))
    }

    /** 120 is one notch; up and to the right are positive. */
    fun wheel(dx: Int, dy: Int) = lock.withLock { put(ControlEvent("wheel", dx = dx, dy = dy)) }

    fun key(key: Key, down: Boolean) = lock.withLock {
        if (down) keys[key.vk] = key.extended else if (keys.remove(key.vk) == null) return@withLock
        put(key(key.vk, 0, key.extended, down))
    }

    fun press(key: Key, with: Collection<Key> = emptyList()) = lock.withLock {
        with.forEach { key(it, true) }
        key(key, true)
        key(key, false)
        with.reversed().forEach { key(it, false) }
    }

    /** As typed, whatever the layout there. */
    fun type(text: String) = lock.withLock {
        for (unit in text.replace("\r\n", "\n")) when (unit) {
            '\n' -> press(Key.ENTER)
            '\t' -> press(Key.TAB)
            else -> for (down in listOf(true, false)) put(key(PACKET, unit.code, false, down))
        }
    }

    /** Lets go of everything held; what is on its way still goes. */
    fun stop() = lock.withLock {
        if (stopped) return@withLock
        buttons.toList().forEach { button(it, false) }
        keys.toList().forEach { (vk, extended) -> put(key(vk, 0, extended, false)) }
        keys.clear()
        stopped = true
        news.signal()
    }

    private fun key(vk: Int, scan: Int, extended: Boolean, down: Boolean) =
        ControlEvent("key", down = down, vk = vk, scan = scan, extended = extended)

    private fun put(event: ControlEvent) {
        if (stopped) return
        steps += Step(at, event)
        news.signal()
    }

    private fun run() {
        var last = System.nanoTime()
        while (true) {
            val events = mutableListOf<ControlEvent>()
            var place: IntArray? = null
            val final = lock.withLock {
                while (!stopped && steps.isEmpty()) {
                    val left = last + (if (moved) POINTER_NS else ALIVE_NS) - System.nanoTime()
                    if (left <= 0) break
                    news.awaitNanos(left)
                }
                // A step from before the first place goes with none, not with the place of now: it would
                // match no step, and the queue would never move.
                place = if (steps.isEmpty()) at else steps.first().at
                while (events.size < EVENTS_MAX && steps.firstOrNull()?.let { it.at === place } == true)
                    events += steps.removeFirst().event
                if (steps.isEmpty() && place === at) moved = false
                stopped && steps.isEmpty()
            }
            send(place, events)
            last = System.nanoTime()
            if (final) return
        }
    }

    /** For tests: everything given so far has gone. */
    internal fun join() = worker.join(5_000)

    private companion object {
        const val POINTER_NS = 16_000_000L
        const val ALIVE_NS = 100_000_000L
        const val EVENTS_MAX = 32
        /** VK_PACKET: a character of its own, its UTF-16 unit in the scan code. */
        const val PACKET = 0xE7
    }
}

/** Keys of a computer by their Windows code. */
data class Key(val vk: Int, val extended: Boolean = false) {
    companion object {
        val BACKSPACE = Key(0x08)
        val TAB = Key(0x09)
        val ENTER = Key(0x0D)
        val SHIFT = Key(0x10)
        val CTRL = Key(0x11)
        val ALT = Key(0x12)
        val ESC = Key(0x1B)
        val PAGE_UP = Key(0x21, true)
        val PAGE_DOWN = Key(0x22, true)
        val END = Key(0x23, true)
        val HOME = Key(0x24, true)
        val LEFT = Key(0x25, true)
        val UP = Key(0x26, true)
        val RIGHT = Key(0x27, true)
        val DOWN = Key(0x28, true)
        val DELETE = Key(0x2E, true)
        val WIN = Key(0x5B, true)
        fun f(number: Int) = Key(0x6F + number)

        private const val LATIN = "qwertyuiop[]asdfghjkl;'zxcvbnm,./`"
        private const val CYRILLIC = "йцукенгшщзхъфывапролджэячсмитьбю.ё"

        /** The key that has this character: Ctrl+С typed in Russian is Ctrl+C. Null — on no key of its own. */
        fun of(character: Char): Key? {
            val small = character.lowercaseChar()
            val latin = if (small in 'а'..'я' || small == 'ё') LATIN.getOrNull(CYRILLIC.indexOf(small)) ?: return null else small
            return when (latin) {
                in 'a'..'z' -> Key(latin.uppercaseChar().code)
                in '0'..'9' -> Key(latin.code)
                ' ' -> Key(0x20)
                ';' -> Key(0xBA)
                '=', '+' -> Key(0xBB)
                ',' -> Key(0xBC)
                '-' -> Key(0xBD)
                '.' -> Key(0xBE)
                '/' -> Key(0xBF)
                '`' -> Key(0xC0)
                '[' -> Key(0xDB)
                '\\' -> Key(0xDC)
                ']' -> Key(0xDD)
                '\'' -> Key(0xDE)
                else -> null
            }
        }
    }
}
