package org.omni.android.ui

import org.omni.android.core.tr
import android.app.Activity
import android.app.KeyguardManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.omni.android.core.OmniCore
import org.omni.android.core.OwnDevice

/**
 * What waits for the screen lock to be confirmed: a revocation, or moving to a new key. Kept across a
 * recreated activity (the confirmation is another activity); the phrase is not kept, it stays in memory.
 */
private sealed interface Signing : java.io.Serializable {
    data class Revoke(val id: String, val label: String) : Signing
    data class Move(val keep: ArrayList<String>) : Signing
}

/**
 * «Устройства» on the phone, as on Windows (multi-device-equal-nodes.md, «Устройства»): the devices of
 * this Omni-ID, taking one back, and «Ключ аккаунта украден». The phone joins an account by its phrase
 * (Onboarding, «Восстановить по фразе»); the core does the rest. Signing on the phone is the screen
 * lock, as the profile password is on a computer.
 */
@Composable
internal fun DevicesScreen(core: OmniCore, seen: () -> Unit, needsPhrase: () -> Unit, back: () -> Unit) {
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    var devices by remember { mutableStateOf<List<OwnDevice>?>(null) }
    var note by remember { mutableStateOf<String?>(null) }
    var working by remember { mutableStateOf(false) }
    var revoking by remember { mutableStateOf<OwnDevice?>(null) }
    var moving by remember { mutableStateOf(false) }
    var signing by rememberSaveable { mutableStateOf<Signing?>(null) }
    var movePhrase by remember { mutableStateOf<String?>(null) }
    var loadFailed by remember { mutableStateOf<String?>(null) }

    suspend fun reload() {
        loadFailed = try {
            devices = core.ownDevices()
            null
        } catch (e: IllegalStateException) {
            if (e is CancellationException) throw e
            e.message
        }
    }
    // Who is online changes on its own: read again while on screen.
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                reload()
                delay(5_000)
            }
        }
    }
    fun run(block: suspend () -> String?) {
        working = true
        scope.launch {
            note = try {
                block()
            } catch (e: IllegalStateException) {
                e.message
            }
            reload()
            working = false
        }
    }
    fun <T> outcome(result: org.omni.android.core.Signed<T>, done: (T) -> String): String? = when (result) {
        is org.omni.android.core.Signed.Done -> done(result.value)
        org.omni.android.core.Signed.NeedsScreenLock -> tr("Подтверждение блокировки экрана истекло. Повторите.")
        org.omni.android.core.Signed.NeedsPhrase -> null.also { needsPhrase() }
    }
    fun sign(what: Signing) = run {
        when (what) {
            is Signing.Revoke -> outcome(core.revokeDevice(what.id)) { tr("Устройство «{0}» отозвано.", what.label) }
            is Signing.Move -> {
                val phrase = movePhrase
                movePhrase = null
                outcome(core.moveAccountKey(what.keep, phrase)) {
                    tr("Аккаунт перенесён на новый ключ (версия {0}). Устройств в аккаунте: {1}.", it.version, it.kept)
                }
            }
        }
    }
    val screenLock = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val what = signing
        signing = null
        if (what != null && result.resultCode == Activity.RESULT_OK) sign(what)
    }
    // The screen lock signs, as the profile password does on a computer; a phone without one has no password.
    fun confirm(what: Signing, title: String) {
        val keyguard = context.getSystemService(KeyguardManager::class.java)
        @Suppress("DEPRECATION")
        val intent = if (keyguard.isDeviceSecure) keyguard.createConfirmDeviceCredentialIntent(title, tr("Подтвердите, что это вы")) else null
        if (intent == null) {
            sign(what)
        } else {
            signing = what
            screenLock.launch(intent)
        }
    }

    revoking?.let { device ->
        AlertDialog(
            onDismissRequest = { revoking = null },
            title = { Text(tr("Отозвать устройство")) },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text(tr("Устройство «{0}» будет исключено из аккаунта.", device.label))
                    Text(tr("• Ваши остальные устройства и контакты перестанут слать ему сообщения и слушать его.\n• Когда оно выйдет в сеть, оно СРАЗУ и безвозвратно сотрёт свой профиль."))
                    Text(tr("Если устройство украдено, одного отзыва мало: на нём остался ключ аккаунта, а с ним можно отзывать ваши устройства и открывать ваши резервные копии. Тогда после отзыва перейдите на новый ключ в «Ключ аккаунта украден» — понадобится фраза восстановления."),
                        style = MaterialTheme.typography.bodySmall)
                }
            },
            confirmButton = {
                TextButton(onClick = { revoking = null; confirm(Signing.Revoke(device.id, device.label), tr("Отозвать устройство")) }) {
                    Text(tr("Отозвать"), color = MaterialTheme.colorScheme.error)
                }
            },
            dismissButton = { TextButton(onClick = { revoking = null }) { Text(tr("Отмена")) } },
        )
    }
    if (moving) {
        val others = devices.orEmpty().filter { !it.thisDevice && !it.revoked }
        MoveKeyDialog(others, close = { moving = false }) { keep, phrase ->
            moving = false
            movePhrase = phrase
            confirm(Signing.Move(ArrayList(keep)), tr("Ключ аккаунта украден"))
        }
    }

    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Устройства"), onBack = back)
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val list = devices
            val active = list.orEmpty().filter { !it.revoked }
            val added = active.filter { it.new }
            if (added.isNotEmpty()) {
                Surface(color = MaterialTheme.colorScheme.secondaryContainer, shape = MaterialTheme.shapes.large) {
                    Column(Modifier.fillMaxWidth().padding(16.dp)) {
                        Text(tr("Добавлено устройство"), style = MaterialTheme.typography.titleMedium)
                        Text(added.joinToString { "«${it.label}»" } +
                            tr(". Если это не вы — отзовите: устройство сотрёт свой профиль, как только выйдет в сеть."))
                        TextButton(enabled = !working, modifier = Modifier.align(Alignment.End), onClick = {
                            run { core.acknowledgeDevices(); seen(); null }
                        }) { Text(tr("Это я")) }
                    }
                }
            }
            Group(tr("Устройства аккаунта")) {
                if (list == null) Hint(tr("Загрузка…"))
                active.forEach { device -> DeviceRow(device, enabled = !working) { revoking = device } }
                if (list != null) Hint(
                    if (active.none { !it.thisDevice })
                        tr("В аккаунте только этот телефон. Чтобы добавить устройство, восстановите на нём профиль по фразе.")
                    else tr("Отозванное устройство стирает свой профиль, как только выходит в сеть.")
                )
                (note ?: loadFailed)?.let { Hint(it) }
            }
            val revoked = list.orEmpty().filter { it.revoked }
            if (revoked.isNotEmpty()) {
                Group(tr("Отозванные ({0})", revoked.size)) {
                    revoked.forEach { device ->
                        Row(Modifier.fillMaxWidth().heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
                            Column(Modifier.weight(1f)) {
                                Text(device.label)
                                Hint(device.revokedAt?.let { tr("отозвано {0}", dateLabel(it, showTime = true)) } ?: tr("отозвано"))
                            }
                            TextButton(enabled = !working, onClick = { run { core.hideRevoked(device.id); null } }) {
                                Text(tr("Убрать"))
                            }
                        }
                    }
                    if (revoked.size > 1) TextButton(enabled = !working, onClick = { run { core.hideRevoked(null); null } }) {
                        Text(tr("Убрать все из списка"))
                    }
                }
            }
            Group(tr("Ключ аккаунта украден")) {
                Hint(tr("Если чужой получил ваш профиль — например, украли устройство, — переведите аккаунт на новый ключ. Omni-ID, контакты и переписка сохранятся."))
                TextButton(enabled = !working && list != null, onClick = { moving = true }) { Text(tr("Сменить ключ…")) }
            }
            Spacer(Modifier.height(12.dp))
        }
    }
}

