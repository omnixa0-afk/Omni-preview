package org.omni.android.ui

import androidx.compose.animation.core.Animatable
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Warning
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.time.Instant
import java.time.ZoneId
import kotlinx.coroutines.launch
import org.omni.android.R
import org.omni.android.core.*

/** One bubble: a message, or an album's files that stand together ([parts], in the album's order). */
internal class Line(val head: Message, val parts: List<Message>) {
    val last get() = parts.last()
    val album get() = parts.size > 1
}

/** The files of one album next to each other become one bubble, as on the desktop. */
internal fun linesOf(messages: List<Message>): List<Line> = buildList {
    var at = 0
    while (at < messages.size) {
        val first = messages[at]
        var end = at + 1
        val album = first.attachment?.album
        if (album != null) while (end < messages.size && messages[end].attachment?.album == album &&
            messages[end].outgoing == first.outgoing) end++
        val parts = messages.subList(at, end)
        add(Line(first, if (parts.size > 1) parts.sortedBy { it.attachment?.albumIndex } else parts.toList()))
        at = end
    }
}

/** What a line can do; one object, so that a poll does not redraw every bubble. */
internal class LineActions(
    val audio: ChatAudio,
    val actions: UiActions,
    val view: (String) -> Unit,
    val open: (Message) -> Unit,
    val menu: (Line) -> Unit,
)

// Draft edits shouldn't invalidate the scrolling list.
@Composable
internal fun Transcript(
    list: LazyListState,
    messages: List<Message>,
    hasOlder: Boolean,
    busy: Boolean,
    contact: String,
    line: LineActions,
    loadOlder: () -> Unit,
    modifier: Modifier,
) {
    val scope = rememberCoroutineScope()
    val lines = remember(messages) { linesOf(messages) }
    val newest = messages.lastOrNull()
    val initialNewest = remember { newest?.id }
    val awayFromEnd by remember { derivedStateOf { list.firstVisibleItemIndex > 0 || list.firstVisibleItemScrollOffset > 0 } }
    val followEnd = !awayFromEnd
    LaunchedEffect(newest?.id) {
        // Reading an older page must not be interrupted by incoming messages.
        if (newest != null && (followEnd || newest.outgoing && newest.id != initialNewest)) list.scrollToItem(0)
    }
    // An older page comes by itself as its place is reached.
    val nearTop by remember { derivedStateOf {
        val info = list.layoutInfo
        info.totalItemsCount > 0 && (info.visibleItemsInfo.lastOrNull()?.index ?: 0) >= info.totalItemsCount - 6
    } }
    LaunchedEffect(nearTop, hasOlder, busy, messages.firstOrNull()?.id) { if (nearTop && hasOlder && !busy) loadOlder() }
    Box(modifier) {
        if (messages.isEmpty()) {
            if (busy) CircularProgressIndicator(Modifier.align(Alignment.Center))
            else Hint(tr("Напишите первое сообщение"), Modifier.align(Alignment.Center))
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize(), state = list, reverseLayout = true,
                contentPadding = PaddingValues(horizontal = 10.dp, vertical = 8.dp),
            ) {
                items(lines.size, key = { lines[lines.lastIndex - it].head.id }) { index ->
                    val position = lines.lastIndex - index
                    val item = lines[position]
                    val head = item.head
                    val previous = lines.getOrNull(position - 1)?.head
                    val startDay = head.time > 0 && (previous == null || day(previous.time) != day(head.time))
                    val sameAuthor = previous != null && !previous.system && previous.outgoing == head.outgoing && previous.sender == head.sender
                    Column(Modifier.fillMaxWidth()) {
                        if (startDay) Pill(dateLabel(head.time, false))
                        if (head.system) {
                            Pill(head.text)
                            return@Column
                        }
                        // In a group a quote names whoever wrote the line it answers.
                        val quoted = head.reply?.let { quote -> messages.find { it.id == quote.id }?.sender } ?: contact
                        MessageBubble(item, sameAuthor && !startDay, quoted, line)
                    }
                }
            }
            if (awayFromEnd) {
                FilledTonalIconButton(
                    onClick = { scope.launch { list.scrollToItem(0) } },
                    modifier = Modifier.align(Alignment.BottomEnd).padding(10.dp),
                ) {
                    Icon(Icons.Default.KeyboardArrowDown, tr("К последним сообщениям"))
                }
            }
        }
    }
}

