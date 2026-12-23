package org.omni.android.ui

import org.omni.android.core.Loc
import org.omni.android.core.tr
import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.KeyboardArrowUp
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.omni.android.core.Chat
import org.omni.android.core.Courier
import org.omni.android.core.Health
import org.omni.android.core.NetNode
import org.omni.android.core.OmniCore
import org.omni.android.core.PinState
import org.omni.android.core.PinnedRelay
import org.omni.android.core.PublicRelay
import org.omni.android.core.RelaySearch

/**
 * «Связь» on the phone: how the connection is right now and what it goes through — mailboxes, relays,
 * public relays. The same core and words as the desktop's «Помощь» and «Связь»; what a phone does not
 * do (be a relay, Mainline, an entry node of a cut-off segment) is left out.
 */
@Composable
internal fun ConnectionScreen(core: OmniCore, internet: Boolean, chats: List<Chat>, back: () -> Unit, top: @Composable () -> Unit) {
    val scope = rememberCoroutineScope()
    var health by remember { mutableStateOf<Health?>(null) }
    var couriers by remember { mutableStateOf<List<Courier>?>(null) }
    var nodes by remember { mutableStateOf<List<NetNode>?>(null) }
    var pin by remember { mutableStateOf<PinState?>(null) }
    var search by remember { mutableStateOf<RelaySearch?>(null) }
    var searching by remember { mutableStateOf(false) }
    var courierNote by remember { mutableStateOf<String?>(null) }
    var nodeNote by remember { mutableStateOf<String?>(null) }
    var relayNote by remember { mutableStateOf<String?>(null) }

    // Each read on its own: one that fails (the mesh stopping, say) keeps the others current.
    suspend fun <T> read(block: suspend () -> T): T? = try {
        block()
    } catch (e: IllegalStateException) {
        if (e is CancellationException) throw e
        null
    }
    suspend fun reload() {
        read { core.couriers() }?.let { list -> couriers = list.filter { it.kind != "dht" } }
        read { core.nodes() }?.let { nodes = it }
        read { core.pinState() }?.let { pin = it }
    }
    // What changes on its own (link states, courier answers, the queue) is read again while on screen.
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                read { core.health() }?.let { health = it }
                reload()
                delay(3_000)
            }
        }
    }
    fun run(note: (String?) -> Unit, block: suspend () -> String?) {
        scope.launch {
            note(try {
                block()
            } catch (e: IllegalStateException) {
                e.message
            })
            reload()
        }
    }

    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Связь"), onBack = back)
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            StatusCard(health, internet, chats)
            top()
            Fold(tr("Если не получается"), "") {
                Problem(tr("Друг не находится"), tr("Попросите друга открыть Omni и включить «Связь через интернет»."))
                Problem(tr("Сообщение не доходит"), tr("Оно уйдёт само, когда собеседник появится в сети."))
                Problem(tr("Не помогло"), tr("Включите в настройках журнал для разработчика, повторите проблему и отправьте файл."))
            }
            Text(tr("Для опытных"), Modifier.padding(start = 6.dp, top = 10.dp), style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold)
            val mailboxes = couriers.orEmpty().count { it.mode != "off" }
            Fold(tr("Почтовые ящики"), when {
                couriers == null -> ""
                !internet -> tr("Ждут «Связь через интернет»")
                else -> tr("Включено: {0}", mailboxes)
            }) {
                Hint(tr("Через них устройства находят друг друга. Ящик видит ваш IP, но не переписку."))
                couriers?.forEach { courier ->
                    CourierRow(courier, internet,
                        mode = { mode -> run({ courierNote = it }) { core.setCourierMode(courier.id, mode); null } },
                        remove = { run({ courierNote = it }) { core.removeCourier(courier.id); tr("Удалено.") } })
                }
                var url by rememberSaveable { mutableStateOf("") }
                Adding(tr("Добавить свой ящик")) {
                OutlinedTextField(url, { url = it.take(512) }, Modifier.fillMaxWidth(), singleLine = true,
                    label = { Text(tr("Свой ящик")) }, placeholder = { Text("https://ntfy.example · wss://relay.example") })
                TextButton(enabled = url.isNotBlank(), onClick = {
                    run({ courierNote = it }) { core.addCourier(url); url = ""; tr("Добавлено и уже используется.") }
                }) { Text(tr("Добавить")) }
                }
                courierNote?.let { Hint(it) }
            }
            Fold(tr("Узлы сети и релеи"), nodes?.let { if (it.isEmpty()) tr("Не добавлены") else tr("Добавлено: {0}", it.size) }.orEmpty()) {
                Hint(tr("Точки входа в сеть. Без них работают приглашения и локальная сеть."))
                nodes?.forEach { node ->
                    NodeRow(node,
                        share = { shared -> run({ nodeNote = it }) {
                            core.shareNode(node.id, shared)
                            if (shared) tr("Релей будет предлагаться друзьям.") else tr("Релей больше не предлагается друзьям.")
                        } },
                        remove = { run({ nodeNote = it }) { core.removeNode(node.id); tr("Узел удалён.") } })
                }
                var address by rememberSaveable { mutableStateOf("") }
                var tcp by rememberSaveable { mutableStateOf("") }
                var label by rememberSaveable { mutableStateOf("") }
                Adding(tr("Добавить релей")) {
                OutlinedTextField(address, { address = it.take(4096) }, Modifier.fillMaxWidth(), singleLine = true,
                    label = { Text(tr("Адрес релея")) }, placeholder = { Text("203.0.113.7:443 · om3relay:…") })
                if (!address.trimStart().startsWith("om3relay:")) {
                    OutlinedTextField(tcp, { tcp = it.take(64) }, Modifier.fillMaxWidth(), singleLine = true,
                        label = { Text(tr("TCP-вход релея, если есть")) }, placeholder = { Text(tr("IP:порт")) })
                    OutlinedTextField(label, { label = it.take(64) }, Modifier.fillMaxWidth(), singleLine = true,
                        label = { Text(tr("Название (необязательно)")) })
                }
                TextButton(enabled = address.isNotBlank(), onClick = {
                    run({ nodeNote = it }) {
                        val bundle = address.trimStart().startsWith("om3relay:")
                        val added = core.addNode(address, tcp, label)
                        address = ""; tcp = ""; label = ""
                        when {
                            !bundle -> tr("Релей добавлен.")
                            added > 0 -> tr("Импортировано релеев: {0}.", added)
                            else -> tr("Набор релеев не новее уже сохранённого — пропущено.")
                        }
                    }
                }) { Text(tr("Добавить")) }
                }
                nodeNote?.let { Hint(it) }
            }
            Fold(tr("Публичные релеи"), if (pin?.relay != null) tr("Связь идёт через релей") else tr("Не используются")) {
                Hint(tr("Переписку релей не прочтёт, но увидит, с какими узлами вы соединяетесь."))
                pin?.relay?.let { relay ->
                    PinnedCard(relay, pin!!,
                        hidden = { value -> run({ relayNote = it }) { core.pin(relay.copy(keepAddressHidden = value)); null } },
                        unpin = { run({ relayNote = it }) { core.unpin(); null } })
                }
                Button(enabled = !searching, onClick = {
                    searching = true
                    relayNote = tr("Ищу в почтовых ящиках…")
                    scope.launch {
                        relayNote = try {
                            val found = core.searchRelays()
                            search = found
                            val answered = if (found.answered.isEmpty()) "" else tr(" Ответили: ") + found.answered.joinToString(", ") { kindName(it) } + "."
                            when (found.status) {
                                "found" -> tr("Найдено: {0}.{1}", found.relays.size, answered)
                                "nobody" -> tr("Публичных релеев сейчас нет.{0}", answered)
                                else -> tr("Ни один почтовый ящик не ответил — проверьте связь и попробуйте ещё раз.")
                            }
                        } catch (e: IllegalStateException) {
                            e.message
                        } finally {
                            searching = false
                        }
                    }
                }) { Text(if (searching) tr("Ищу…") else tr("Найти релей")) }
                relayNote?.let { Hint(it) }
                search?.relays?.forEach { relay ->
                    PublicRelayRow(relay, pinned = pin?.relay?.nodeId.equals(relay.nodeId, ignoreCase = true),
                        spare = { run({ relayNote = it }) {
                            val token = "${relay.nodeId}@${relay.udp[0]}"
                            core.addNode(token, relay.tcp.firstOrNull().orEmpty(), relay.name.ifEmpty { tr("Публичный релей {0}", shortId(relay.nodeId)) })
                            tr("«{0}» добавлен в запасные.", relay.name.ifEmpty { shortId(relay.nodeId) })
                        } },
                        pin = { always -> run({ relayNote = it }) {
                            core.pin(PinnedRelay(relay.nodeId, relay.name, relay.udp[0], relay.tcp.firstOrNull(), always,
                                pin?.relay?.keepAddressHidden ?: false))
                            null
                        } })
                }
            }
            Spacer(Modifier.height(12.dp))
        }
    }
}

