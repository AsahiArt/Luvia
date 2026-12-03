package tech.asahiart.luvia

import tech.asahiart.luvia.HostUhpState
import tech.asahiart.luvia.thread.AgentThread
import tech.asahiart.luvia.thread.AskOption
import tech.asahiart.luvia.thread.NowState
import android.content.Context
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import java.io.File
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import tech.asahiart.luvia.thread.EQUAL_PANE_SEGMENT_MAX
import tech.asahiart.luvia.ui.ConnectionBadge
import tech.asahiart.luvia.ui.HostUiModel
import tech.asahiart.luvia.ui.TerminalPaneChoice
import tech.asahiart.luvia.ui.TerminalUiModel
import tech.asahiart.luvia.TerminalControl as SharedTerminalControl
import tech.asahiart.luvia.ui.TerminalControl as TerminalControlState

data class PairingUiState(
    val draft: PairingDraft? = null,
    val errorMessage: String? = null,
    val completing: Boolean = false,
    val pairedHostId: String? = null,
)

data class TailnetLoginUiState(
    val observing: Boolean = false,
    val confirming: Boolean = false,
    val address: String = "",
    val port: Int = 22,
    val username: String = "",
    val fingerprint: String? = null,
    val errorMessage: String? = null,
    val hostId: String? = null,
)

data class InviteDeviceUiState(
    val draft: InviteDraft? = null,
    val redeeming: Boolean = false,
    val errorMessage: String? = null,
    val hostId: String? = null,
)

