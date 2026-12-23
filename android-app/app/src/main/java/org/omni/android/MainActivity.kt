package org.omni.android

import android.os.Bundle
import android.content.Intent
import android.net.Uri
import androidx.core.content.IntentCompat
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.omni.android.core.Loc
import org.omni.android.ui.OmniApp
import org.omni.android.ui.ThemeMode

class MainActivity : ComponentActivity() {
    private val model by viewModels<OmniModel>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) receive(intent)
        enableEdgeToEdge()
        setContent {
            val state by model.state.collectAsStateWithLifecycle()
            val dark = when (state.theme) {
                ThemeMode.SYSTEM -> isSystemInDarkTheme()
                ThemeMode.LIGHT -> false
                else -> true
            }
            LaunchedEffect(dark) {
                val bars = if (dark) SystemBarStyle.dark(0) else SystemBarStyle.light(0, 0)
                enableEdgeToEdge(bars, bars)
            }
            OmniApp(state, model)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        receive(intent)
    }

    /** A tap on a notification, or files and text from another app. */
    private fun receive(intent: Intent) {
        val streams = when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE ->
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            else -> return model.openNotification(intent.identifier)
        }
        // Not our own files back, nor a path into this app's folder: only what the other app may give.
        model.share(streams.filter { it.scheme == "content" && it.authority?.startsWith(packageName) == false },
            intent.getStringExtra(Intent.EXTRA_TEXT).orEmpty())
    }

    override fun onStart() {
        super.onStart()
        Loc.refresh(this)
        model.visible(true)
    }

    override fun onStop() {
        model.visible(false)
        super.onStop()
    }
}