/** Something few people need: closed until asked for. */
@Composable
private fun Fold(title: String, summary: String, content: @Composable ColumnScope.() -> Unit) {
    var open by rememberSaveable { mutableStateOf(false) }
    Surface(shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.fillMaxWidth().animateContentSize()) {
            Row(Modifier.fillMaxWidth().clickable { open = !open }.padding(horizontal = 18.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text(title, style = MaterialTheme.typography.bodyLarge)
                    if (summary.isNotEmpty()) Hint(summary)
                }
                Icon(if (open) Icons.Default.KeyboardArrowUp else Icons.Default.KeyboardArrowDown,
                    if (open) tr("Свернуть") else tr("Развернуть"), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (open) Column(Modifier.fillMaxWidth().padding(start = 18.dp, end = 18.dp, bottom = 12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp), content = content)
        }
    }
}

/** A button that opens the fields behind it. */
@Composable
private fun Adding(label: String, fields: @Composable () -> Unit) {
    var open by rememberSaveable { mutableStateOf(false) }
    if (open) fields() else TextButton(onClick = { open = true }) { Text(label) }
}

/** The answer in words first, as the desktop's «Помощь»; what to do only when something is wrong. */
@Composable
private fun StatusCard(health: Health?, internet: Boolean, chats: List<Chat>) {
    val good = MaterialTheme.colorScheme.primary
    val quiet = MaterialTheme.colorScheme.outline
    val (color, title, detail) = if (health == null) Triple(quiet, "…", "")
    // Someone is reached: that is the answer, whatever the node says about itself.
    else if (health.linked > 0) Triple(good, tr("Связь есть"), tr("Контактов в сети: {0} из {1}", health.linked, health.contacts))
    else when (health.node) {
        "online_reachable", "online_behind_nat" -> when {
            health.contacts == 0 -> Triple(good, tr("Omni на связи"), tr("Контактов пока нет."))
            internet -> Triple(good, tr("Omni на связи"), tr("Из контактов сейчас никого в сети."))
            else -> Triple(quiet, tr("Рядом никого нет"), tr("Включите «Связь через интернет», чтобы найти друзей в других сетях."))
        }
        "connecting" -> Triple(quiet, tr("Подключаюсь к сети…"), tr("Если это затянулось, проверьте интернет."))
        "isolated" -> Triple(MaterialTheme.colorScheme.error, tr("Нет связи"), tr("Проверьте интернет. Сообщения уйдут, когда связь появится."))
        else -> Triple(MaterialTheme.colorScheme.error, tr("Сеть не запущена"), tr("Если это не проходит, перезапустите Omni."))
    }
    Surface(shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.fillMaxWidth().padding(18.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Box(Modifier.padding(end = 10.dp).size(10.dp).background(color, CircleShape))
                Text(title, style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.SemiBold)
            }
            if (detail.isNotEmpty()) Hint(detail)
            health?.takeIf { it.failed > 0 }?.let { Hint(tr("Не отправилось: {0}.", it.failed)) }
            val waiting = health?.byChat.orEmpty().mapNotNull { row ->
                chats.find { it.dialogKey == row.dialogKey }?.let { it.name to row }
            }.take(5)
            if (waiting.isNotEmpty()) {
                Text(tr("Кого ждут сообщения"), Modifier.padding(top = 6.dp), style = MaterialTheme.typography.titleSmall)
                waiting.forEach { (name, row) ->
                    Hint("$name: " + if (row.failed > 0) tr("ждут отправки: {0}, не отправилось: {1}.", row.pending, row.failed)
                        else tr("ждут отправки: {0}.", row.pending))
                }
            }
        }
    }
}

