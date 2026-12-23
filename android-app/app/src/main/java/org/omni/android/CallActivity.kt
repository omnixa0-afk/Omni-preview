package org.omni.android

import android.app.PictureInPictureParams
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Rational
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.unit.IntSize
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import org.omni.android.core.Loc
import org.omni.android.ui.CallScreen

/** The call over everything, the lock screen too. Closed, the call goes on: the notification and the chats lead back. */
class CallActivity : ComponentActivity() {
    private val calls get() = (application as OmniApplication).calls
    private var small by mutableStateOf(false)
    /** «Ответить» pressed on the notification: the screen asks for the microphone, then answers. */
    private var answering by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) answering = intent.action == ANSWER
        enableEdgeToEdge(SystemBarStyle.dark(0), SystemBarStyle.dark(0))
        setContent {
            val view by calls.view.collectAsStateWithLifecycle()
            LaunchedEffect(view == null) { if (view == null) finishAndRemoveTask() }
            view?.let { CallScreen(it, calls, small, answering, { answering = false }, ::finishAndRemoveTask) }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (intent.action == ANSWER) answering = true
    }

    override fun onStart() {
        super.onStart()
        Loc.refresh(this)
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        val view = calls.view.value ?: return
        if (view.ended != null || !view.media.remoteVideo || view.call.groupId != null) return
        try {
            // The window stands as the picture does; Android takes no shape past 2.39 to 1.
            val size = calls.media?.pictureSize ?: IntSize.Zero
            val aspect = if (size.width > 0 && size.height > 0) (size.width.toFloat() / size.height).coerceIn(0.42f, 2.38f) else 9f / 16
            enterPictureInPictureMode(PictureInPictureParams.Builder()
                .setAspectRatio(Rational((aspect * 1000).toInt(), 1000)).build())
        } catch (_: IllegalStateException) {
            // The phone has it switched off: the call goes on without the picture.
        }
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: android.content.res.Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        small = isInPictureInPictureMode
    }

    companion object {
        const val ANSWER = "org.omni.android.ANSWER"
        fun intent(context: Context): Intent =
            Intent(context, CallActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    }
}
