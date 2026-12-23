package org.omni.android.core

/**
 * The developer trace («Журнал для разработчика»): the core's own lines plus the shell's
 * lifecycle and network events, in one file. Off by default. A line costs nothing while off.
 */
internal object Trace {
    @Volatile private var on = false

    /** Start writing to [path], or stop with `null`. Loads the core library when turned on. */
    fun target(path: String?) {
        if (path == null && !on) return
        NativeBridge.traceFile((path ?: "").encodeToByteArray())
        on = path != null
    }

    fun line(category: String, message: String) {
        if (on) NativeBridge.trace(category.encodeToByteArray(), message.encodeToByteArray())
    }
}
