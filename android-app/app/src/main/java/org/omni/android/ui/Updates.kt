package org.omni.android.ui

import android.text.format.Formatter
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import org.omni.android.BuildConfig
import org.omni.android.OmniApplication
import org.omni.android.core.*

/** Above the chats: a new release, or the one just installed (docs/decisions/updates-from-github.md). */
@Composable
internal fun UpdateCard() {
    val updates = (LocalContext.current.applicationContext as OmniApplication).updates
    val state by updates.state.collectAsState()
    if (!state.shown) return
    val installed = state.installed.takeIf { state.offer == null }
    Surface(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp), shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.padding(start = 18.dp, end = 10.dp, top = 14.dp, bottom = 6.dp)) {
            val release = installed ?: state.offer ?: return@Column
            Text(if (installed != null) tr("Omni обновлён до {0}", release.version) else tr("Доступна версия {0}", release.version),
                style = MaterialTheme.typography.titleMedium)
            if (release.notes.isNotEmpty()) Hint(release.notes, Modifier.padding(top = 4.dp, end = 8.dp))
            if (installed == null) Doing(state, release)
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                when {
                    installed != null -> TextButton(onClick = updates::seen) { Text(tr("Понятно")) }
                    state.stage == UpdateStage.FETCHING -> TextButton(onClick = updates::stop) { Text(tr("Отмена")) }
                    state.stage == UpdateStage.IDLE || state.stage == UpdateStage.READY -> {
                        TextButton(onClick = updates::skip) { Text(tr("Пропустить")) }
                        TextButton(onClick = updates::update) { Text(tr("Обновить Omni")) }
                    }
                    else -> Spacer(Modifier.height(8.dp))
                }
            }
        }
    }
}

/** What goes on with the release: how much is here, what is waited for, what went wrong. */
@Composable
private fun Doing(state: UpdateState, release: Release) {
    val text = when (state.stage) {
        UpdateStage.FETCHING -> {
            LinearProgressIndicator({ state.have.toFloat() / release.size }, Modifier.fillMaxWidth().padding(top = 12.dp, end = 8.dp))
            return
        }
        UpdateStage.AFTER_CALL -> tr("Обновится, когда закончится звонок.")
        UpdateStage.INSTALLING -> tr("Android ставит версию {0}…", release.version)
        else -> state.status.ifEmpty { Formatter.formatShortFileSize(LocalContext.current, release.size) }
    }
    Hint(text, Modifier.padding(top = 4.dp, end = 8.dp))
}

/** «О приложении»: what becomes of new releases, and whether there is one. */
@Composable
internal fun UpdateSettings() {
    if (BuildConfig.DEBUG) return
    val updates = (LocalContext.current.applicationContext as OmniApplication).updates
    val state by updates.state.collectAsState()
    Surface(shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.fillMaxWidth().padding(vertical = 10.dp)) {
            Text(tr("Новые версии"), Modifier.padding(horizontal = 18.dp, vertical = 4.dp), style = MaterialTheme.typography.titleMedium)
            Column(Modifier.selectableGroup()) {
                listOf(UpdateMode.ASK to tr("Спрашивать"), UpdateMode.AUTO to tr("Ставить самому"), UpdateMode.OFF to tr("Не проверять")).forEach { (mode, text) ->
                    Row(Modifier.fillMaxWidth().selectable(mode == state.mode, role = Role.RadioButton) { updates.choose(mode) }
                        .heightIn(min = 48.dp).padding(horizontal = 18.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(text, Modifier.weight(1f))
                        RadioButton(mode == state.mode, onClick = null)
                    }
                }
            }
            val offer = state.offer
            Column(Modifier.padding(horizontal = 18.dp)) {
                when {
                    state.stage == UpdateStage.CHECKING -> Hint(tr("Проверяю…"))
                    offer == null -> if (state.status.isNotEmpty()) Hint(state.status)
                    state.stage == UpdateStage.READY && !state.byHand -> Hint(tr("Версия {0} скачана. Установится, когда вы закроете Omni.", offer.version))
                    else -> {
                        Text(tr("Доступна версия {0}", offer.version))
                        Doing(state, offer)
                    }
                }
            }
            if (state.stage == UpdateStage.IDLE || state.stage == UpdateStage.READY)
                TextButton(onClick = if (offer == null) updates::checkNow else updates::update, Modifier.padding(horizontal = 6.dp)) {
                    Text(if (offer == null) tr("Проверить сейчас") else tr("Обновить Omni"))
                }
        }
    }
}
