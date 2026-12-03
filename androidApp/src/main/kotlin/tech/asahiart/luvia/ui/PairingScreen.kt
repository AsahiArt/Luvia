package tech.asahiart.luvia.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.core.content.ContextCompat
import tech.asahiart.luvia.InviteDeviceUiState
import tech.asahiart.luvia.R
import tech.asahiart.luvia.TailnetLoginUiState
import tech.asahiart.luvia.ui.theme.LuviaTheme

/**
 * Personal Tailscale SSH login and host-created `luvia3:` invite.
 * Calls only the ViewModel entry points. Does not open a check URL,
 * send a role, or show a device private key.
 */
@Composable
fun PairingScreen(
    tailnet: TailnetLoginUiState,
    invite: InviteDeviceUiState,
    onObserveTailnet: (String, String, String) -> Unit,
    onConfirmTailnet: (String) -> Unit,
    onCancelTailnet: () -> Unit,
    onBeginInvite: (String) -> Unit,
    onRedeemInvite: (String) -> Unit,
    onCancelInvite: () -> Unit,
    onBack: (() -> Unit)?,
) {
    var requested by rememberSaveable { mutableStateOf(PairStage.Choose.name) }
    val requestedStage = runCatching { PairStage.valueOf(requested) }.getOrDefault(PairStage.Choose)
    val stage = pairStage(requestedStage, tailnet, invite)
    Column(
        Modifier
            .fillMaxSize()
            .statusBarsPadding(),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            if (onBack != null && stage == PairStage.Choose) {
                IconButton(onClick = onBack) {
                    Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = stringResource(R.string.back))
                }
            } else if (stage != PairStage.Choose) {
                IconButton(
                    onClick = {
                        if (stage == PairStage.Login) onCancelTailnet() else onCancelInvite()
                        requested = PairStage.Choose.name
                    },
                ) {
                    Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = stringResource(R.string.back))
                }
            } else {
                Spacer(Modifier.width(12.dp))
            }
            Text(
                stringResource(R.string.pair_new_computer),
                style = MaterialTheme.typography.titleMedium,
                modifier = Modifier.weight(1f),
            )
        }
        when (stage) {
            PairStage.Choose -> PairChoose(
                onLogin = { requested = PairStage.Login.name },
                onInvite = { requested = PairStage.Invite.name },
            )
            PairStage.Login -> TailnetLogin(
                tailnet = tailnet,
                onObserve = onObserveTailnet,
                onConfirm = onConfirmTailnet,
                onCancel = {
                    onCancelTailnet()
                    requested = PairStage.Choose.name
                },
            )
            PairStage.Invite -> InviteDevice(
                invite = invite,
                onBegin = onBeginInvite,
                onRedeem = onRedeemInvite,
                onCancel = {
                    onCancelInvite()
                    requested = PairStage.Choose.name
                },
            )
        }
    }
}