class LuviaViewModel(
    store: HostStore,
    vault: DeviceKeyVault,
    private val appContext: Context,
) : ViewModel() {
    private val manager = HostManager(store, vault, viewModelScope)
    private val uhpRegistry = HostUhpRegistry(manager, viewModelScope)
    private val observeJobs = mutableMapOf<String, Job>()
    private val controls = mutableMapOf<String, SharedTerminalControl>()
    private val identities = mutableMapOf<String, TerminalIdentity>()
    private val triedTerminals = mutableMapOf<String, MutableSet<String>>()
    private val suppressAutoConnect = mutableSetOf<String>()

    val hosts: StateFlow<List<HostRuntime>> = manager.hosts
    val catalogReady: StateFlow<Boolean> = manager.catalogReady
    val now: StateFlow<NowState> = uhpRegistry.now
    val hostStates: StateFlow<Map<String, HostUhpState>> = uhpRegistry.states

    fun answer(thread: AgentThread, option: AskOption) = uhpRegistry.answer(thread, option)

    fun markViewed(thread: AgentThread) = uhpRegistry.markViewed(thread)
    val surfaces: StateFlow<Map<String, HostUhpState>> = uhpRegistry.states


    private val _pairing = MutableStateFlow(PairingUiState())
    val pairing: StateFlow<PairingUiState> = _pairing.asStateFlow()
    private val _tailnet = MutableStateFlow(TailnetLoginUiState())
    val tailnetLogin: StateFlow<TailnetLoginUiState> = _tailnet.asStateFlow()
    private val _invite = MutableStateFlow(InviteDeviceUiState())
    val inviteDevice: StateFlow<InviteDeviceUiState> = _invite.asStateFlow()
    private var pendingAccount: ObservedAccountHost? = null
    private var tailnetJob: Job? = null
    private var tailnetEpoch = 0
    private var inviteJob: Job? = null
    private var inviteEpoch = 0
    private val tailnetOpener = tailscaleCheckUrlOpener(appContext)

    private val _terminals = MutableStateFlow<Map<String, TerminalUiModel>>(emptyMap())
    val terminals: StateFlow<Map<String, TerminalUiModel>> = _terminals.asStateFlow()
    private val _terminalPreviews = MutableStateFlow<Map<String, String>>(emptyMap())
    val terminalPreviews: StateFlow<Map<String, String>> = _terminalPreviews.asStateFlow()
    val pushRegistration: StateFlow<PushRegistration?> = manager.pushRegistration

    private val pushListener = object : PushRegistrar.Listener {
        override fun onEndpoint(endpoint: String) {
            applyPushEndpoint(endpoint)
        }

        override fun onUnregistered() {
            manager.setPushRegistration(null)
        }
    }

    init {
        manager.setAccountCheckUrlOpener(tailnetOpener)
        PushRegistrar.listener = pushListener
        if (PushRegistrar.wantsPush(appContext)) {
            PushRegistrar.cachedEndpoint(appContext)?.let { applyPushEndpoint(it) }
            PushRegistrar.registerApp(appContext)
        }
    }


    fun beginPairing(deviceLabel: String, role: HostRole) {
        val label = deviceLabel.trim()
        if (label.isEmpty()) {
            _pairing.update { it.copy(errorMessage = "Enter a device label.") }
            return
        }
        when (val result = manager.beginPairing(label, role)) {
            is Outcome.Ok -> _pairing.value = PairingUiState(draft = result.value)
            is Outcome.Err -> _pairing.update { it.copy(errorMessage = result.failure.pairingMessage()) }
        }
    }

    fun completePairing(
        rawCode: String,
        shortHost: String = "",
        host: String = "",
        port: String = "",
        user: String = "",
        onSuccess: () -> Unit,
    ) {
        val draft = _pairing.value.draft ?: return
        if (_pairing.value.completing) return
        viewModelScope.launch {
            _pairing.update { it.copy(completing = true, errorMessage = null) }
            val trimmed = rawCode.trim()
            val material =
                if (looksLikeShortCode(trimmed)) {
                    when (val redeemed = redeemShortCode(trimmed, draft.deviceKeyFingerprint, shortHost)) {
                        is Outcome.Err -> {
                            _pairing.update {
                                it.copy(
                                    completing = false,
                                    errorMessage = pairingFailureCopy(redeemed.failure, trimmed),
                                )
                            }
                            return@launch
                        }
                        is Outcome.Ok -> redeemed.value
                    }
                } else {
                    trimmed
                }
            val parsedPort = port.trim().toIntOrNull()
            when (
                val result =
                    manager.completePairing(
                        draft,
                        material,
                        parseConnectionAddresses(host),
                        parsedPort,
                        user.trim().ifEmpty { null },
                    )
            ) {
                is Outcome.Ok -> {
                    val profile = result.value
                    suppressAutoConnect.remove(profile.hostId)
                    _pairing.value = PairingUiState(pairedHostId = profile.hostId)
                    onSuccess()
                }
                is Outcome.Err ->
                    _pairing.update {
                        it.copy(
                            completing = false,
                            errorMessage = pairingFailureCopy(result.failure, material),
                        )
                    }
            }
        }
    }

    fun updateConnection(
        hostId: String,
        name: String,
        hosts: String,
        port: String,
        user: String,
    ) {
        viewModelScope.launch {
            manager.updateConnection(
                hostId,
                name,
                parseConnectionAddresses(hosts),
                port.trim().toIntOrNull() ?: 0,
                user,
            )
        }
    }


    fun cancelPairing() {
        _pairing.value = PairingUiState()
    }

    fun clearPairingDraft() {
        _pairing.update { it.copy(draft = null, errorMessage = null, completing = false) }
    }

    fun clearPairingError() {
        _pairing.update { it.copy(errorMessage = null) }
    }

    /** Blank [port] means 22. Does not save the fingerprint. */
    fun observeTailnetAccount(address: String, port: String, username: String) {
        if (_tailnet.value.observing || _tailnet.value.confirming) return
        val parsed = port.trim().ifEmpty { "22" }.toIntOrNull()
        if (parsed == null || parsed !in 1..65535) {
            _tailnet.update { it.copy(errorMessage = "SSH port must be between 1 and 65535.") }
            return
        }
        val epoch = ++tailnetEpoch
        tailnetJob?.cancel()
        tailnetJob = viewModelScope.launch {
            if (epoch != tailnetEpoch) return@launch
            _tailnet.update {
                it.copy(observing = true, errorMessage = null, fingerprint = null, hostId = null)
            }
            when (val result = manager.observeTailnetAccount(address, parsed, username)) {
                is Outcome.Err -> {
                    if (epoch != tailnetEpoch) return@launch
                    pendingAccount = null
                    _tailnet.update {
                        it.copy(observing = false, errorMessage = result.failure.userMessage())
                    }
                }
                is Outcome.Ok -> {
                    if (epoch != tailnetEpoch) return@launch
                    val observed = result.value
                    pendingAccount = observed
                    _tailnet.value =
                        TailnetLoginUiState(
                            address = observed.address,
                            port = observed.port,
                            username = observed.username,
                            fingerprint = observed.fingerprint,
                        )
                }
            }
        }
    }

    /**
     * [confirmedFingerprint] must be the full SHA256 fingerprint shown from
     * [tailnetLogin], not [shortFingerprint]. A mismatch saves nothing.
     */
    fun confirmTailnetAccount(confirmedFingerprint: String) {
        val observed = pendingAccount ?: return
        if (_tailnet.value.confirming) return
        val epoch = ++tailnetEpoch
        tailnetJob?.cancel()
        tailnetJob = viewModelScope.launch {
            if (epoch != tailnetEpoch) return@launch
            _tailnet.update { it.copy(confirming = true, errorMessage = null) }
            val result = manager.confirmTailnetAccount(observed, confirmedFingerprint, tailnetOpener)
            if (epoch != tailnetEpoch) return@launch
            when (result) {
                is Outcome.Ok -> {
                    pendingAccount = null
                    suppressAutoConnect.remove(result.value.hostId)
                    _tailnet.value = TailnetLoginUiState(hostId = result.value.hostId)
                }
                is Outcome.Err ->
                    _tailnet.update {
                        it.copy(confirming = false, errorMessage = result.failure.userMessage())
                    }
            }
        }
    }

    fun cancelTailnetLogin() {
        tailnetEpoch++
        tailnetJob?.cancel()
        tailnetJob = null
        manager.cancelInFlightInstall()
        pendingAccount = null
        _tailnet.value = TailnetLoginUiState()
    }

    fun beginInvite(deviceName: String) {
        val name = deviceName.trim()
        if (name.isEmpty()) {
            _invite.update { it.copy(errorMessage = "Enter a device name.") }
            return
        }
        when (val result = manager.beginInvite(name)) {
            is Outcome.Ok -> _invite.value = InviteDeviceUiState(draft = result.value)
            is Outcome.Err -> _invite.update { it.copy(errorMessage = result.failure.userMessage()) }
        }
    }

    /** [uri] is the scanned `luvia3:` text. The phone does not send a role. */
    fun redeemDeviceInvite(uri: String) {
        val draft = _invite.value.draft ?: return
        if (_invite.value.redeeming) return
        val epoch = ++inviteEpoch
        inviteJob?.cancel()
        inviteJob = viewModelScope.launch {
            if (epoch != inviteEpoch) return@launch
            _invite.update { it.copy(redeeming = true, errorMessage = null) }
            val result = manager.redeemDeviceInvite(draft, uri)
            if (epoch != inviteEpoch) return@launch
            when (result) {
                is Outcome.Ok -> {
                    suppressAutoConnect.remove(result.value.hostId)
                    _invite.value = InviteDeviceUiState(hostId = result.value.hostId)
                }
                is Outcome.Err ->
                    _invite.update {
                        it.copy(redeeming = false, errorMessage = result.failure.userMessage())
                    }
            }
        }
    }

    fun cancelInvite() {
        inviteEpoch++
        inviteJob?.cancel()
        inviteJob = null
        manager.cancelInFlightInstall()
        _invite.value = InviteDeviceUiState()
    }

    fun connect(hostId: String) {
        suppressAutoConnect.remove(hostId)
        manager.connect(hostId)
    }

    fun autoConnect(hostId: String) {
        if (hostId in suppressAutoConnect) return
        val runtime = manager.hosts.value.firstOrNull { it.profile.hostId == hostId } ?: return
        when (hostChrome(runtime.link, runtime.freshness)) {
            HostChrome.Live, HostChrome.Reconnecting -> return
            HostChrome.Offline -> manager.connect(hostId)
        }
    }

    fun disconnect(hostId: String) {
        suppressAutoConnect.add(hostId)
        stopTerminal(hostId)
        manager.disconnect(hostId)
    }

    fun refresh(hostId: String) {
        viewModelScope.launch {
            manager.refresh(hostId)
        }
        uhpRegistry.workspace(hostId).shown()
    }

    fun refreshAll() {
        viewModelScope.launch {
            manager.hosts.value.forEach { runtime ->
                manager.refresh(runtime.profile.hostId)
            }
        }
    }

    fun unpair(hostId: String) {
        viewModelScope.launch {
            stopTerminal(hostId)
            manager.unpair(hostId)
        }
    }

    fun ensureTerminal(hostId: String, paneId: String? = null) {
        val runtime = manager.hosts.value.firstOrNull { it.profile.hostId == hostId } ?: return
        val observer = runtime.profile.role == HostRole.Observer
        val identity = terminalIdentity(runtime, paneId)
        val panes = terminalPaneChoices(runtime, identity?.paneId)
        if (identity == null) {
            observeJobs.remove(hostId)?.cancel()
            identities.remove(hostId)
            _terminals.update {
                it + (
                    hostId to TerminalUiModel(
                        title = runtime.snapshot?.sessionName ?: runtime.profile.name,
                        text = "",
                        isAnsi = false,
                        isTruncated = false,
                        control = TerminalControlState.Observing,
                        canControl = !observer,
                        errorText = "No live pane to observe. Focus a pane on the Host, then refresh.",
                        panes = panes,
                    )
                    )
            }
            return
        }
        val currentIdentity = identities[hostId]
        val jobActive = observeJobs[hostId]?.isActive == true
        if (paneId == null && currentIdentity == identity && jobActive) {
            _terminals.update { map ->
                val current = map[hostId] ?: return@update map
                map + (hostId to current.copy(panes = panes, paneId = identity.paneId))
            }
            return
        }
        if (paneId != null) {
            triedTerminals[hostId] = mutableSetOf(identity.terminalId)
        }
        startTerminalObserve(hostId, runtime, identity, observer, panes)
    }

    private fun startTerminalObserve(
        hostId: String,
        runtime: HostRuntime,
        identity: TerminalIdentity,
        observer: Boolean,
        panes: List<TerminalPaneChoice>,
    ) {
        observeJobs.remove(hostId)?.cancel()
        identities[hostId] = identity
        val title = panes.firstOrNull { it.paneId == identity.paneId }?.title
            ?: runtime.snapshot?.sessionName
            ?: runtime.profile.name
        _terminals.update { current ->
            val previous = current[hostId]
            current + (
                hostId to TerminalUiModel(
                    title = title,
                    text = if (previous?.paneId == identity.paneId) previous.text else "",
                    isAnsi = if (previous?.paneId == identity.paneId) previous.isAnsi else false,
                    isTruncated = if (previous?.paneId == identity.paneId) previous.isTruncated else false,
                    control = TerminalControlState.Observing,
                    canControl = !observer,
                    errorText = null,
                    paneId = identity.paneId,
                    panes = panes,
                    synced = previous?.takeIf { it.paneId == identity.paneId }?.synced == true,
                )
                )
        }
        observeJobs[hostId] = viewModelScope.launch {
            manager.observeTerminal(hostId, identity).collect { update ->
                applyTerminalUpdate(hostId, update)
            }
        }
    }

    fun requestControl(hostId: String) {
        val runtime = manager.hosts.value.firstOrNull { it.profile.hostId == hostId } ?: return
        if (runtime.profile.role != HostRole.Controller) return
        val identity = identities[hostId] ?: terminalIdentity(runtime) ?: return
        identities[hostId] = identity
        _terminals.update { map ->
            val current = map[hostId] ?: return@update map
            map + (hostId to current.copy(control = TerminalControlState.Requesting))
        }
        viewModelScope.launch {
            when (val result = manager.openTerminal(hostId, identity)) {
                is Outcome.Ok -> {
                    controls.remove(hostId)?.close()
                    controls[hostId] = result.value
                    _terminals.update { map ->
                        val current = map[hostId] ?: return@update map
                        map + (hostId to current.copy(control = TerminalControlState.Controlling))
                    }
                }
                is Outcome.Err -> {
                    val conflict = result.failure as? Failure.ControlConflict
                    _terminals.update { map ->
                        val current = map[hostId] ?: return@update map
                        map + (
                            hostId to current.copy(
                                control = if (conflict != null) {
                                    TerminalControlState.Conflict
                                } else {
                                    TerminalControlState.Observing
                                },
                                conflictMessage = conflict?.conflictMessage(),
                            )
                            )
                    }
                }
            }
        }
    }

    fun sendTerminalText(hostId: String, text: String) {
        val control = controls[hostId] ?: return
        viewModelScope.launch {
            control.typeLiteral(text)
        }
    }

    /** Drops exclusive control and leaves observe running. */
    fun releaseControl(hostId: String) {
        controls.remove(hostId)?.close()
        _terminals.update { map ->
            val current = map[hostId] ?: return@update map
            map + (hostId to current.copy(control = TerminalControlState.Observing, conflictMessage = null))
        }
    }

    fun sendTerminalKey(hostId: String, key: TerminalKey) {
        val control = controls[hostId] ?: return
        viewModelScope.launch {
            control.sendKey(key)
        }
    }

    fun workspace(hostId: String): HostUhp = uhpRegistry.workspace(hostId)

    fun refreshSection(hostId: String, section: HostSection) = uhpRegistry.refreshSection(hostId, section)

    fun setWakeEnabled(enabled: Boolean, uiContext: Context) {
        if (enabled) {
            PushRegistrar.registerApp(uiContext)
            PushRegistrar.cachedEndpoint(appContext)?.let { applyPushEndpoint(it) }
        } else {
            PushRegistrar.unregisterApp(appContext)
            manager.setPushRegistration(null)
        }
    }

    private fun applyPushEndpoint(endpoint: String) {
        val registration = PushRegistration(kind = "unifiedpush", token = endpoint)
        manager.setPushRegistration(registration)
    }


    override fun onCleared() {
        if (PushRegistrar.listener === pushListener) {
            PushRegistrar.listener = null
        }
        observeJobs.values.forEach { it.cancel() }
        observeJobs.clear()
        controls.values.forEach { it.close() }
        controls.clear()
        uhpRegistry.close()
        manager.close()
        super.onCleared()
    }

    fun stopTerminal(hostId: String) {
        observeJobs.remove(hostId)?.cancel()
        controls.remove(hostId)?.close()
        identities.remove(hostId)
        triedTerminals.remove(hostId)
        _terminals.update { it - hostId }
    }

    private fun applyTerminalUpdate(hostId: String, update: TerminalUpdate) {
        when (update) {
            is TerminalUpdate.Frame -> {
                triedTerminals.remove(hostId)
                if (update.frame.text.isNotBlank()) {
                    _terminalPreviews.update { it + (hostId to update.frame.text) }
                }
                _terminals.update { map ->
                    val current = map[hostId] ?: return@update map
                    map + (
                        hostId to current.copy(
                            text = update.frame.text,
                            isAnsi = update.frame.ansi,
                            isTruncated = update.frame.truncated,
                            errorText = null,
                            synced = true,
                        )
                        )
                }
            }
            is TerminalUpdate.Failed -> {
                val conflict = update.failure as? Failure.ControlConflict
                if (conflict != null) {
                    _terminals.update { map ->
                        val current = map[hostId] ?: return@update map
                        map + (
                            hostId to current.copy(
                                control = TerminalControlState.Conflict,
                                conflictMessage = conflict.conflictMessage(),
                            )
                            )
                    }
                    return
                }
                if (isGoneTerminal(update.failure)) {
                    rebindTerminal(hostId, update.failure)
                    return
                }
                _terminals.update { map ->
                    val current = map[hostId] ?: return@update map
                    map + (
                        hostId to current.copy(
                            errorText = update.failure.userMessage(),
                            control = TerminalControlState.Observing,
                        )
                        )
                }
            }
            is TerminalUpdate.Resyncing -> Unit
        }
    }

    private fun rebindTerminal(hostId: String, failure: Failure) {
        val runtime = manager.hosts.value.firstOrNull { it.profile.hostId == hostId }
        val observer = runtime?.profile?.role == HostRole.Observer
        val tried = triedTerminals.getOrPut(hostId) { mutableSetOf() }
        identities[hostId]?.terminalId?.let { tried += it }
        val next = runtime?.let { terminalIdentities(it).firstOrNull { identity -> identity.terminalId !in tried } }
        val panes = runtime?.let {
            terminalPaneChoices(it, next?.paneId ?: identities[hostId]?.paneId)
        }.orEmpty()
        if (runtime != null && next != null) {
            tried += next.terminalId
            startTerminalObserve(hostId, runtime, next, observer, panes)
            return
        }
        observeJobs.remove(hostId)?.cancel()
        identities.remove(hostId)
        _terminals.update { map ->
            val current = map[hostId]
            map + (
                hostId to (
                    current ?: TerminalUiModel(
                        title = runtime?.snapshot?.sessionName ?: runtime?.profile?.name ?: "Terminal",
                        text = "",
                        isAnsi = false,
                        isTruncated = false,
                        control = TerminalControlState.Observing,
                        canControl = !observer,
                    )
                    ).copy(
                    text = current?.text.orEmpty(),
                    errorText = failure.userMessage(),
                    panes = panes,
                    canControl = !observer,
                    control = TerminalControlState.Observing,
                )
                )
        }
    }

    class Factory(private val context: Context) : ViewModelProvider.Factory {
        @Suppress("UNCHECKED_CAST")
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            val app = context.applicationContext
            return LuviaViewModel(
                hostStore(app),
                DeviceKeyVault(app),
                app,
            ) as T
        }

        private companion object {
            // DataStore allows only one live instance per file for the whole process.
            @Volatile private var store: HostStore? = null

            fun hostStore(app: Context): HostStore = store ?: synchronized(this) {
                store ?: HostStore(File(app.filesDir, "hosts.json").absolutePath).also { store = it }
            }
        }
    }
}

