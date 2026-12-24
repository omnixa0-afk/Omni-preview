package org.omni.android.ui

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.text.format.Formatter
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import org.omni.android.R
import org.omni.android.core.*

internal fun Context.may(vararg permissions: String) =
    permissions.all { checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }

/** Everything under the messages: the quote answered, the files that go, the text, and what records. */
@Composable
internal fun Composer(state: UiState, audio: ChatAudio, actions: UiActions) {
    val recording = rememberRecording(audio, actions)
    if (recording.circle.open) CircleView(recording, audio::notice)
    state.reply?.let { quote ->
        Row(Modifier.fillMaxWidth().padding(start = 14.dp), verticalAlignment = Alignment.CenterVertically) {
            QuoteBlock(quote, state.dialogName, Modifier.weight(1f))
            IconButton(onClick = { actions.replyTo(null) }, enabled = !state.busy) { Icon(Icons.Default.Close, tr("Отменить ответ")) }
        }
    }
    if (state.documents.isNotEmpty()) PickedFiles(state.documents, actions)
    state.sending[state.dialogKey]?.let { done ->
        Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp), Arrangement.spacedBy(4.dp)) {
            Hint(tr("Подготовка файлов…"))
            LinearProgressIndicator({ done }, Modifier.fillMaxWidth())
        }
    }
    if (state.documents.isEmpty()) Names(state, actions)
    if (!audio.recording && audio.draft != null) return VoiceDraft(audio, state.busy)
    Row(Modifier.fillMaxWidth().padding(start = 2.dp, end = 8.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.Bottom) {
        Box(Modifier.weight(1f)) {
            // The field stays under the recording: without it the keyboard would close and take the button
            // from under the finger.
            Row(if (recording.active) Modifier.alpha(0f).clearAndSetSemantics { } else Modifier, verticalAlignment = Alignment.Bottom) {
                AttachButton(state, actions, audio::notice)
                MessageField(state, actions, Modifier.weight(1f))
            }
            if (recording.active) RecordingBar(recording, audio, Modifier.matchParentSize())
        }
        val button = Modifier.padding(start = 6.dp, top = 4.dp, bottom = 4.dp).size(40.dp)
        if (recording.active || state.documents.isEmpty() && state.draft.isBlank()) RecordButton(recording, audio, !state.busy, button)
        else FilledIconButton(actions::send, button, enabled = !state.busy && state.dialogKey !in state.sending) {
            Icon(Icons.AutoMirrored.Filled.Send, tr("Отправить"), Modifier.size(20.dp))
        }
    }
}

/** The text of the message; lower than Material's own field, which is made for forms. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun MessageField(state: UiState, actions: UiActions, modifier: Modifier) {
    // The field owns the text while it is typed: the state comes back a moment later, and taking it then would
    // undo the last letters. A text set from outside (a name picked, another chat's draft) replaces it.
    var field by remember(state.draftSet) { mutableStateOf(TextFieldValue(state.draft, TextRange(state.draft.length))) }
    val touch = remember { MutableInteractionSource() }
    val colors = TextFieldDefaults.colors(
        focusedContainerColor = MaterialTheme.colorScheme.surfaceVariant,
        unfocusedContainerColor = MaterialTheme.colorScheme.surfaceVariant,
        focusedIndicatorColor = Color.Transparent, unfocusedIndicatorColor = Color.Transparent,
    )
    BasicTextField(
        field, { val typed = it.text != field.text; field = it; if (typed) actions.editDraft(it.text) },
        modifier.padding(vertical = 2.dp).heightIn(min = 44.dp), maxLines = 6, interactionSource = touch,
        textStyle = MaterialTheme.typography.bodyLarge.copy(color = MaterialTheme.colorScheme.onSurface),
        cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
    ) { inner ->
        TextFieldDefaults.DecorationBox(
            value = field.text, innerTextField = inner, enabled = true, singleLine = false,
            visualTransformation = VisualTransformation.None, interactionSource = touch, colors = colors,
            placeholder = { Text(if (state.documents.isEmpty()) tr("Сообщение") else tr("Добавить подпись…")) },
            shape = RoundedCornerShape(22.dp), contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
        )
    }
}

/** Where the name being typed after `@` starts, if the text ends with one; `a@b` is an address, not a name. */
internal fun naming(text: String): Int? {
    val at = text.lastIndexOf('@')
    if (at < 0 || text.length - at > 41 || '\n' in text.substring(at)) return null
    return at.takeIf { it == 0 || !(text[it - 1].isLetterOrDigit() || text[it - 1] in "_-") }
}

