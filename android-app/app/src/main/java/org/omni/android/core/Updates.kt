package org.omni.android.core

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import org.json.JSONObject
import org.omni.android.BuildConfig
import org.omni.android.OmniApplication
import java.io.File
import java.io.IOException

/** A newer release, its signature checked by the core. */
class Release(val version: String, val notes: String, val size: Long)

/** What becomes of a new release by itself. */
enum class UpdateMode { ASK, AUTO, OFF }

enum class UpdateStage {
    IDLE, CHECKING, FETCHING,
    /** Agreed to and here; a call goes on. */
    AFTER_CALL,
    /** Android has the file and asks, or installs. */
    INSTALLING,
    /** «Ставить самому»: here, waits for the app to be left. */
    READY,
}

data class UpdateState(
    val mode: UpdateMode,
    val stage: UpdateStage = UpdateStage.IDLE,
    val offer: Release? = null,
    val have: Long = 0,
    val status: String = "",
    /** The release the person does not want to hear of. */
    val skipped: String? = null,
    /** Android wants the person's word for this one. */
    val byHand: Boolean = false,
    /** This version, new since the last time the person looked. */
    val installed: Release? = null,
) {
    /** The line above the chats. */
    val shown get() = installed != null ||
        offer != null && offer.version != skipped && (mode == UpdateMode.ASK || mode == UpdateMode.AUTO && byHand)
}

/**
 * New releases (docs/decisions/updates-from-github.md). By default Omni only says there is one, and
 * nothing is fetched until it is agreed to. «Ставить самому» fetches it over a network nobody pays for
 * and hands it to Android once Omni is off the screen. State is touched on Main.
 */
class Updates(private val app: OmniApplication, private val scope: CoroutineScope) {
    private val prefs = app.getSharedPreferences("updates", Context.MODE_PRIVATE)
    private val file get() = File(app.noBackupFilesDir, "omni-update.apk")
    private val mutable = MutableStateFlow(UpdateState(
        UpdateMode.entries.find { it.name == prefs.getString("mode", null) } ?: UpdateMode.ASK,
        skipped = prefs.getString("skipped", null),
        installed = prefs.getString("installed", null)?.takeIf { it == BuildConfig.VERSION_NAME }
            ?.let { Release(it, prefs.getString("notes", null).orEmpty(), 0) },
    ))
    val state = mutable.asStateFlow()
    private var checking: Job? = null
    private var leaving: Job? = null
    private var stopped = false

    /** The app came on the screen, or left it. */
    fun visible(show: Boolean) {
        // A developer's build is another program to Android; a release would stand beside it.
        if (BuildConfig.DEBUG) return
        leaving?.cancel()
        if (show) {
            // Android's question was left without an answer.
            if (state.value.stage == UpdateStage.INSTALLING) leaving = scope.launch { delay(ANSWER_MS); if (state.value.stage == UpdateStage.INSTALLING) answered("") }
            if (state.value.mode != UpdateMode.OFF && checking?.isActive != true) checking = scope.launch {
                delay(CONNECT_FIRST_MS)
                if (due()) check(asked = false)
                else if (state.value.mode == UpdateMode.AUTO) fetch(asked = false)
            }
        } else {
            checking?.cancel()
            leaving = scope.launch {
                // Past a look at another app: the camera, the gallery, a link.
                delay(AWAY_MS)
                if (state.value.stage == UpdateStage.READY && !app.visible && !app.busy() && silent()) install()
            }
        }
    }

    private fun due(): Boolean {
        val since = System.currentTimeMillis() - prefs.getLong("checked_at", 0)
        // A clock set back must not stop the checks for good.
        return since !in 0 until DAY_MS || state.value.offer == null && prefs.getString("found", null).let { it != null && it != BuildConfig.VERSION_NAME }
    }

    suspend fun check(asked: Boolean) {
        val before = state.value
        if (before.stage != UpdateStage.IDLE && before.stage != UpdateStage.READY) return
        mutable.update { it.copy(stage = UpdateStage.CHECKING, status = "") }
        try {
            val answer = withContext(Dispatchers.IO) {
                NativeBridge.updateCheck(JSONObject().put("platform", "android-arm64").put("current", BuildConfig.VERSION_NAME)
                    .put("language", Loc.code).bytes()).json()
            }
            val found = (answer as? JSONObject)?.let { Release(it.getString("version"), it.getString("notes"), it.getLong("size")) }
            prefs.edit().putLong("checked_at", System.currentTimeMillis()).putString("found", found?.version).apply()
            if (found == null) withContext(Dispatchers.IO) { listOf(file, File(file.path + ".part")).forEach(File::delete) }
            val here = before.stage == UpdateStage.READY && found?.version == before.offer?.version
            mutable.update {
                it.copy(stage = if (here) UpdateStage.READY else UpdateStage.IDLE, offer = found,
                    status = if (found == null) tr("Установлена последняя версия.") else "")
            }
        } catch (e: IllegalStateException) {
            mutable.update { it.copy(stage = before.stage, status = if (asked) tr("Не удалось проверить. Попробуйте позже.") else "") }
            if (e is CancellationException) throw e
            Trace.line("android/update", "check failed")
        }
        if (state.value.mode == UpdateMode.AUTO) fetch(asked = false)
    }

