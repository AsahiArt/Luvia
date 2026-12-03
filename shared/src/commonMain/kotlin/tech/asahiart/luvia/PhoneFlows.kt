package tech.asahiart.luvia

import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withContext
import tech.asahiart.luvia.internal.AccountChannelFactory
import tech.asahiart.luvia.transport.AccountSession
import tech.asahiart.luvia.transport.CheckForwarder
import tech.asahiart.luvia.transport.accountCommand
import tech.asahiart.luvia.transport.accountConnectTimeoutMaxMs as nativeAccountConnectTimeoutMaxMs
import tech.asahiart.luvia.transport.accountObserveTimeoutMaxMs as nativeAccountObserveTimeoutMaxMs
import tech.asahiart.luvia.transport.accountProbeTimeoutMaxMs
import tech.asahiart.luvia.transport.inviteRedeemTimeoutMaxMs as nativeInviteRedeemTimeoutMaxMs
import tech.asahiart.luvia.transport.observeAccountHostKey
import tech.asahiart.luvia.transport.redeemInvite

/** `luvia3:` redeem ceiling. The host may wait up to 180s for the operator. */
public fun inviteRedeemTimeoutMaxMs(): Int = nativeInviteRedeemTimeoutMaxMs().toInt()

/** Tailscale SSH handshake ceiling. No user-auth runs. */
public fun accountObserveTimeoutMaxMs(): Int = nativeAccountObserveTimeoutMaxMs().toInt()

/** Tailscale SSH `none` ceiling, including a check-mode wait. */
public fun accountConnectTimeoutMaxMs(): Int = nativeAccountConnectTimeoutMaxMs().toInt()

/** Forced command for a personal login. Not `luvia-host bridge`. */
public fun localAccountCommand(): String = accountCommand()

/**
 * `luvia2:` profile returned after the operator confirmed this device.
 * [rawProfile] is the only carrier of host-key pins. The invite URI is not.
 */
public data class RedeemedInvite(
    public val code: PairingCode,
    public val rawProfile: String,
    public val deviceId: String,
    public val fingerprint: String,
)

/**
 * Redeem a `luvia3:` invite. The phone does not choose the role and does not
 * send a host-key pin. Cancelling this call drops the TCP connection; a
 * timeout does not prove the host skipped the grant.
 */
public suspend fun redeemHostInvite(
    uri: String,
    deviceName: String,
    authorizedKeys: String,
    timeoutMs: Int,
): Outcome<RedeemedInvite> {
    if (timeoutMs <= 0) {
        return fail(Failure.Transport("timeout out of range"))
    }
    return try {
        val grant = redeemInvite(uri, deviceName, authorizedKeys, timeoutMs.toUInt())
        val decoded = PairingCodes.decode(grant.profile)
        val code = when (decoded) {
            is Outcome.Ok -> decoded.value
            is Outcome.Err -> return fail(decoded.failure)
        }
        ok(
            RedeemedInvite(
                code = code,
                rawProfile = grant.profile,
                deviceId = grant.deviceId,
                fingerprint = grant.fingerprint,
            ),
        )
    } catch (error: CancellationException) {
        throw error
    } catch (error: Exception) {
        fail(mapTransport(error))
    }
}

/**
 * Open a Tailscale check URL and return. Do not wait here.
 * [url] is already `https://login.tailscale.com`.
 */
public fun interface CheckUrlOpener {
    public fun open(url: String)
}

/**
 * Read the SSH host key and disconnect before user-auth.
 * Show [Outcome.Ok.value] and persist it only after an explicit confirmation
 * that did not come from this call. Pass that stored string to [connectLocalAccount].
 */
public suspend fun observeAccountHost(
    address: String,
    port: Int,
    timeoutMs: Int,
): Outcome<String> {
    if (port !in 1..65535 || address.isBlank() || timeoutMs <= 0) {
        return fail(Failure.Transport("incomplete account endpoint"))
    }
    return try {
        ok(observeAccountHostKey(address, port.toUShort(), timeoutMs.toUInt()))
    } catch (error: CancellationException) {
        throw error
    } catch (error: Exception) {
        fail(mapTransport(error))
    }
}

/**
 * Personal Tailscale SSH session. [client] speaks the normal bridge prelude
 * on `luvia-host account`. There is no device Prove.
 */
public class LocalAccountHost internal constructor(
    public val fingerprint: String,
    public val client: LuviaClient,
    private val shutdown: suspend () -> Unit,
) {
    public suspend fun close() {
        client.close()
        shutdown()
    }
}

/**
 * SSH auth method `none` to [username], accepting only [pinnedHostKey].
 * An empty pin fails before TCP. Check URLs are forwarded and this call keeps
 * waiting, up to [timeoutMs] and never past [accountConnectTimeoutMaxMs].
 */
public suspend fun connectLocalAccount(
    address: String,
    port: Int,
    username: String,
    pinnedHostKey: String,
    openCheckUrl: CheckUrlOpener,
    timeoutMs: Int,
): Outcome<LocalAccountHost> {
    if (port !in 1..65535 || address.isBlank() || username.isBlank() || timeoutMs <= 0) {
        return fail(Failure.Transport("incomplete account endpoint"))
    }
    if (pinnedHostKey.isBlank()) {
        return fail(Failure.HostKeyPinRequired())
    }
    var session: AccountSession? = null
    return try {
        val connected = AccountSession.connect(
            address,
            port.toUShort(),
            username,
            pinnedHostKey,
            object : CheckForwarder {
                override fun forwardCheckUrl(url: String) {
                    openCheckUrl.open(url)
                }
            },
            timeoutMs.toUInt(),
        )
        session = connected
        connected.probe(accountProbeTimeoutMaxMs())
        val host = LocalAccountHost(
            fingerprint = connected.hostKeyFingerprint(),
            client = LuviaClient(AccountChannelFactory(connected)),
            shutdown = { runCatching { connected.shutdown() } },
        )
        session = null
        ok(host)
    } catch (error: CancellationException) {
        session?.let { closeAccount(it) }
        throw error
    } catch (error: Exception) {
        session?.let { closeAccount(it) }
        fail(mapTransport(error))
    }
}

private suspend fun closeAccount(session: AccountSession) {
    withContext(NonCancellable) {
        try {
            session.shutdown()
        } catch (_: Exception) {
        }
    }
}