/** Whom the group's message can name, while a name is being typed. */
@Composable
private fun Names(state: UiState, actions: UiActions) {
    val start = naming(state.draft) ?: return
    val typed = state.draft.substring(start + 1)
    val found = state.people.filter { it.name.startsWith(typed, ignoreCase = true) }
    if (found.isEmpty()) return
    LazyRow(Modifier.fillMaxWidth().padding(top = 6.dp), contentPadding = PaddingValues(horizontal = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        items(found, key = { it.account }) { person ->
            AssistChip({ actions.mention(person) }, { Text(person.name) }, leadingIcon = { Avatar(person.name, person.seed, 24.dp, person.avatar) })
        }
    }
}

/** What to attach, from the bottom of the screen. */
@Composable
private fun AttachButton(state: UiState, actions: UiActions, notice: (String) -> Unit) {
    val context = LocalContext.current
    var open by remember { mutableStateOf(false) }
    val files = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) {
        if (it.isNotEmpty()) actions.pickDocuments(it, asFiles = true)
    }
    // Kept over the camera's own app: Android may restart this one meanwhile.
    var shot by rememberSaveable { mutableStateOf<String?>(null) }
    val picture = rememberLauncherForActivityResult(ActivityResultContracts.TakePicture()) { taken ->
        val uri = shot
        if (taken && uri != null) actions.pickDocuments(listOf(Uri.parse(uri)), asFiles = false)
    }
    fun photograph() {
        val uri = PhotoFiles.next(context)
        shot = uri.toString()
        try { picture.launch(uri) } catch (_: ActivityNotFoundException) { notice(tr("Не удалось открыть камеру")) }
    }
    val camera = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        if (it) photograph() else notice(tr("Для снимка нужен доступ к камере"))
    }
    IconButton({ open = true }) { Icon(painterResource(R.drawable.ic_attach), tr("Прикрепить")) }
    if (open) AttachSheet(state.draft, state.busy || state.dialogKey in state.sending, close = { open = false },
        // Android refuses the camera's app to one that declares this permission and does not have it.
        photograph = { open = false; if (context.may(Manifest.permission.CAMERA)) photograph() else camera.launch(Manifest.permission.CAMERA) },
        files = { open = false; files.launch(arrayOf("*/*")) },
        picked = { open = false; actions.pickDocuments(it, asFiles = false) },
        send = { uris, caption -> open = false; actions.sendMedia(uris, caption) })
}

@Composable
private fun PickedFiles(documents: List<PickedDocument>, actions: UiActions) {
    val context = LocalContext.current
    LazyRow(Modifier.fillMaxWidth().padding(vertical = 6.dp), contentPadding = PaddingValues(horizontal = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        items(documents, key = { it.uri.toString() }) { file ->
            Box(Modifier.height(84.dp).clip(RoundedCornerShape(12.dp)).background(MaterialTheme.colorScheme.surfaceVariant)) {
                if (file.kind == SendAs.FILE) Column(Modifier.width(170.dp).fillMaxHeight().padding(start = 12.dp, end = 34.dp),
                    Arrangement.Center) {
                    Text(file.name, maxLines = 2, overflow = TextOverflow.MiddleEllipsis, style = MaterialTheme.typography.bodyMedium)
                    file.size?.let { Hint(Formatter.formatShortFileSize(context, it)) }
                } else {
                    PickedTile(file.uri, Modifier.size(84.dp))
                    if (file.kind == SendAs.VIDEO) Icon(Icons.Default.PlayArrow, null, Modifier.align(Alignment.Center)
                        .background(Color.Black.copy(alpha = .45f), CircleShape).padding(4.dp), tint = Color.White)
                }
                IconButton({ actions.dropDocument(file) }, Modifier.align(Alignment.TopEnd).size(32.dp)) {
                    Icon(Icons.Default.Close, tr("Убрать файл"), Modifier.size(22.dp)
                        .background(Color.Black.copy(alpha = .5f), CircleShape).padding(3.dp), tint = Color.White)
                }
            }
        }
    }
}