@Composable
private fun DeviceRow(device: OwnDevice, enabled: Boolean, revoke: () -> Unit) {
    Row(Modifier.fillMaxWidth().heightIn(min = 54.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(device.label, fontWeight = FontWeight.SemiBold)
                if (device.new) Text(tr("  новое"), color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.labelMedium)
            }
            Hint(when {
                device.thisDevice -> tr("Это устройство")
                device.online -> tr("В сети")
                else -> tr("Не в сети")
            })
        }
        // Only another device that has not been taken back can be revoked.
        if (!device.thisDevice) TextButton(enabled = enabled, onClick = revoke) {
            Text(tr("Отозвать"), color = MaterialTheme.colorScheme.error)
        }
    }
}

@Composable
private fun MoveKeyDialog(others: List<OwnDevice>, close: () -> Unit, move: (List<String>, String?) -> Unit) {
    // A device that only just appeared is the suspicious one: not kept unless the owner says so. The
    // ticks follow the devices, not their state: a device going online keeps what the owner chose.
    val keep = remember { mutableStateMapOf<String, Boolean>() }
    others.forEach { if (it.id !in keep) keep[it.id] = !it.new }
    // The phrase is not kept in saved state.
    var phrase by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = close,
        title = { Text(tr("Ключ аккаунта украден")) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(tr("Аккаунт перейдёт на новый ключ. Вор со старым ключом больше не сможет ни выдать себе устройство, ни отозвать ваши."))
                Text(tr("Оставьте только те устройства, которым доверяете. Остальные будут исключены из аккаунта — им ничего не сообщается. Этот телефон остаётся всегда."))
                if (others.isEmpty()) Hint(tr("Других устройств в аккаунте нет."))
                others.forEach { device ->
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Checkbox(keep[device.id] == true, onCheckedChange = { keep[device.id] = it })
                        Text(device.label)
                    }
                }
                OutlinedTextField(phrase, { if (it.length <= 1024) phrase = it }, Modifier.fillMaxWidth(), singleLine = true,
                    label = { Text(tr("Фраза восстановления")) },
                    supportingText = { Text(tr("Нужна, только если профиль пришёл на телефон из копии.")) },
                    visualTransformation = androidx.compose.ui.text.input.PasswordVisualTransformation(),
                    keyboardOptions = androidx.compose.foundation.text.KeyboardOptions(
                        keyboardType = androidx.compose.ui.text.input.KeyboardType.Password, autoCorrectEnabled = false,
                    ))
            }
        },
        confirmButton = {
            TextButton(onClick = {
                move(others.map { it.id }.filter { keep[it] == true }, phrase.ifBlank { null })
            }) {
                Text(tr("Перейти на новый ключ"))
            }
        },
        dismissButton = { TextButton(onClick = close) { Text(tr("Отмена")) } },
        properties = androidx.compose.ui.window.DialogProperties(securePolicy = androidx.compose.ui.window.SecureFlagPolicy.SecureOn),
    )
}
