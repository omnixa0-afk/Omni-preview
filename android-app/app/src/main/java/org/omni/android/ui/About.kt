package org.omni.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Image
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.omni.android.BuildConfig
import org.omni.android.R
import org.omni.android.core.*

/** «О приложении»: the version, and whose work is inside. */
@Composable
internal fun AboutScreen(back: () -> Unit) {
    var reading by rememberSaveable { mutableStateOf(false) }
    BackHandler { if (reading) reading = false else back() }
    if (reading) return NoticesScreen { reading = false }
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("О приложении"), back)
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp).padding(bottom = 16.dp), Arrangement.spacedBy(12.dp)) {
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(24.dp), Arrangement.spacedBy(6.dp), Alignment.CenterHorizontally) {
                    Image(painterResource(R.drawable.omni_mark), null, Modifier.size(72.dp))
                    Text("Omni", style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.SemiBold)
                    SelectionContainer { Hint(tr("Версия {0}", BuildConfig.VERSION_NAME)) }
                    Text(tr("Мессенджер без серверов: переписка и звонки идут от устройства к устройству."),
                        Modifier.padding(top = 8.dp), textAlign = TextAlign.Center)
                }
            }
            UpdateSettings()
            Surface(shape = RoundedCornerShape(20.dp)) {
                Column(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
                    Column(Modifier.fillMaxWidth().padding(horizontal = 18.dp, vertical = 10.dp)) {
                        Text(tr("Лицензия"))
                        Hint("GNU AGPL 3.0")
                    }
                    Column(Modifier.fillMaxWidth().clickable { reading = true }.padding(horizontal = 18.dp, vertical = 10.dp)) {
                        Text(tr("Чужие библиотеки"))
                        Hint(tr("Что используется внутри и на каких условиях"))
                    }
                }
            }
        }
    }
}

@Composable
private fun NoticesScreen(back: () -> Unit) {
    val context = LocalContext.current
    // null: being read; empty: this build has none (a developer's own).
    val parts by produceState<List<String>?>(null) {
        value = withContext(Dispatchers.IO) {
            try {
                context.assets.open("THIRD_PARTY_NOTICES.txt").bufferedReader().use { it.readText() }
                    .replace(Regex("(?m)^[=-]{10,}\\r?$"), "") // rules drawn for a wide window
                    .split(Regex("\\r?\\n\\s*\\r?\\n")).filter { it.isNotBlank() }
            } catch (_: IOException) { emptyList() }
        }
    }
    Column(Modifier.fillMaxSize()) {
        ScreenHeader(tr("Чужие библиотеки"), back)
        val shown = parts ?: return@Column
        if (shown.isEmpty()) return@Column Hint(tr("В этой сборке списка нет."), Modifier.padding(horizontal = 22.dp))
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(start = 22.dp, end = 22.dp, bottom = 24.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp)) {
            items(shown) {
                val title = it.trimStart().startsWith("PART ") || it.trimStart().startsWith("License group ")
                Text(it.trimEnd(), style = if (title) MaterialTheme.typography.titleMedium else MaterialTheme.typography.bodySmall)
            }
        }
    }
}