@Composable
private fun PairChoose(
    onLogin: () -> Unit,
    onInvite: () -> Unit,
) {
    Column(
        Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 20.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            stringResource(R.string.pair_choose_body),
            style = MaterialTheme.typography.bodyLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Button(onClick = onLogin, modifier = Modifier.fillMaxWidth(), shape = RoundedCornerShape(20.dp)) {
            Text(stringResource(R.string.pair_personal))
        }
        Text(
            stringResource(R.string.pair_personal_body),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        OutlinedButton(onClick = onInvite, modifier = Modifier.fillMaxWidth(), shape = RoundedCornerShape(20.dp)) {
            Text(stringResource(R.string.pair_invite))
        }
        Text(
            stringResource(R.string.pair_invite_body),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun TailnetLogin(
    tailnet: TailnetLoginUiState,
    onObserve: (String, String, String) -> Unit,
    onConfirm: (String) -> Unit,
    onCancel: () -> Unit,
) {
    var address by rememberSaveable {
        mutableStateOf(if (tailnet.username.isBlank()) tailnet.address else "${tailnet.username}@${tailnet.address}")
    }
    var port by rememberSaveable { mutableStateOf(if (tailnet.port == 22 && tailnet.fingerprint == null) "" else tailnet.port.toString()) }
    val busy = pairingInputsBusy(tailnet.observing, tailnet.confirming)
    val fingerprint = tailnetConfirmFingerprint(tailnet.fingerprint)
    Column(
        Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 20.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(stringResource(R.string.pair_personal), style = MaterialTheme.typography.headlineSmall)
        if (fingerprint == null) {
            OutlinedTextField(
                value = address,
                onValueChange = { if (!busy) address = it },
                label = { Text(stringResource(R.string.pair_address)) },
                placeholder = { Text(stringResource(R.string.pair_address_hint)) },
                modifier = Modifier.fillMaxWidth(),
                singleLine = true,
                enabled = !busy,
            )
            OutlinedTextField(
                value = port,
                onValueChange = { value -> if (!busy) port = value.filter { it.isDigit() } },
                label = { Text(stringResource(R.string.ssh_port)) },
                placeholder = { Text(stringResource(R.string.pair_port_hint)) },
                modifier = Modifier.fillMaxWidth(),
                singleLine = true,
                enabled = !busy,
            )
            Button(
                onClick = {
                    if (busy) return@Button
                    onObserve(address, port, "")
                },
                enabled = !busy,
                modifier = Modifier.fillMaxWidth(),
            ) {
                if (tailnet.observing) {
                    CircularProgressIndicator(Modifier.height(18.dp).width(18.dp), strokeWidth = 2.dp)
                } else {
                    Text(stringResource(R.string.pair_read_fingerprint))
                }
            }
        } else {
            Text(
                stringResource(R.string.pair_fingerprint_body, tailnet.username, tailnet.address, tailnet.port),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(stringResource(R.string.pair_fingerprint_title), style = MaterialTheme.typography.titleSmall)
            SelectionContainer {
                Text(
                    fingerprint,
                    fontFamily = LuviaTheme.mono,
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            Button(
                onClick = {
                    if (busy) return@Button
                    onConfirm(fingerprint)
                },
                enabled = !busy,
                modifier = Modifier.fillMaxWidth(),
            ) {
                if (tailnet.confirming) {
                    CircularProgressIndicator(Modifier.height(18.dp).width(18.dp), strokeWidth = 2.dp)
                } else {
                    Text(stringResource(R.string.pair_accept_fingerprint))
                }
            }
            OutlinedButton(onClick = onCancel, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.pair_reject_fingerprint))
            }
        }
        tailnet.errorMessage?.let { message ->
            Text(localizeUiMessage(message), color = MaterialTheme.colorScheme.error)
        }
    }
}

@Composable
private fun InviteDevice(
    invite: InviteDeviceUiState,
    onBegin: (String) -> Unit,
    onRedeem: (String) -> Unit,
    onCancel: () -> Unit,
) {
    var name by rememberSaveable { mutableStateOf(Build.MODEL.ifBlank { "" }) }
    var pasted by rememberSaveable { mutableStateOf("") }
    var scanning by rememberSaveable { mutableStateOf(false) }
    val context = LocalContext.current
    val draft = invite.draft
    var cameraMessage by rememberSaveable { mutableStateOf<String?>(null) }
    val cameraPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        if (granted) {
            cameraMessage = null
            scanning = true
        } else {
            cameraMessage = context.getString(R.string.pair_camera_denied)
        }
    }
    if (scanning) {
        Dialog(onDismissRequest = { scanning = false }) {
            Column(Modifier.padding(12.dp)) {
                Text(stringResource(R.string.scan_invite_code), style = MaterialTheme.typography.titleMedium)
                Spacer(Modifier.height(8.dp))
                QrScanner(
                    onQrCode = { raw ->
                        scanning = false
                        pasted = raw
                        if (!invite.redeeming && raw.isNotBlank()) onRedeem(raw)
                    },
                    modifier = Modifier.fillMaxWidth().height(280.dp).clip(RoundedCornerShape(20.dp)),
                )
                TextButton(onClick = { scanning = false }) { Text(stringResource(R.string.close)) }
            }
        }
    }
    Column(
        Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 20.dp)
            .navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(stringResource(R.string.pair_invite), style = MaterialTheme.typography.headlineSmall)
        if (draft == null) {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                label = { Text(stringResource(R.string.device_name)) },
                modifier = Modifier.fillMaxWidth(),
                singleLine = true,
            )
            Button(
                onClick = { onBegin(name) },
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(stringResource(R.string.pair_prepare_key))
            }
        } else {
            Text(
                stringResource(R.string.pair_invite_wait),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(stringResource(R.string.pair_device_fingerprint), style = MaterialTheme.typography.titleSmall)
            SelectionContainer {
                Text(
                    draft.deviceKeyFingerprint,
                    fontFamily = LuviaTheme.mono,
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            OutlinedTextField(
                value = pasted,
                onValueChange = { if (!invite.redeeming) pasted = it },
                label = { Text(stringResource(R.string.pair_paste_invite)) },
                modifier = Modifier.fillMaxWidth(),
                enabled = !invite.redeeming,
            )
            Button(
                onClick = {
                    if (invite.redeeming || pasted.isBlank()) return@Button
                    onRedeem(pasted)
                },
                enabled = !invite.redeeming && pasted.isNotBlank(),
                modifier = Modifier.fillMaxWidth(),
            ) {
                if (invite.redeeming) {
                    CircularProgressIndicator(Modifier.height(18.dp).width(18.dp), strokeWidth = 2.dp)
                } else {
                    Text(stringResource(R.string.pair_redeem))
                }
            }
            OutlinedButton(
                onClick = {
                    if (invite.redeeming) return@OutlinedButton
                    val granted = ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                        PackageManager.PERMISSION_GRANTED
                    if (granted) scanning = true else cameraPermission.launch(Manifest.permission.CAMERA)
                },
                enabled = !invite.redeeming,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(stringResource(R.string.scan))
            }
            TextButton(onClick = onCancel) {
                Text(stringResource(R.string.pair_cancel_invite))
            }
        }
        cameraMessage?.let { message ->
            Text(message, color = MaterialTheme.colorScheme.error)
        }
        invite.errorMessage?.let { message ->
            Text(localizeUiMessage(message), color = MaterialTheme.colorScheme.error)
        }
    }
}
