package tech.asahiart.luvia.ui

import tech.asahiart.luvia.InviteDeviceUiState
import tech.asahiart.luvia.TailnetLoginUiState

internal enum class PairStage { Choose, Login, Invite }

/**
 * A shown fingerprint or an invite draft stays on screen until the user
 * accepts, declines, or cancels. Neither path sends a role or a host pin.
 */
internal fun pairStage(
    requested: PairStage,
    tailnet: TailnetLoginUiState,
    invite: InviteDeviceUiState,
): PairStage {
    if (invite.draft != null || invite.redeeming || invite.hostId != null) return PairStage.Invite
    if (tailnet.observing || tailnet.confirming || tailnet.fingerprint != null || tailnet.hostId != null) {
        return PairStage.Login
    }
    return requested
}

/**
 * Confirm with this exact SHA256 string. A shortened display is not a pin.
 * Blank means there is nothing to accept, and nothing is saved.
 */
internal fun tailnetConfirmFingerprint(shown: String?): String? {
    val full = shown?.trim().orEmpty()
    if (full.isEmpty()) return null
    return full
}

internal fun pairingInputsBusy(observing: Boolean, confirming: Boolean): Boolean =
    observing || confirming