@Composable
internal fun Group(title: String, content: @Composable ColumnScope.() -> Unit) {
    Text(title, Modifier.padding(start = 6.dp, top = 10.dp), style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    Surface(shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp), content = content)
    }
}

@Composable
private fun Problem(title: String, text: String) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(title, style = MaterialTheme.typography.titleSmall)
        Hint(text)
    }
}

@Composable
private fun CourierRow(courier: Courier, internet: Boolean, mode: (String) -> Unit, remove: () -> Unit) {
    var menu by remember { mutableStateOf(false) }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(courierTitle(courier))
            // With the internet off none of them is asked: no word about how each of them is.
            if (internet || courier.mode == "off") Hint(courierStatus(courier))
            if (courier.source != "base") Hint(sourceName(courier.source))
        }
        Box {
            IconButton(onClick = { menu = true }) { Icon(Icons.Default.MoreVert, tr("Настроить ящик")) }
            DropdownMenu(menu, { menu = false }) {
                Text(courierTradeOff(courier), Modifier.padding(horizontal = 16.dp, vertical = 8.dp).widthIn(max = 260.dp),
                    style = MaterialTheme.typography.bodySmall)
                listOf("publish_read" to tr("Читать и публиковать"), "read" to tr("Только читать"), "off" to tr("Выключен")).forEach { (tag, name) ->
                    DropdownMenuItem(text = { Text(name) }, onClick = { menu = false; if (tag != courier.mode) mode(tag) },
                        leadingIcon = { RadioButton(tag == courier.mode, onClick = null) })
                }
                // A default mailbox is turned off, not removed.
                if (courier.source != "base") {
                    HorizontalDivider()
                    DropdownMenuItem(text = { Text(tr("Удалить")) }, onClick = { menu = false; remove() })
                }
            }
        }
    }
}

