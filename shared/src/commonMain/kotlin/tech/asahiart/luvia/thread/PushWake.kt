package tech.asahiart.luvia.thread

import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.intOrNull
import okio.ByteString.Companion.encodeUtf8
import tech.asahiart.luvia.internal.parseStrictJson

/**
 * One UnifiedPush wake the activity is still holding.
 * [eventId] distinguishes a later tap from a redelivery of the same intent.
 */
public data class WakeEvent(
    val eventId: Long,
    val hostHash: String,
    val wake: String,
)

/** -1 means none. A consumed id is not applied again; a newer id replaces an older pending one. */
public data class WakeCursor(
    val consumedEventId: Long = NONE,
    val pendingEventId: Long = NONE,
    val selectedEventId: Long = NONE,
    val openedEventId: Long = NONE,
) {
    public companion object {
        public const val NONE: Long = -1L
    }
}

public enum class WakeRoute {
    /** Pane agent is blocked. Not an ACP permission. */
    Blocked,

    /** ACP session is waiting on a permission option. */
    Permission,

    /** Tasks finished. Select the host; do not open a thread. */
    Done,

    /** Host matched, but the wake kind is not one of the three above. */
    OpenHost,
}

public data class WakeSelection(
    val hostId: String,
    val route: WakeRoute,
)

public data class WakeDecision(
    val cursor: WakeCursor,
    val selection: WakeSelection? = null,
    val openThread: AgentThread? = null,
)

/**
 * Hostname the phone already stored for a paired host.
 * Only [hostname] is hashed. Addresses, session names, and "the only host" are not candidates.
 */
public data class WakeHost(
    val hostId: String,
    val hostname: String,
    /** True when [threads] for this host is the live snapshot, so a missing pane is not still in flight. */
    val agentsReady: Boolean = false,
    /** True once an ACP session is open on this host. */
    val acpOpen: Boolean = false,
)

public data class PushWakePayload(
    val wake: String?,
    val host: String?,
    val count: Int,
)

/** Stable notification and PendingIntent identity for one host hash. Different hosts must not share it. */
public data class WakeTapIdentity(
    val notificationId: Int,
    val requestCode: Int,
    val intentData: String,
    val hostHash: String,
    val wake: String,
)

private val HOST_HASH = Regex("^[0-9a-fA-F]{8}$")

/** First 8 hex chars of sha256(hostname). Same value `luvia-host` sends as `host`. */
public fun pushHostHash(hostname: String): String {
    val digest = hostname.encodeUtf8().sha256().hex()
    return digest.substring(0, 8)
}

/**
 * Parses a UnifiedPush body. Returns null when the bytes are not a JSON object.
 * Missing `host` or `wake` stays null so the caller cannot invent one.
 */
public fun parsePushWake(payload: ByteArray): PushWakePayload? {
    val text = runCatching { payload.decodeToString() }.getOrNull() ?: return null
    val obj = runCatching { parseStrictJson(text) }.getOrNull() as? JsonObject ?: return null
    val wake = jsonString(obj, "wake")
    val host = jsonString(obj, "host")
    val count = jsonInt(obj, "count")?.coerceAtLeast(1) ?: 1
    return PushWakePayload(wake = wake, host = host, count = count)
}

/**
 * The host whose stored hostname hashes to [hostHash], or null.
 * Zero matches and more than one match are both no match: do not pick a nearby host.
 */
public fun matchPushHost(hostHash: String, hosts: List<WakeHost>): String? {
    val wanted = hostHash.trim().lowercase()
    if (!HOST_HASH.matches(wanted)) return null
    val hits = hosts.mapNotNull { host ->
        val name = host.hostname.trim()
        if (name.isEmpty()) return@mapNotNull null
        if (pushHostHash(name) == wanted) host.hostId else null
    }.distinct()
    return hits.singleOrNull()
}

public fun wakeTapIdentity(hostHash: String, wake: String): WakeTapIdentity? {
    val host = hostHash.trim()
    val kind = wake.trim()
    if (host.isEmpty() || kind.isEmpty()) return null
    val key = host.lowercase()
    val id = wakeNotificationId(key)
    return WakeTapIdentity(
        notificationId = id,
        requestCode = id,
        intentData = "luvia://wake/${uriEncode(key)}",
        hostHash = host,
        wake = kind,
    )
}

public fun wakeNotificationId(hostHash: String): Int {
    var mixed = 0
    for (ch in hostHash) {
        mixed = mixed * 31 + ch.code
    }
    // Stay clear of the ongoing status id 0x4C55 and the legacy single wake id 0x4C57.
    return 0x10000 + (mixed and 0x7FFF)
}

