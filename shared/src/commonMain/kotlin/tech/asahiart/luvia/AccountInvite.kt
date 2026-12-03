package tech.asahiart.luvia

import okio.ByteString.Companion.encodeUtf8

/**
 * Fingerprint the user has not confirmed. Nothing in this object is stored.
 * Pass [fingerprint] back to confirm only after the user accepts that exact value.
 */
public data class ObservedAccountHost(
    public val address: String,
    public val port: Int,
    public val username: String,
    public val fingerprint: String,
)

/**
 * Device key for one `luvia3:` redeem. The private key stays in the vault
 * after a grant; this object does not choose a role or a host pin.
 */
public class InviteDraft internal constructor(
    public val deviceName: String,
    public val authorizedKeysLine: String,
    public val deviceKeyFingerprint: String,
    internal val privateKeyOpenssh: String,
)

/**
 * One catalog row per confirmed host key and Unix user.
 * A changed key is a different computer until the old row is unpaired.
 * The role stays Observer until the bridge reports the Unix account role.
 */
public fun tailnetAccountHostId(fingerprint: String, username: String): String =
    (fingerprint.trim() + "\n" + username.trim()).encodeUtf8().sha256().hex().substring(0, 32)

/**
 * Check-mode URLs are forwarded only for Tailscale's login host.
 * Anything else is not opened.
 */
public fun isTailscaleLoginUrl(url: String): Boolean {
    if (url.isEmpty() || url.any { it.isWhitespace() } || url.contains('@')) return false
    return url == "https://login.tailscale.com" || url.startsWith("https://login.tailscale.com/")
}

internal fun boundedProductTimeout(timeoutMs: Int, maxMs: Int): Outcome<Int> {
    if (timeoutMs <= 0 || timeoutMs > maxMs) {
        return fail(Failure.Transport("timeout out of range"))
    }
    return ok(timeoutMs)
}

/** The one confirmed pin, or null when the row must not dial. */
internal fun HostProfile.accountPin(): String? {
    if (access != HostAccess.TailnetAccount) return null
    val pins = hostKeys.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
    val pin = pins.singleOrNull() ?: return null
    if (!isOpensshSha256Fingerprint(pin)) return null
    return pin
}

/**
 * One address, not a race: last good, then the confirmed name, then the first hint.
 * A host-key mismatch must not move on to another address.
 */
internal fun HostProfile.accountDialAddress(): String? {
    val last = lastGood?.trim().orEmpty()
    if (last.isNotEmpty()) return last
    val fqdn = tailnetFqdn?.trim().orEmpty()
    if (fqdn.isNotEmpty()) return fqdn
    return hints.firstOrNull { it.isNotBlank() }?.trim()
}

internal fun tailnetAccountProfile(
    observed: ObservedAccountHost,
    atEpochMs: Long,
    previous: HostProfile?,
): HostProfile {
    val fingerprint = observed.fingerprint.trim()
    val user = observed.username.trim()
    val address = observed.address.trim()
    val hostId = tailnetAccountHostId(fingerprint, user)
    return HostProfile(
        id = hostId,
        hostId = hostId,
        role = HostRole.Observer,
        lastStatus = HostStatus.Unknown,
        lastUpdatedEpochMs = atEpochMs,
        topology = previous?.takeIf { it.access == HostAccess.TailnetAccount }?.topology,
        name = previous
            ?.takeIf { it.access == HostAccess.TailnetAccount }
            ?.name
            ?.takeIf { it.isNotBlank() }
            ?: address,
        tailnetFqdn = address.takeIf { !isLiteralIp(address) },
        user = user,
        port = observed.port,
        bridgePath = localAccountCommand(),
        hostKeys = setOf(fingerprint),
        hints = listOf(address),
        lastGood = null,
        access = HostAccess.TailnetAccount,
    )
}

/**
 * Dials [connectLocalAccount] with the stored pin only. Does not observe.
 * An empty or extra pin returns [Failure.HostKeyPinRequired] before TCP.
 */
internal suspend fun connectStoredAccount(
    profile: HostProfile,
    openCheckUrl: CheckUrlOpener,
    timeoutMs: Int,
): ProfileConnectResult {
    val pin = profile.accountPin()
        ?: return ProfileConnectResult(fail(Failure.HostKeyPinRequired()))
    val address = profile.accountDialAddress()
        ?: return ProfileConnectResult(fail(Failure.Transport("incomplete account endpoint")))
    if (profile.port !in 1..65535 || profile.user.isBlank()) {
        return ProfileConnectResult(fail(Failure.Transport("incomplete account endpoint")))
    }
    return when (
        val connected = connectLocalAccount(
            address,
            profile.port,
            profile.user.trim(),
            pin,
            openCheckUrl,
            timeoutMs,
        )
    ) {
        is Outcome.Ok ->
            ProfileConnectResult(ok(HostConnection(connectedHostForAccount(connected.value), address)))
        is Outcome.Err -> ProfileConnectResult(fail(connected.failure))
    }
}
