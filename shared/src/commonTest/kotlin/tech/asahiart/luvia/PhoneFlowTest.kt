package tech.asahiart.luvia

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue
import kotlinx.coroutines.test.runTest
import tech.asahiart.luvia.transport.TransportException
import tech.asahiart.luvia.transport.generateDeviceKey

class PhoneFlowTest {
    @Test
    fun limitsMatchTheRustCaps() {
        assertEquals(240_000, inviteRedeemTimeoutMaxMs())
        assertEquals(10_000, accountObserveTimeoutMaxMs())
        assertEquals(180_000, accountConnectTimeoutMaxMs())
        assertEquals("luvia-host account", localAccountCommand())
        assertFalse(localAccountCommand() == "luvia-host bridge")
    }

    @Test
    fun badInviteAndEmptyPinDoNotBecomeAProfile() = runTest {
        val key = generateDeviceKey()
        val redeemed = redeemHostInvite("luvia2:not-an-invite", "phone", key.publicKey.authorizedKeys, 5_000)
        val failure = assertIs<Outcome.Err<RedeemedInvite>>(redeemed).failure
        val invalid = assertIs<Failure.InvalidInvite>(failure)
        assertTrue(invalid.reason.contains("luvia3:"))
        assertFalse(invalid.reason.contains("BEGIN OPENSSH"))

        val zero = redeemHostInvite("luvia3:aaaa", "phone", key.publicKey.authorizedKeys, 0)
        assertIs<Failure.Transport>(assertIs<Outcome.Err<RedeemedInvite>>(zero).failure)

        val pin = connectLocalAccount("127.0.0.1", 1, "phone", "  ", CheckUrlOpener {}, 1_000)
        assertIs<Failure.HostKeyPinRequired>(assertIs<Outcome.Err<LocalAccountHost>>(pin).failure)
    }

    @Test
    fun transportExceptionsKeepInviteAndAccountCodes() {
        assertEquals(
            "denied",
            (mapTransport(TransportException.InviteFailed("denied")) as Failure.InviteFailed).code,
        )
        val account = mapTransport(TransportException.AccountRejected("invalid_prelude", "no"))
        assertIs<Failure.AccountRejected>(account)
        assertEquals("invalid_prelude", account.code)
        assertIs<Failure.HostKeyPinRequired>(mapTransport(TransportException.HostKeyPinRequired()))
        assertIs<Failure.InvalidInvite>(mapTransport(TransportException.InvalidInvite("invitation must start with luvia3:")))
    }
}