@Composable
private fun ColumnScope.Pill(text: String) {
    Text(text, Modifier.align(Alignment.CenterHorizontally).padding(vertical = 8.dp, horizontal = 20.dp)
        .background(MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(12.dp)).padding(horizontal = 10.dp, vertical = 4.dp),
        style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, textAlign = TextAlign.Center)
}

private fun day(ms: Long) = Instant.ofEpochMilli(ms).atZone(ZoneId.systemDefault()).toLocalDate()

private val SentShape = RoundedCornerShape(18.dp, 18.dp, 5.dp, 18.dp)
private val ReceivedShape = RoundedCornerShape(18.dp, 18.dp, 18.dp, 5.dp)
private val Inset = Modifier.padding(horizontal = 12.dp)

@Composable
private fun MessageBubble(line: Line, grouped: Boolean, contact: String, act: LineActions) {
    val item = line.head
    val colors = MaterialTheme.colorScheme
    val outgoing = item.outgoing
    val showMenu = { act.menu(line) }
    val files = line.parts.filter { it.attachment != null }
    val shown = files.filter { it.attachment?.shown == true }
    val others = files.filter { it.attachment?.shown != true }
    val note = item.attachment?.kind == "video_note"
    Box(
        Modifier.fillMaxWidth().padding(top = if (grouped) 3.dp else 9.dp).answerBySwipe(!item.isCall) { act.actions.replyTo(item) },
        contentAlignment = if (outgoing) Alignment.CenterEnd else Alignment.CenterStart,
    ) {
        // Pictures take the same width whatever their text; the rest is as wide as it needs.
        val width = if (shown.isNotEmpty()) Modifier.width(PicturesWidth) else Modifier.widthIn(max = BubbleWidth)
        Column(width.then(if (note) Modifier else Modifier.clip(if (outgoing) SentShape else ReceivedShape)
                .background(if (outgoing) colors.primaryContainer else colors.surface))
            .combinedClickable(enabled = !item.isCall, onClick = {}, onLongClickLabel = tr("Действия с сообщением"), onLongClick = showMenu)
            .padding(top = if (shown.isNotEmpty() && item.sender == null && item.reply == null) 0.dp else 6.dp,
                bottom = if (shown.isNotEmpty() && others.isEmpty() && line.parts.all { it.body.isBlank() && it.reactions.isEmpty() }) 0.dp else 5.dp)) {
            if (item.sender != null && !grouped) {
                Text(item.sender, Inset.padding(bottom = 2.dp), style = MaterialTheme.typography.labelLarge,
                    color = colors.primary, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            item.reply?.let { QuoteBlock(it, contact, Inset) }
            val content = if (item.isCall) item.text else line.parts.firstOrNull { it.body.isNotBlank() }?.body.orEmpty()
            val reactions = line.parts.firstOrNull { it.reactions.isNotEmpty() }
            // Nothing under the files: the time stands on them, not on an empty line of its own.
            val alone = files.isNotEmpty() && content.isBlank() && reactions == null
            if (shown.isNotEmpty()) Box {
                Pictures(shown, act, showMenu)
                if (alone && others.isEmpty()) TimeAndStatus(line, Modifier.align(Alignment.BottomEnd).padding(6.dp)
                    .background(Color.Black.copy(alpha = .45f), CircleShape).padding(start = 8.dp, end = 7.dp, bottom = 3.dp), over = true)
            }
            others.forEach { FileLine(it, act, showMenu) { if (alone && it == others.last()) TimeAndStatus(line) } }
            if (content.isNotBlank()) BodyWithTime(content, outgoing, files.isNotEmpty(), wide = shown.isNotEmpty()) {
                if (reactions == null) TimeAndStatus(line)
            }
            // One last line for both: reactions at the left, the time at the right.
            if (reactions != null) Row(Inset.align(Alignment.End).then(if (shown.isNotEmpty()) Modifier.fillMaxWidth() else Modifier)
                    .padding(top = 5.dp), verticalAlignment = Alignment.Bottom) {
                Reactions(reactions, act.actions, Modifier.weight(1f, fill = shown.isNotEmpty()))
                TimeAndStatus(line, Modifier.padding(start = 8.dp))
            } else if (content.isBlank() && !alone) TimeAndStatus(line, Modifier.align(Alignment.End).padding(horizontal = 10.dp).padding(top = 2.dp))
        }
    }
}

private val BubbleWidth = 310.dp
internal val PicturesWidth = 280.dp

private val Link = Regex("""\bhttps?://[^\s<>"«»“”]+""", RegexOption.IGNORE_CASE)

/**
 * Where the web addresses in [text] are: up to the next space, without the punctuation of the sentence. In one pass:
 * the platform's pattern takes seconds over a long "a.a.a.…", and the text is a stranger's.
 */
internal fun links(text: String): List<IntRange> = Link.findAll(text).mapNotNull { found ->
    var end = found.range.last
    val start = found.range.first
    val host = text.indexOf("//", start) + 2
    var open = (start..end).count { text[it] == '(' } - (start..end).count { text[it] == ')' }
    while (end >= host) {
        val last = text[end]
        // A bracket that opened inside the address is its own: …/wiki/Omni_(app).
        if (last == ')' && open < 0) open++ else if (last !in ".,;:!?'…*_~]}") break
        end--
    }
    (start..end).takeIf { end >= host && text[host].isLetterOrDigit() }
}.toList()

/** The text with its time on the last line when it fits there, below it when not. */
@Composable
private fun BodyWithTime(content: String, outgoing: Boolean, afterFile: Boolean, wide: Boolean, time: @Composable () -> Unit) {
    val colors = MaterialTheme.colorScheme
    val linkColor = colors.primary
    val text = remember(content, linkColor) {
        buildAnnotatedString {
            append(content)
            val style = TextLinkStyles(SpanStyle(color = linkColor, textDecoration = TextDecoration.Underline))
            for (at in links(content)) addLink(LinkAnnotation.Url(content.substring(at), style), at.first, at.last + 1)
        }
    }
    val laid = remember { arrayOfNulls<TextLayoutResult>(1) }
    val gap = with(LocalDensity.current) { 8.dp.roundToPx() }
    Layout({
        Text(text, style = MaterialTheme.typography.bodyLarge, onTextLayout = { laid[0] = it },
            color = if (outgoing) colors.onPrimaryContainer else colors.onSurface)
        time()
    }, Inset.padding(top = if (afterFile) 5.dp else 0.dp)) { parts, limits ->
        val loose = limits.copy(minWidth = 0, minHeight = 0)
        val body = parts[0].measure(loose)
        val stamp = parts.getOrNull(1)?.measure(loose)
        if (stamp == null) return@Layout layout(if (wide) limits.maxWidth else body.width, body.height) { body.place(0, 0) }
        val lastLine = laid[0]?.let { it.getLineRight(it.lineCount - 1).toInt() } ?: body.width
        val beside = lastLine + gap + stamp.width <= limits.maxWidth
        val width = if (wide) limits.maxWidth else maxOf(body.width, if (beside) lastLine + gap + stamp.width else stamp.width)
        val height = if (beside) body.height else body.height + stamp.height
        layout(width, height) {
            body.place(0, 0)
            stamp.place(width - stamp.width, height - stamp.height)
        }
    }
}

@Composable
private fun TimeAndStatus(line: Line, modifier: Modifier = Modifier, over: Boolean = false) {
    val item = line.last
    val colors = MaterialTheme.colorScheme
    val quiet = if (over) Color.White else colors.onSurfaceVariant
    val time = remember(item.time) {
        if (item.time <= 0) "" else ClockFormat.format(Instant.ofEpochMilli(item.time).atZone(ZoneId.systemDefault()))
    }
    Row(modifier.padding(top = 3.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(3.dp)) {
        Text(time, style = MaterialTheme.typography.labelSmall, color = quiet)
        if (item.outgoing && !item.isCall) {
            // The worst of an album says for it: what has not left yet is what matters.
            val status = line.parts.map { it.status }.minBy { Order.indexOf(it).let { at -> if (at < 0) Order.size else at } }
            val size = Modifier.size(14.dp)
            when (status) {
                "failed" -> Icon(Icons.Default.Warning, tr("Не отправлено"), size, tint = if (over) Color(0xFFFFB4AB) else colors.error)
                "expired" -> Icon(Icons.Default.Warning, tr("Срок доставки истёк"), size, tint = if (over) Color(0xFFFFB4AB) else colors.error)
                "retrying" -> Icon(Icons.Default.Refresh, tr("Повторная отправка"), size, tint = quiet)
                "queued" -> Icon(painterResource(R.drawable.ic_schedule), tr("В очереди"), size, tint = quiet)
                "sending" -> Icon(painterResource(R.drawable.ic_schedule), tr("Отправляется"), size, tint = quiet)
                "sent" -> Icon(Icons.Default.Check, tr("Отправлено"), size, tint = quiet)
                "delivered" -> Icon(painterResource(R.drawable.ic_done_all), tr("Доставлено"), size, tint = if (over) Color.White else colors.primary)
            }
        }
    }
}

private val Order = listOf("failed", "expired", "retrying", "queued", "sending", "sent", "delivered")

@Composable
private fun Reactions(item: Message, actions: UiActions, modifier: Modifier) {
    val colors = MaterialTheme.colorScheme
    FlowRow(modifier, horizontalArrangement = Arrangement.spacedBy(4.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        item.reactions.forEach { reaction ->
            // Not a Surface with onClick: that one keeps 48 dp of height around a small chip.
            Box(Modifier.clip(CircleShape).background(if (reaction.mine) colors.primary.copy(alpha = 0.18f) else colors.surfaceVariant)
                .clickable { actions.react(item, reaction.emoji) }) {
                Text(if (reaction.count > 1) "${reaction.emoji} ${reaction.count}" else reaction.emoji,
                    Modifier.padding(horizontal = 8.dp, vertical = 3.dp), style = MaterialTheme.typography.labelLarge)
            }
        }
    }
}

/** A pull to the left answers the message, as phones have it. */
@Composable
private fun Modifier.answerBySwipe(enabled: Boolean, answer: () -> Unit): Modifier {
    if (!enabled) return this
    val shift = remember { Animatable(0f) }
    val scope = rememberCoroutineScope()
    val far = with(LocalDensity.current) { 64.dp.toPx() }
    val state = rememberDraggableState { delta -> scope.launch { shift.snapTo((shift.value + delta).coerceIn(-far * 1.2f, 0f)) } }
    return graphicsLayer { translationX = shift.value }.draggable(state, Orientation.Horizontal, onDragStopped = {
        if (shift.value <= -far) answer()
        shift.animateTo(0f)
    })
}

@Composable
internal fun QuoteBlock(quote: Quote, contact: String, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    Row(modifier.height(IntrinsicSize.Min).padding(vertical = 4.dp)) {
        Spacer(Modifier.width(3.dp).fillMaxHeight().background(colors.primary, CircleShape))
        Column(Modifier.padding(horizontal = 9.dp)) {
            Text(if (quote.outgoing) tr("Вы") else contact, color = colors.primary,
                style = MaterialTheme.typography.labelLarge, maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(coreText(quote.text).ifBlank { tr("Вложение") }, style = MaterialTheme.typography.bodyMedium,
                maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
    }
}

