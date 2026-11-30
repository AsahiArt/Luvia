package tech.asahiart.luvia

import android.content.Intent
import android.os.Bundle

/**
 * The wake a recreated activity must keep together: event id, host hash, and wake kind.
 * Saved state wins over the original launch intent, which can still be the older tap.
 */
data class WakeLaunch(
    val eventId: Long,
    val hostHash: String?,
    val wake: String?,
) {
    val isWake: Boolean get() = !hostHash.isNullOrEmpty() && !wake.isNullOrEmpty()

    fun advance(hostHash: String?, wake: String?): WakeLaunch =
        WakeLaunch(
            eventId = eventId + 1,
            hostHash = hostHash?.takeIf { it.isNotEmpty() },
            wake = wake?.takeIf { it.isNotEmpty() },
        )

    fun write(out: Bundle) {
        out.putBundle(
            KEY,
            Bundle().apply {
                putLong(EVENT, eventId)
                putString(HOST, hostHash)
                putString(WAKE, wake)
            },
        )
    }

    companion object {
        const val KEY = "tech.asahiart.luvia.wake.launch"
        private const val EVENT = "eventId"
        private const val HOST = "hostHash"
        private const val WAKE = "wake"

        fun cold(hostHash: String?, wake: String?): WakeLaunch =
            WakeLaunch(
                eventId = 0L,
                hostHash = hostHash?.takeIf { it.isNotEmpty() },
                wake = wake?.takeIf { it.isNotEmpty() },
            )

        /** [saved] is the last tap. [relaunch] is whatever intent started this process again. */
        fun restore(saved: WakeLaunch?, relaunch: WakeLaunch): WakeLaunch = saved ?: relaunch

        fun read(saved: Bundle?): WakeLaunch? {
            val nested = saved?.getBundle(KEY) ?: return null
            return WakeLaunch(
                eventId = nested.getLong(EVENT),
                hostHash = nested.getString(HOST)?.takeIf { it.isNotEmpty() },
                wake = nested.getString(WAKE)?.takeIf { it.isNotEmpty() },
            )
        }
    }
}

internal fun wakeFields(intent: Intent?): Pair<String?, String?> {
    val host = intent?.getStringExtra(StatusNotificationController.EXTRA_HOST_HASH)?.takeIf { it.isNotEmpty() }
    val wake = intent?.getStringExtra(StatusNotificationController.EXTRA_WAKE_KIND)?.takeIf { it.isNotEmpty() }
    return host to wake
}
