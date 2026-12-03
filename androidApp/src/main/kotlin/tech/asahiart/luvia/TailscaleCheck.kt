package tech.asahiart.luvia

import android.content.Context
import android.content.Intent
import android.net.Uri

/**
 * Opens a Tailscale check URL and returns. Other URLs are ignored.
 * [Intent.FLAG_ACTIVITY_NEW_TASK] lets this run from the SSH callback thread.
 */
public fun tailscaleCheckUrlOpener(context: Context): CheckUrlOpener {
    val app = context.applicationContext
    return CheckUrlOpener { url ->
        if (!isTailscaleLoginUrl(url)) return@CheckUrlOpener
        val intent =
            Intent(Intent.ACTION_VIEW, Uri.parse(url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        runCatching { app.startActivity(intent) }
    }
}
