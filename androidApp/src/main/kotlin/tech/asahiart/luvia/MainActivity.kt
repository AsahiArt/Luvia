package tech.asahiart.luvia

import android.content.Intent
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.material3.Surface
import androidx.compose.runtime.mutableStateOf
import tech.asahiart.luvia.ui.theme.LuviaTheme

class MainActivity : ComponentActivity() {
    internal val launchIntentState = mutableStateOf<Intent?>(null)
    internal val wakeLaunchState = mutableStateOf(WakeLaunch.cold(null, null))

    override fun onCreate(savedInstanceState: Bundle?) {
        applyLuviaEdgeToEdge()
        val (hostHash, wake) = wakeFields(intent)
        wakeLaunchState.value = WakeLaunch.restore(
            WakeLaunch.read(savedInstanceState),
            WakeLaunch.cold(hostHash, wake),
        )
        launchIntentState.value = intent
        super.onCreate(savedInstanceState)
        setContent {
            val launchIntent = launchIntentState.value
            val wakeLaunch = wakeLaunchState.value
            LuviaTheme {
                Surface {
                    LuviaApp(launchIntent = launchIntent, wakeLaunch = wakeLaunch)
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        launchIntentState.value = intent
        val (hostHash, wake) = wakeFields(intent)
        wakeLaunchState.value = wakeLaunchState.value.advance(hostHash, wake)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        wakeLaunchState.value.write(outState)
    }
}

/** Edge-to-edge, then drop the platform nav-bar scrim [enableEdgeToEdge] turns on. */
internal fun ComponentActivity.applyLuviaEdgeToEdge() {
    enableEdgeToEdge()
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        window.isNavigationBarContrastEnforced = false
    }
}