    private suspend fun fetch(asked: Boolean) {
        val offer = state.value.offer ?: return
        if (state.value.stage != UpdateStage.IDLE && !(asked && state.value.stage == UpdateStage.READY)) return
        if (!asked && linkCost(app) != "unmetered") return
        stopped = false
        mutable.update { it.copy(stage = UpdateStage.FETCHING, have = 0, status = "") }
        try {
            coroutineScope {
                val progress = launch {
                    while (true) {
                        delay(500)
                        mutable.update { it.copy(have = NativeBridge.updateProgress().coerceAtMost(offer.size)) }
                    }
                }
                withContext(Dispatchers.IO) { NativeBridge.updateFetch(JSONObject().put("to", file.path).bytes()).json() }
                progress.cancel()
            }
            mutable.update { it.copy(stage = UpdateStage.READY, byHand = !silent()) }
        } catch (e: IllegalStateException) {
            mutable.update { it.copy(stage = UpdateStage.IDLE, status = if (asked && !stopped) tr("Не удалось скачать. Попробуйте ещё раз.") else "") }
            if (e is CancellationException) throw e
            Trace.line("android/update", "fetch failed")
        }
    }

    /** «Обновить»: fetched if it is not here, then given to Android once no call is on. */
    fun update() {
        scope.launch {
            fetch(asked = true)
            if (state.value.stage != UpdateStage.READY) return@launch
            while (app.calls.inCall) {
                mutable.update { it.copy(stage = UpdateStage.AFTER_CALL) }
                delay(3_000)
            }
            install()
        }
    }

    fun checkNow() { scope.launch { check(asked = true) } }

    fun stop() {
        stopped = true
        NativeBridge.updateStop()
    }

    fun skip() {
        val version = state.value.offer?.version ?: return
        prefs.edit().putString("skipped", version).apply()
        mutable.update { it.copy(skipped = version) }
    }

    fun seen() {
        prefs.edit().remove("installed").remove("notes").apply()
        mutable.update { it.copy(installed = null) }
    }

    fun choose(mode: UpdateMode) {
        if (mode == state.value.mode) return
        prefs.edit().putString("mode", mode.name).apply()
        // A file that is here stays, and is installed once agreed to.
        mutable.update { it.copy(mode = mode, stage = if (it.stage == UpdateStage.READY) UpdateStage.IDLE else it.stage) }
        if (mode == UpdateMode.AUTO) scope.launch { if (state.value.offer == null) check(asked = false) else fetch(asked = false) }
    }

    /** Android installs without its window only over what the same program installed, and once it was allowed to install at all. */
    private fun silent() = Build.VERSION.SDK_INT >= 31 && app.packageManager.canRequestPackageInstalls() &&
        app.packageManager.getInstallSourceInfo(app.packageName).installingPackageName == app.packageName

    private suspend fun install() {
        val offer = state.value.offer ?: return
        mutable.update { it.copy(stage = UpdateStage.INSTALLING, status = "") }
        try {
            withContext(Dispatchers.IO) {
                // Once more, right before it is used.
                NativeBridge.updateFetch(JSONObject().put("to", file.path).put("here_only", true).bytes()).json()
                val installer = app.packageManager.packageInstaller
                installer.mySessions.forEach { installer.abandonSession(it.sessionId) }
                val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
                    setAppPackageName(app.packageName)
                    setSize(file.length())
                    if (Build.VERSION.SDK_INT >= 31) setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
                }
                val id = installer.createSession(params)
                installer.openSession(id).use { session ->
                    session.openWrite("omni", 0, file.length()).use { out ->
                        file.inputStream().use { it.copyTo(out, 1 shl 20) }
                        session.fsync(out)
                    }
                    // Android ends this process when it has installed: what the next one says is kept now.
                    prefs.edit().putString("installed", offer.version).putString("notes", offer.notes).commit()
                    session.commit(PendingIntent.getBroadcast(app, id, Intent(app, UpdateReceiver::class.java),
                        PendingIntent.FLAG_UPDATE_CURRENT or if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0).intentSender)
                }
            }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            if (e !is IOException && e !is IllegalStateException && e !is SecurityException && e !is IllegalArgumentException) throw e
            Trace.line("android/update", "not handed over: ${e.javaClass.simpleName}")
            answered(tr("Не удалось установить. Попробуйте ещё раз."))
        }
    }

    /** Android did not install: the release is offered again. */
    internal fun answered(status: String, byHand: Boolean = state.value.byHand) {
        prefs.edit().remove("installed").remove("notes").apply()
        mutable.update { it.copy(stage = UpdateStage.IDLE, status = status, byHand = byHand) }
    }

    private companion object {
        /** Connecting comes first. */
        const val CONNECT_FIRST_MS = 60_000L
        const val ANSWER_MS = 10_000L
        const val AWAY_MS = 120_000L
        const val DAY_MS = 86_400_000L
    }
}

/** What Android says about the package it was given. */
class UpdateReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext as OmniApplication
        when (val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_SUCCESS -> {}
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                @Suppress("DEPRECATION") // the typed one is broken on Android 13
                val question = intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
                if (question == null || !app.visible) return app.updates.answered("", byHand = true)
                app.startActivity(question.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            }
            else -> {
                Trace.line("android/update", "not installed: $status")
                app.updates.answered(when (status) {
                    PackageInstaller.STATUS_FAILURE_ABORTED -> ""
                    PackageInstaller.STATUS_FAILURE_STORAGE -> tr("Не хватает места на телефоне.")
                    else -> tr("Не удалось установить. Попробуйте ещё раз.")
                })
            }
        }
    }
}
