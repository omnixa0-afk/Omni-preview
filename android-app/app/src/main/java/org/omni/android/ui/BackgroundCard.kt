package org.omni.android.ui

import android.Manifest
import android.annotation.SuppressLint
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings as AndroidSettings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import org.omni.android.OmniApplication
import org.omni.android.core.tr

/** What Android must allow for messages and calls to arrive with the screen off. */
internal class BackgroundAccess(val notices: Boolean, val battery: Boolean, val ask: () -> Unit) {
    val complete get() = notices && battery
}

/** Reads the two permissions each time the app comes back; [BackgroundAccess.ask] asks for what is missing, one after the other. */
@SuppressLint("BatteryLife") // Omni keeps its own links: there is no push service to wake it.
@Composable
internal fun rememberBackgroundAccess(): BackgroundAccess {
    val context = LocalContext.current
    val session = context.applicationContext as OmniApplication
    fun battery() = context.getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(context.packageName)
    var notices by remember { mutableStateOf(session.notices.allowed()) }
    var exempt by remember { mutableStateOf(battery()) }
    fun read() {
        notices = session.notices.allowed()
        exempt = battery()
        session.deliverIfWanted()
    }
    LifecycleResumeEffect(Unit) { read(); onPauseOrDispose {} }

    fun open(intent: Intent) = try { context.startActivity(intent) } catch (_: ActivityNotFoundException) {
        context.startActivity(Intent(AndroidSettings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", context.packageName, null)))
    }
    fun askBattery() = open(Intent(AndroidSettings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.fromParts("package", context.packageName, null)))
    fun openNotices() = open(Intent(AndroidSettings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(AndroidSettings.EXTRA_APP_PACKAGE, context.packageName))
    var asked by remember { mutableLongStateOf(0L) }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        read()
        when {
            granted -> if (!exempt) askBattery()
            // Refused at once: Android no longer shows its question, only its settings are left.
            android.os.SystemClock.elapsedRealtime() - asked < 400 -> openNotices()
        }
    }
    return BackgroundAccess(notices, exempt) {
        when {
            notices -> askBattery()
            Build.VERSION.SDK_INT >= 33 && context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
                android.content.pm.PackageManager.PERMISSION_GRANTED -> {
                asked = android.os.SystemClock.elapsedRealtime()
                permission.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
            else -> openNotices()
        }
    }
}

/** Above the chats until Android allows Omni to work with the screen off, or the person says no. */
@Composable
internal fun BackgroundCard() {
    val context = LocalContext.current
    val prefs = remember { context.getSharedPreferences("delivery", Context.MODE_PRIVATE) }
    var later by remember { mutableStateOf(prefs.getBoolean("card_closed", false)) }
    val access = rememberBackgroundAccess()
    if (access.complete || later) return
    Surface(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp), shape = RoundedCornerShape(20.dp)) {
        Column(Modifier.padding(start = 18.dp, end = 10.dp, top = 14.dp, bottom = 6.dp)) {
            Text(tr("Звонки и сообщения при выключенном экране"), style = MaterialTheme.typography.titleMedium)
            Hint(if (!access.notices) tr("Разрешите уведомления и работу в фоне, иначе они придут, только когда Omni открыт.")
                else tr("Разрешите работу в фоне, иначе телефон усыпит Omni и они опоздают."), Modifier.padding(top = 4.dp, end = 8.dp))
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End) {
                TextButton(onClick = { later = true; prefs.edit().putBoolean("card_closed", true).apply() }) { Text(tr("Не сейчас")) }
                TextButton(onClick = access.ask) { Text(tr("Разрешить")) }
            }
        }
    }
}