internal fun HostRuntime.toUi(): HostUiModel {
    val agents = snapshot?.agents ?: profile.topology?.agents.orEmpty()
    val taskList = if (snapshot != null) tasks else profile.topology?.tasks.orEmpty()
    val sessionName = when (val current = link) {
        is HostLink.Online -> current.sessionName
        else -> snapshot?.sessionName ?: profile.topology?.sessionName
    }
    val (badge, connected) = when (link) {
        is HostLink.Connecting -> ConnectionBadge.Connecting to true
        is HostLink.Online -> when (freshness) {
            ConnectionFreshness.Live -> ConnectionBadge.Live to true
            ConnectionFreshness.Stale -> ConnectionBadge.Stale to true
            ConnectionFreshness.Offline -> ConnectionBadge.Offline to true
        }
        is HostLink.Failed -> ConnectionBadge.Offline to false
        is HostLink.Idle -> when (freshness) {
            ConnectionFreshness.Stale -> ConnectionBadge.Stale to false
            ConnectionFreshness.Live -> ConnectionBadge.Stale to false
            ConnectionFreshness.Offline -> ConnectionBadge.Offline to false
        }
    }
    return HostUiModel(
        id = profile.hostId,
        name = profile.name,
        address = profile.lastGood ?: profile.hints.firstOrNull().orEmpty(),
        addresses = profile.hints,
        port = profile.port,
        user = profile.user,
        sessionName = sessionName,
        connection = badge,
        workingAgents = agents.count { it.status == AgentStatus.Working },
        blockedAgents = agents.count { it.status == AgentStatus.Blocked },
        completedAgents = agents.count { it.status == AgentStatus.Done },
        activeTask = taskList.firstOrNull { !it.status.equals("done", ignoreCase = true) }?.title,
        lastUpdatedEpochMs = profile.lastUpdatedEpochMs,
        errorMessage = (link as? HostLink.Failed)?.failure?.connectMessage(),
        pairingRevoked = (link as? HostLink.Failed)?.failure?.isPairingRevoked() == true,
        isObserver = profile.role == HostRole.Observer,
        connected = connected,
        hasSnapshot = snapshot != null,
        backend = backend,
        firstBlockedPaneId = agents.firstOrNull { it.status == AgentStatus.Blocked }?.paneId,
        isTailnetAccount = profile.access == HostAccess.TailnetAccount,
    )
}

