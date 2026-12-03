package tech.asahiart.luvia.ui

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotEquals
import kotlin.test.assertNull
import tech.asahiart.luvia.InviteDeviceUiState
import tech.asahiart.luvia.TailnetLoginUiState
import tech.asahiart.luvia.shortFingerprint

class PairingFlowTest {
    @Test
    fun confirmKeepsTheFullSha256NotTheShortDisplay() {
        val full = "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs"
        assertEquals(full, tailnetConfirmFingerprint(" $full "))
        assertNotEquals(shortFingerprint(full), tailnetConfirmFingerprint(full))
        assertNull(tailnetConfirmFingerprint("  "))
        assertNull(tailnetConfirmFingerprint(null))
    }

    @Test
    fun shownFingerprintAndInviteDraftHoldTheStage() {
        val idle = TailnetLoginUiState()
        assertEquals(PairStage.Choose, pairStage(PairStage.Choose, idle, InviteDeviceUiState()))
        assertEquals(
            PairStage.Login,
            pairStage(PairStage.Choose, TailnetLoginUiState(fingerprint = "SHA256:abc"), InviteDeviceUiState()),
        )
        assertEquals(
            PairStage.Login,
            pairStage(PairStage.Invite, TailnetLoginUiState(observing = true), InviteDeviceUiState()),
        )
        assertEquals(
            PairStage.Invite,
            pairStage(PairStage.Login, idle, InviteDeviceUiState(redeeming = true)),
        )
        assertEquals(
            PairStage.Invite,
            pairStage(PairStage.Choose, TailnetLoginUiState(fingerprint = "SHA256:abc"), InviteDeviceUiState(hostId = "h")),
        )
    }

    @Test
    fun loginTapsAreIgnoredWhileObservingOrConfirming() {
        assertEquals(true, pairingInputsBusy(observing = true, confirming = false))
        assertEquals(true, pairingInputsBusy(observing = false, confirming = true))
        assertEquals(false, pairingInputsBusy(observing = false, confirming = false))
    }
}