private fun courierTitle(courier: Courier): String {
    val host = runCatching { java.net.URI(courier.url).authority }.getOrNull() ?: courier.url
    return if (courier.kind == "ntfy") "ntfy · $host" else "Nostr · $host"
}

private fun courierTradeOff(courier: Courier) = when {
    courier.kind == "ntfy" -> tr("Мгновенно. Сервис одной компании, видит ваш IP")
    courier.pooled -> tr("Мгновенно. Каждое реле видит ваш IP и часть контактов")
    else -> tr("Мгновенно. Реле видит ваш IP и контакты, которых вы находите через него")
}

private fun courierStatus(courier: Courier): String {
    if (courier.mode == "off") return tr("⚪ Выключен")
    val ago = courier.ageSecs?.let { " · " + when {
        it < 60 -> tr("только что")
        it < 3600 -> tr("{0} мин назад", it / 60)
        else -> tr("{0} ч назад", it / 3600)
    } }.orEmpty()
    val detail = courier.detail.takeIf { it.isNotBlank() }?.let { ": $it" }.orEmpty()
    return when (courier.status) {
        "ok" -> tr("🟢 Работает{0}", ago)
        "quota" -> tr("🟠 Лимит на сегодня исчерпан — публикации идут через другие способы{0}", ago)
        "cooling" -> tr("🟡 Пауза после сбоя, скоро попробуем снова{0}", ago)
        "fail" -> tr("🔴 Не отвечает{0}{1}", detail, ago)
        else -> tr("⚪ Ещё не использовался")
    }
}

private fun sourceName(source: String) = when (source) {
    "invite" -> tr("из приглашения друга")
    else -> tr("добавлен вами")
}

@Composable
private fun NodeRow(node: NetNode, share: (Boolean) -> Unit, remove: () -> Unit) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(node.label)
            Hint((node.address ?: tr("адрес не задан")) + " · " + if (node.source == "base") tr("базовая нода") else tr("добавлен вручную"))
            Hint(when (node.status) {
                "online" -> tr("● В сети")
                "offline" -> tr("○ Не дозвонился")
                "mesh_off" -> tr("Сеть выключена")
                else -> tr("Точка входа (опознается при подключении)")
            })
            if (node.bundle != null) {
                Hint(tr("Из набора друга {0}", node.bundle.take(8)) + (node.bundleVersion?.let { tr(" · версия {0}", it) } ?: ""))
            } else {
                // Only a relay I added is offered to friends: a friend's relay is not passed on.
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Checkbox(node.shared, onCheckedChange = share)
                    Text(tr("Поделиться с друзьями"), style = MaterialTheme.typography.bodyMedium)
                }
            }
        }
        TextButton(onClick = remove) { Text(tr("Удалить")) }
    }
}