internal fun List<HostRuntime>.toSortedUi(
    attentionByHost: Map<String, Int> = emptyMap(),
): List<HostUiModel> =
    mapIndexed { index, runtime ->
        val ui = runtime.toUi()
        val attention = maxOf(ui.blockedAgents, attentionByHost[ui.id] ?: 0)
        index to ui.copy(blockedAgents = attention)
    }
        .sortedWith(
            compareBy<Pair<Int, HostUiModel>> { (_, host) ->
                when {
                    host.blockedAgents > 0 -> 0
                    host.connection == ConnectionBadge.Live -> 1
                    else -> 2
                }
            }.thenBy { it.first },
        )
        .map { it.second }

private fun pairingFailureCopy(failure: Failure, rawCode: String): String {
    if (failure.isPairingSetupFailure()) return failure.pairingMessage()
    val decoded = PairingCodes.decode(rawCode)
    return if (decoded is Outcome.Ok) {
        pairingConnectMessage(failure, decoded.value.hints, decoded.value.port)
    } else {
        failure.pairingMessage()
    }
}

private fun isGoneTerminal(failure: Failure): Boolean =
    failure is Failure.TerminalGone ||
        failure is Failure.StaleRoute ||
        failure is Failure.StaleServer ||
        failure.userMessage().contains("no longer available", ignoreCase = true)