/**
 * Decides what one wake event may do.
 * An already consumed event, and any older event, does nothing.
 * Blocked opens a pane that needs you. Permission opens only an ACP permission.
 * Done selects the host and does not open a thread. No host is selected unless the hash matches.
 */
public fun reducePushWake(
    cursor: WakeCursor,
    event: WakeEvent,
    hosts: List<WakeHost>,
    threads: List<AgentThread>,
    catalogReady: Boolean,
): WakeDecision {
    val latest = maxOf(cursor.consumedEventId, cursor.pendingEventId, cursor.selectedEventId)
    if (event.eventId <= cursor.consumedEventId) return WakeDecision(cursor)
    if (event.eventId < latest) return WakeDecision(cursor)

    val matched = matchPushHost(event.hostHash, hosts)
    if (matched == null) {
        if (!catalogReady) {
            return WakeDecision(cursor.copy(pendingEventId = event.eventId))
        }
        return WakeDecision(
            cursor.copy(consumedEventId = event.eventId, pendingEventId = WakeCursor.NONE),
        )
    }

    val route = wakeRoute(event.wake)
    val host = hosts.first { it.hostId == matched }
    var next = cursor.copy(pendingEventId = event.eventId)
    val selection = if (cursor.selectedEventId != event.eventId) {
        next = next.copy(selectedEventId = event.eventId)
        WakeSelection(matched, route)
    } else {
        null
    }

    if (route == WakeRoute.Done || route == WakeRoute.OpenHost) {
        return WakeDecision(
            cursor = next.copy(consumedEventId = event.eventId, pendingEventId = WakeCursor.NONE),
            selection = selection,
        )
    }

    val thread = wakeThread(route, matched, threads)
    if (thread != null && cursor.openedEventId != event.eventId) {
        return WakeDecision(
            cursor = next.copy(
                openedEventId = event.eventId,
                consumedEventId = event.eventId,
                pendingEventId = WakeCursor.NONE,
            ),
            selection = selection,
            openThread = thread,
        )
    }
    if (thread != null) return WakeDecision(cursor)

    val giveUp = when (route) {
        WakeRoute.Blocked -> host.agentsReady
        WakeRoute.Permission -> host.acpOpen
        WakeRoute.Done, WakeRoute.OpenHost -> false
    }
    if (giveUp) {
        return WakeDecision(
            cursor = next.copy(consumedEventId = event.eventId, pendingEventId = WakeCursor.NONE),
            selection = selection,
        )
    }
    return WakeDecision(cursor = next, selection = selection)
}

private fun wakeRoute(wake: String): WakeRoute =
    when (wake) {
        "blocked" -> WakeRoute.Blocked
        "permission" -> WakeRoute.Permission
        "done" -> WakeRoute.Done
        else -> WakeRoute.OpenHost
    }

private fun wakeThread(route: WakeRoute, hostId: String, threads: List<AgentThread>): AgentThread? {
    val mine = threads.asSequence().filter { it.hostId == hostId }
    return when (route) {
        WakeRoute.Blocked -> mine.firstOrNull { it.needsYou && !it.isPermissionAsk() }
        WakeRoute.Permission -> mine.firstOrNull { it.isPermissionAsk() }
        WakeRoute.Done, WakeRoute.OpenHost -> null
    }
}

private fun AgentThread.isPermissionAsk(): Boolean =
    ask?.options?.any { it.action is AskAction.AcpOption } == true

private fun jsonString(obj: JsonObject, key: String): String? {
    val primitive = obj[key] as? JsonPrimitive ?: return null
    if (!primitive.isString) return null
    return primitive.content.trim().takeIf { it.isNotEmpty() }
}

private fun jsonInt(obj: JsonObject, key: String): Int? {
    val value = obj[key] ?: return null
    if (value is JsonArray) return null
    val primitive = value as? JsonPrimitive ?: return null
    if (primitive.isString || primitive.booleanOrNull != null) return null
    return primitive.intOrNull
}

private fun uriEncode(value: String): String = buildString {
    for (byte in value.encodeToByteArray()) {
        val bits = byte.toInt() and 0xFF
        val ch = bits.toChar()
        if (ch.isLetterOrDigit() || ch == '-' || ch == '_' || ch == '.') {
            append(ch)
        } else {
            append('%')
            append(bits.toString(16).uppercase().padStart(2, '0'))
        }
    }
}