@Composable
private fun PinnedCard(relay: PinnedRelay, state: PinState, hidden: (Boolean) -> Unit, unpin: () -> Unit) {
    val name = relay.name.ifEmpty { shortId(relay.nodeId) }
    val message = when {
        state.linked -> tr("Связь идёт только через него, напрямую — нет: собеседники не видят ваш адрес.")
        state.lostSecs == null -> tr("Подключаюсь к релею…")
        else -> {
            val secs = state.lostSecs
            val since = if (secs < 60) tr("меньше минуты") else if (secs < 3600) tr("{0} мин", secs / 60) else tr("{0} ч", secs / 3600)
            val again = if (relay.always) tr(" Пробую снова и ищу его в каталоге — вернусь, как только он появится.")
                else tr(" Пробую снова — вернусь, как только он ответит.")
            if (relay.keepAddressHidden) tr("Релей не отвечает {0}. Адрес не открываю: сообщения подождут, звонков пока не будет.{1}", since, again)
            else tr("Релей не отвечает {0}. Пока его нет, связь идёт как обычно — и напрямую тоже.{1}", since, again)
        }
    }
    Surface(shape = RoundedCornerShape(14.dp), color = MaterialTheme.colorScheme.secondaryContainer) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(tr("Через релей «{0}»", name) + if (relay.always) "" else tr(" — до перезапуска приложения"),
                style = MaterialTheme.typography.titleSmall)
            Text(message, style = MaterialTheme.typography.bodyMedium)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Checkbox(relay.keepAddressHidden, onCheckedChange = hidden)
                Text(tr("Если релей пропадёт — всё равно не открывать мой адрес"), style = MaterialTheme.typography.bodyMedium)
            }
            TextButton(onClick = unpin) { Text(tr("Перестать")) }
        }
    }
}

@Composable
private fun PublicRelayRow(relay: PublicRelay, pinned: Boolean, spare: () -> Unit, pin: (always: Boolean) -> Unit) {
    var menu by remember { mutableStateOf(false) }
    // The name is the operator's own words; the id beside it is what cannot be faked.
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text("${relay.name.ifEmpty { tr("Без названия") }}   ${shortId(relay.nodeId)}")
        Hint(tr("Стаж {0} · {1} · найден: ", seniority(relay.senioritySecs), loadName(relay.load)) + relay.foundOn.joinToString(", ") { kindName(it) })
        // A pinned or spare relay needs its UDP address (the TCP listener rides along).
        val usable = relay.udp.isNotEmpty()
        Row {
            TextButton(enabled = usable, onClick = spare) { Text(tr("В запасные")) }
            if (pinned) TextButton(enabled = false, onClick = {}) { Text(tr("Сижу через него")) }
            else Box {
                TextButton(enabled = usable, onClick = { menu = true }) { Text(tr("Сидеть через него")) }
                DropdownMenu(menu, { menu = false }) {
                    Text(tr("Вся связь пойдёт только через этот релей: собеседники не увидят ваш адрес."),
                        Modifier.padding(horizontal = 16.dp, vertical = 8.dp).widthIn(max = 280.dp),
                        style = MaterialTheme.typography.bodySmall)
                    DropdownMenuItem(text = { Text(tr("До перезапуска приложения")) }, onClick = { menu = false; pin(false) })
                    DropdownMenuItem(text = { Text(tr("Всегда")) }, onClick = { menu = false; pin(true) })
                }
            }
        }
    }
}

private fun shortId(nodeId: String) = if (nodeId.length > 10) "${nodeId.take(4)}…${nodeId.takeLast(4)}" else nodeId

private fun seniority(secs: Long) = when {
    secs < 3600 -> tr("меньше часа")
    secs < 86_400 -> tr("{0} ч", secs / 3600)
    else -> tr("{0} дн", secs / 86_400)
}

private fun loadName(load: String) = when (load) {
    "busy" -> tr("занят")
    "full" -> tr("почти полон")
    else -> tr("свободен")
}

private fun kindName(kind: String) = when (kind) {
    "ntfy" -> "ntfy"
    "nostr" -> "Nostr"
    "dht" -> "Mainline"
    else -> kind
}