private fun terminalIdentity(runtime: HostRuntime, paneId: String? = null): TerminalIdentity? {
    val identities = terminalIdentities(runtime)
    return if (paneId != null) identities.firstOrNull { it.paneId == paneId } else identities.firstOrNull()
}

private fun terminalIdentities(runtime: HostRuntime): List<TerminalIdentity> {
    val snapshot = runtime.snapshot ?: return emptyList()
    val panes = snapshot.panes.filter { !it.terminalId.isNullOrBlank() }
    val ordered = panes.filter { it.focused } + panes.filter { !it.focused }
    return ordered.mapNotNull { pane ->
        val terminalId = pane.terminalId ?: return@mapNotNull null
        TerminalIdentity(
            serverGeneration = snapshot.serverGeneration,
            terminalId = terminalId,
            paneId = pane.paneId,
        )
    }
}

internal fun terminalPaneChoices(runtime: HostRuntime, paneId: String? = null): List<TerminalPaneChoice> {
    val snapshot = runtime.snapshot ?: return emptyList()
    val agents = snapshot.agents.associateBy { it.paneId }
    val live = snapshot.panes.filter { !it.terminalId.isNullOrBlank() }
    return live.panesForTerminal(paneId).map { pane ->
        val agent = agents[pane.paneId]
        TerminalPaneChoice(
            paneId = pane.paneId,
            title = listOfNotNull(
                pane.agentName?.takeIf { it.isNotBlank() },
                agent?.name?.takeIf { it.isNotBlank() },
                agent?.agent?.takeIf { it.isNotBlank() },
                pane.cwd?.substringAfterLast('/'),
            ).firstOrNull() ?: "Pane ${pane.paneId}",
            cwd = pane.cwd ?: agent?.cwd,
        )
    }
}

private fun List<PaneSummary>.panesForTerminal(paneId: String?): List<PaneSummary> {
    if (isEmpty()) return this
    val anchorId = paneId ?: firstOrNull { it.focused }?.paneId ?: first().paneId
    val anchor = firstOrNull { it.paneId == anchorId }
    val workspace = anchor?.workspaceIndex
    val tab = anchor?.tabIndex
    if (workspace != null && tab != null) {
        return filter { it.workspaceIndex == workspace && it.tabIndex == tab }
    }
    return windowAround(anchorId, EQUAL_PANE_SEGMENT_MAX)
}

private fun List<PaneSummary>.windowAround(paneId: String?, limit: Int): List<PaneSummary> {
    if (size <= limit || limit <= 0) return this
    val index = indexOfFirst { it.paneId == paneId }
    if (index < 0) return take(limit)
    val start = (index - limit / 2).coerceIn(0, size - limit)
    return subList(start, start + limit)
}
