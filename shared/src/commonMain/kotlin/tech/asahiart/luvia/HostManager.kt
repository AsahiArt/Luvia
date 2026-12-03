package tech.asahiart.luvia

import kotlin.concurrent.atomics.AtomicBoolean
import kotlin.concurrent.atomics.AtomicInt
import kotlin.concurrent.atomics.AtomicReference
import kotlin.concurrent.atomics.ExperimentalAtomicApi
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Clock
import kotlin.time.ExperimentalTime
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow

import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

public sealed class HostLink {
    public object Idle : HostLink()

    public object Connecting : HostLink()

    public data class Online(
        public val address: String,
        public val sessionName: String?,
    ) : HostLink()

    public data class Failed(
        public val failure: Failure,
    ) : HostLink()
}

public data class HostRuntime(
    public val profile: HostProfile,
    public val link: HostLink,
    public val snapshot: SessionSnapshot?,
    public val tasks: List<TaskSummary>,
    public val freshness: ConnectionFreshness,
    public val backend: String = "luvus",
)


public data class PairingDraft(
    public val deviceLabel: String,
    public val role: HostRole,
    public val authorizedKeysLine: String,
    public val deviceKeyFingerprint: String,
    public val command: String,
    internal val privateKeyOpenssh: String,
)

public class HostManager internal constructor(
    store: HostStore,
    vault: DeviceKeyVault,
    scope: CoroutineScope,
    private val openProfile: suspend (HostProfile, DeviceCredential) -> ProfileConnectResult,
) {
    public constructor(
        store: HostStore,
        vault: DeviceKeyVault,
        scope: CoroutineScope,
    ) : this(store, vault, scope, ::connectToProfile)

    private val store: HostStore = store
    private val vault: DeviceKeyVault = vault
    private val cleanupScope: CoroutineScope = CoroutineScope(scope.coroutineContext + SupervisorJob())
    private val job: Job = SupervisorJob(scope.coroutineContext[Job])
    private val mgrScope: CoroutineScope = CoroutineScope(scope.coroutineContext + job)
    private val mutex: Mutex = Mutex()
    private val installMutex = Mutex()
    private val live: MutableMap<String, LiveHost> = mutableMapOf()
    private val links: MutableMap<String, HostLink> = mutableMapOf()
    private val connectJobs: MutableMap<String, Job> = mutableMapOf()
    private val topologyJobs: MutableMap<String, Job> = mutableMapOf()
    private val connectWatches: MutableStateFlow<Map<String, ConnectWatch>> = MutableStateFlow(emptyMap())
    private var catalogHosts: List<HostProfile> = emptyList()
    private val hostsState: MutableStateFlow<List<HostRuntime>> =
        MutableStateFlow(emptyList())
    private val catalogReadyState: MutableStateFlow<Boolean> = MutableStateFlow(false)
    private val pushRegistrationState: MutableStateFlow<PushRegistration?> = MutableStateFlow(null)
    private var pushEnabled: Boolean = false

    @OptIn(ExperimentalAtomicApi::class)
    private val accountCheckOpener = AtomicReference<CheckUrlOpener?>(null)

    /** Bumped when the person leaves an in-flight confirm or redeem. */
    @OptIn(ExperimentalAtomicApi::class)
    private val installGeneration = AtomicInt(0)

    @OptIn(ExperimentalAtomicApi::class)
    private val accountDialTimeoutMs = AtomicReference(accountConnectTimeoutMaxMs())

    /** Tests replace the real SSH dial. Production calls [connectStoredAccount]. */
    internal var openAccount: suspend (HostProfile, CheckUrlOpener, Int) -> ProfileConnectResult =
        ::connectStoredAccount

    /** Tests replace [redeemHostInvite]. */
    internal var redeemInviteCall: suspend (String, String, String, Int) -> Outcome<RedeemedInvite> =
        ::redeemHostInvite

    /** Tests replace [observeAccountHost]. */
    internal var observeAccountCall: suspend (String, Int, Int) -> Outcome<String> =
        ::observeAccountHost
    private val busEventsFlow: MutableSharedFlow<Pair<String, BusEvent>> =
        MutableSharedFlow(extraBufferCapacity = 32)


    public val hosts: StateFlow<List<HostRuntime>> = hostsState.asStateFlow()

    /**
     * False until the host catalog has emitted once.
     * The initial empty [hosts] list is not a paired-or-not answer.
     */
    public val catalogReady: StateFlow<Boolean> = catalogReadyState.asStateFlow()

    /** Last successfully connected host, for cold start. Null when nothing is paired. */
    public fun preferredHostId(): String? =
        preferredStartupHost(hostsState.value.map { it.profile })?.hostId
    public val pushRegistration: StateFlow<PushRegistration?> = pushRegistrationState.asStateFlow()
    internal val busEvents: SharedFlow<Pair<String, BusEvent>> = busEventsFlow.asSharedFlow()

    public fun setPushRegistration(registration: PushRegistration?) {
        if (registration == null) {
            pushRegistrationState.value = null
            unregisterPush()
        } else {
            registerPush(registration)
        }
    }

    public fun registerPush(registration: PushRegistration) {
        pushRegistrationState.value = registration
        pushEnabled = true
        mgrScope.launch { pushToLiveHosts(registration) }
    }

    public fun unregisterPush() {
        pushEnabled = false
        mgrScope.launch { unregisterLiveHosts() }
    }

    /** Registers or clears push on one live host. Does not change the global registration. */
    public fun setPushEnabled(hostId: String, enabled: Boolean) {
        mgrScope.launch { setPushEnabledOn(hostId, enabled) }
    }

    init {
        mgrScope.launch {
            store.catalog.collect { catalog ->
                mutex.withLock {
                    catalogHosts = catalog.hosts
                    publishLocked(catalogHosts)
                    catalogReadyState.value = true
                }
            }
        }
    }

    public fun beginPairing(deviceLabel: String, role: HostRole): Outcome<PairingDraft> {
        return when (val generated = DeviceKeys.generate()) {
            is Outcome.Err -> fail(generated.failure)
            is Outcome.Ok ->
                ok(
                    PairingDraft(
                        deviceLabel = deviceLabel,
                        role = role,
                        authorizedKeysLine = generated.value.identity.authorizedKeys,
                        deviceKeyFingerprint = generated.value.identity.fingerprint,
                        command = pairCommandFor(deviceLabel, role, generated.value.identity.authorizedKeys),
                        privateKeyOpenssh = generated.value.privateKeyOpenssh,
                    ),
                )
        }
    }

    public suspend fun completePairing(
        draft: PairingDraft,
        rawCode: String,
        addresses: List<String> = emptyList(),
        port: Int? = null,
        user: String? = null,
    ): Outcome<HostProfile> {
        val code =
            when (val decoded = PairingCodes.decode(rawCode)) {
                is Outcome.Err -> return fail(decoded.failure)
                is Outcome.Ok -> decoded.value
            }
        if (code.deviceKey != draft.deviceKeyFingerprint) {
            return fail(Failure.ProtocolError("pairing code is for a different device key"))
        }
        val profile =
            when (val built = deviceProfile(code, addresses, port, user)) {
                is Outcome.Err -> return fail(built.failure)
                is Outcome.Ok -> built.value
            }
        return connectInstalled(profile, draft.privateKeyOpenssh)
    }

    private suspend fun deviceProfile(
        code: PairingCode,
        addresses: List<String>,
        port: Int?,
        user: String?,
    ): Outcome<HostProfile> {
        val fallbackAddresses = buildList {
            addAll(code.hints)
            val fqdn = code.tailnetFqdn
            if (!fqdn.isNullOrBlank() && fqdn !in this) add(fqdn)
        }
        val reachability =
            when (val parsed = parseReachability(addresses, port, user, fallbackAddresses, code.port, code.user)) {
                is Outcome.Err -> return fail(parsed.failure)
                is Outcome.Ok -> parsed.value
            }
        val previous = store.current().hosts.firstOrNull { it.hostId == code.hostId }
        val typedAddresses = addresses.any { it.isNotBlank() }
        return ok(
            HostProfile(
                id = code.deviceId,
                hostId = code.hostId,
                role = code.role,
                lastStatus = HostStatus.Unknown,
                lastUpdatedEpochMs = nowEpochMs(),
                topology = null,
                name = if (previous != null) previous.name else code.name,
                tailnetFqdn = code.tailnetFqdn,
                user = reachability.user,
                port = reachability.port,
                bridgePath = code.bridgePath,
                hostKeys = code.hostKeys.toSet(),
                hints = if (typedAddresses) reachability.addresses else code.hints,
                lastGood = null,
                access = HostAccess.DeviceGrant,
            ),
        )
    }


    /**
     * Upserts [profile] and connects once. On failure the previous row is
     * restored, or the new row is removed when there was none.
     * Account await matches the dial budget; device pairing stays at 45s.
     */
    @OptIn(ExperimentalAtomicApi::class)
    private suspend fun connectInstalled(
        profile: HostProfile,
        privateKeyOpenssh: String? = null,
        generation: Int = installGeneration.load(),
    ): Outcome<HostProfile> = installMutex.withLock {
        val previous = store.current().hosts.firstOrNull { it.hostId == profile.hostId }
        if (installGeneration.load() != generation) return@withLock fail(Failure.Closed())
        if (privateKeyOpenssh != null) {
            try {
                vault.save(profile.id, privateKeyOpenssh)
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                return@withLock fail(Failure.ProtocolError("Could not store the device key on this device."))
            }
        }
        try {
            store.upsert(profile)
            mutex.withLock {
                catalogHosts = store.current().hosts
                publishLocked(catalogHosts)
            }
            connectDevice(profile.hostId, profile.id)
            when (val reach = awaitCurrentConnect(profile.hostId, awaitBudgetMs(profile))) {
                is Outcome.Ok -> {
                    if (installGeneration.load() != generation) {
                        withContext(NonCancellable) {
                            restoreInstalled(profile, previous)
                        }
                        return@withLock fail(Failure.Closed())
                    }
                    if (privateKeyOpenssh != null && previous != null && previous.id != profile.id) {
                        vault.delete(previous.id)
                    }
                    val stored =
                        store.current().hosts.firstOrNull { it.hostId == profile.hostId } ?: profile
                    ok(stored)
                }
                is Outcome.Err -> {
                    restoreInstalled(profile, previous)
                    fail(reach.failure)
                }
            }
        } catch (error: CancellationException) {
            withContext(NonCancellable) {
                restoreInstalled(profile, previous)
            }
            throw error
        }
    }

    private suspend fun restoreInstalled(profile: HostProfile, previous: HostProfile?) {
        if (previous == null) {
            unpair(profile.hostId)
        } else {
            retireConnect(profile.hostId)
            if (previous.id != profile.id) {
                vault.delete(profile.id)
            }
            store.upsert(previous)
            mutex.withLock {
                catalogHosts = store.current().hosts
                publishLocked(catalogHosts)
            }
            connectDevice(previous.hostId, previous.id)
        }
    }

    @OptIn(ExperimentalAtomicApi::class)
    private fun awaitBudgetMs(profile: HostProfile): Long =
        if (profile.access == HostAccess.TailnetAccount) {
            accountDialTimeoutMs.load().toLong() + 2_000L
        } else {
            45_000L
        }

    @OptIn(ExperimentalAtomicApi::class)
    private suspend fun openTailnetAccount(profile: HostProfile): ProfileConnectResult {
        if (profile.accountPin() == null) {
            return ProfileConnectResult(fail(Failure.HostKeyPinRequired()))
        }
        val opener =
            accountCheckOpener.load()
                ?: return ProfileConnectResult(
                    fail(
                        Failure.ProtocolError(
                            "Set the Tailscale check URL opener before connecting this account.",
                        ),
                    ),
                )
        return openAccount(profile, opener, accountDialTimeoutMs.load())
    }

    public suspend fun updateConnection(
        hostId: String,
        name: String,
        addresses: List<String>,
        port: Int,
        user: String,
    ): Outcome<HostProfile> {
        val current =
            store.current().hosts.firstOrNull { it.hostId == hostId }
                ?: return fail(Failure.NotFound("host not found"))
        val reachability =
            when (val parsed = parseReachability(addresses, port, user, current.hints, current.port, current.user)) {
                is Outcome.Err -> return fail(parsed.failure)
                is Outcome.Ok -> parsed.value
            }
        val resolvedName = name.trim().ifEmpty { current.name }
        val last =
            current.lastGood?.takeIf { it in reachability.addresses }
        val confirmedName =
            if (current.access == HostAccess.TailnetAccount) {
                reachability.addresses
                    .firstOrNull { it.isNotBlank() }
                    ?.trim()
                    ?.takeIf { !isLiteralIp(it) }
            } else {
                current.tailnetFqdn
            }
        val updated =
            current.copy(
                name = resolvedName,
                user = reachability.user,
                port = reachability.port,
                hints = reachability.addresses,
                tailnetFqdn = confirmedName,
                lastGood = last,
                lastUpdatedEpochMs = nowEpochMs(),
            )
        store.upsert(updated)
        flushTopology(hostId)
        val shouldReconnect =
            mutex.withLock {
                catalogHosts = catalogHosts.map { if (it.hostId == hostId) updated else it }
                publishLocked(catalogHosts)
                val liveHost = live[hostId]
                val connecting = connectJobs.containsKey(hostId)
                val online = links[hostId] is HostLink.Online || links[hostId] is HostLink.Connecting
                Triple(liveHost != null || connecting || online, connectJobs.remove(hostId), live.remove(hostId))
            }
        shouldReconnect.second?.cancel()
        shouldReconnect.third?.close()
        if (shouldReconnect.first) {
            mutex.withLock { links[hostId] = HostLink.Idle }
            connect(hostId)
        }
        return ok(updated)
    }

    /**
     * Read the SSH host key and disconnect before user-auth.
     * Does not write the catalog. Show [ObservedAccountHost.fingerprint]
     * and pass that exact string to [confirmTailnetAccount].
     */
    public suspend fun observeTailnetAccount(
        address: String,
        port: Int,
        username: String,
        timeoutMs: Int = accountObserveTimeoutMaxMs(),
    ): Outcome<ObservedAccountHost> {
        val timeout =
            when (val bounded = boundedProductTimeout(timeoutMs, accountObserveTimeoutMaxMs())) {
                is Outcome.Err -> return fail(bounded.failure)
                is Outcome.Ok -> bounded.value
            }
        val endpoint = address.trim()
        val trimmedAddress = endpoint.substringAfter('@').trim()
        val trimmedUser = if ('@' in endpoint) endpoint.substringBefore('@').trim() else username.trim()
        if (port !in 1..65535 || trimmedAddress.isEmpty() || '@' in trimmedAddress || trimmedUser.isEmpty()) {
            return fail(Failure.Transport("incomplete account endpoint"))
        }
        val fingerprint =
            when (val observed = observeAccountCall(trimmedAddress, port, timeout)) {
                is Outcome.Err -> return fail(observed.failure)
                is Outcome.Ok -> observed.value.trim()
            }
        if (!isOpensshSha256Fingerprint(fingerprint)) {
            return fail(Failure.HostKeyPinRequired())
        }
        return ok(ObservedAccountHost(trimmedAddress, port, trimmedUser, fingerprint))
    }

    /**
     * Persist [confirmedFingerprint] and open SSH `none` only when it is the
     * fingerprint [observeTailnetAccount] just returned. A mismatch, a blank
     * pin, or a failed dial writes nothing new. Reconnect later uses the
     * stored pin and does not observe again.
     */
    @OptIn(ExperimentalAtomicApi::class)
    public suspend fun confirmTailnetAccount(
        observed: ObservedAccountHost,
        confirmedFingerprint: String,
        openCheckUrl: CheckUrlOpener,
        timeoutMs: Int = accountConnectTimeoutMaxMs(),
    ): Outcome<HostProfile> {
        val timeout =
            when (val bounded = boundedProductTimeout(timeoutMs, accountConnectTimeoutMaxMs())) {
                is Outcome.Err -> return fail(bounded.failure)
                is Outcome.Ok -> bounded.value
            }
        val address = observed.address.trim()
        val username = observed.username.trim()
        val shown = observed.fingerprint.trim()
        val confirmed = confirmedFingerprint.trim()
        if (observed.port !in 1..65535 || address.isEmpty() || username.isEmpty()) {
            return fail(Failure.Transport("incomplete account endpoint"))
        }
        if (shown.isEmpty() || confirmed.isEmpty() || !isOpensshSha256Fingerprint(shown)) {
            return fail(Failure.HostKeyPinRequired())
        }
        if (confirmed != shown) {
            return fail(Failure.ProtocolError("The SSH fingerprint was not confirmed. Nothing was saved."))
        }
        val generation = installGeneration.load()
        accountCheckOpener.store(openCheckUrl)
        accountDialTimeoutMs.store(timeout)
        val previous =
            store.current().hosts.firstOrNull { it.hostId == tailnetAccountHostId(shown, username) }
        val profile = tailnetAccountProfile(observed, nowEpochMs(), previous)
        return connectInstalled(profile, generation = generation)
    }

    /**
     * Drop an accept or redeem that has not returned yet.
     * A row already committed is left alone. The in-flight install restores
     * the previous row, or removes the new one, before it returns.
     */
    @OptIn(ExperimentalAtomicApi::class)
    public fun cancelInFlightInstall() {
        installGeneration.fetchAndAdd(1)
    }

    /**
     * Remember how to open a Tailscale check URL. [open] must return immediately.
     * Account reconnect dials only after this is set; a missing opener does not dial.
     */
    @OptIn(ExperimentalAtomicApi::class)
    public fun setAccountCheckUrlOpener(opener: CheckUrlOpener) {
        accountCheckOpener.store(opener)
    }

    /** New device key for a `luvia3:` invite. The phone does not choose a role. */
    public fun beginInvite(deviceName: String): Outcome<InviteDraft> {
        val name = deviceName.trim()
        if (name.isEmpty()) {
            return fail(Failure.ProtocolError("Enter a device name."))
        }
        return when (val generated = DeviceKeys.generate()) {
            is Outcome.Err -> fail(generated.failure)
            is Outcome.Ok ->
                ok(
                    InviteDraft(
                        deviceName = name,
                        authorizedKeysLine = generated.value.identity.authorizedKeys,
                        deviceKeyFingerprint = generated.value.identity.fingerprint,
                        privateKeyOpenssh = generated.value.privateKeyOpenssh,
                    ),
                )
        }
    }

    /**
     * Redeem a `luvia3:` invite. Role and host pins come only from the
     * returned `luvia2:` profile. Decline, expiry, and a mismatched device
     * key write nothing.
     */
    @OptIn(ExperimentalAtomicApi::class)
    public suspend fun redeemDeviceInvite(
        draft: InviteDraft,
        uri: String,
        timeoutMs: Int = inviteRedeemTimeoutMaxMs(),
    ): Outcome<HostProfile> {
        val timeout =
            when (val bounded = boundedProductTimeout(timeoutMs, inviteRedeemTimeoutMaxMs())) {
                is Outcome.Err -> return fail(bounded.failure)
                is Outcome.Ok -> bounded.value
            }
        val generation = installGeneration.load()
        val grant =
            when (val redeemed = redeemInviteCall(uri.trim(), draft.deviceName, draft.authorizedKeysLine, timeout)) {
                is Outcome.Err -> return fail(redeemed.failure)
                is Outcome.Ok -> redeemed.value
            }
        if (grant.code.hostKeys.isEmpty()) {
            return fail(Failure.ProtocolError("pairing code has no host key fingerprints"))
        }
        if (grant.code.deviceKey != draft.deviceKeyFingerprint) {
            return fail(Failure.ProtocolError("pairing code is for a different device key"))
        }
        val profile =
            when (val built = deviceProfile(grant.code, emptyList(), null, null)) {
                is Outcome.Err -> return fail(built.failure)
                is Outcome.Ok -> built.value
            }
        return connectInstalled(profile, draft.privateKeyOpenssh, generation)
    }

    public suspend fun unpair(hostId: String) {
        val deviceId = store.current().hosts.firstOrNull { it.hostId == hostId }?.id ?: hostId
        disconnect(hostId)
        vault.delete(deviceId)
        store.remove(hostId)
    }

    @OptIn(ExperimentalAtomicApi::class)
    public fun connect(hostId: String) {
        accountDialTimeoutMs.store(accountConnectTimeoutMaxMs())
        val profile = catalogHosts.firstOrNull { it.hostId == hostId }
        connectDevice(hostId, profile?.id ?: hostId)
    }

    /**
     * Starts one connect job for [hostKey]. A job already running for that computer is cancelled.
     * [deviceId] selects the vault credential; it is not the map key.
     */
    private fun connectDevice(hostKey: String, deviceId: String) {
        val profile = catalogHosts.firstOrNull { it.hostId == hostKey }
        if (profile?.access == HostAccess.TailnetAccount) {
            startConnectLoop(hostKey)
            return
        }
        val missingKey =
            Failure.ProtocolError(
                "Device key for this host is gone. Re-pair the host to restore access.",
            )
        if (vault.credential(deviceId) == null) {
            val failed = HostLink.Failed(missingKey)
            finishConnectWatch(hostKey, beginConnectWatch(hostKey), fail(missingKey))
            links[hostKey] = failed
            val current = hostsState.value
            if (current.any { it.profile.hostId == hostKey }) {
                hostsState.value =
                    current.map { runtime ->
                        if (runtime.profile.hostId == hostKey) {
                            runtime.copy(link = failed, freshness = ConnectionFreshness.Offline)
                        } else {
                            runtime
                        }
                    }
            } else {
                mgrScope.launch { setLink(hostKey, failed) }
            }
            return
        }
        startConnectLoop(hostKey)
    }

    private fun startConnectLoop(hostKey: String) {
        val generation = beginConnectWatch(hostKey)
        mgrScope.launch {
            mutex.withLock {
                connectJobs.remove(hostKey)?.cancel()
                connectJobs[hostKey] = mgrScope.launch { connectLoop(hostKey, generation) }
            }
        }
    }

    /** Cancels the computer's connect job and waits until that coroutine has left. */
    private suspend fun retireConnect(hostKey: String) {
        withContext(NonCancellable) {
            flushTopology(hostKey)
            val running = mutex.withLock { connectJobs.remove(hostKey) }
            running?.cancel()
            running?.join()
            val removed =
                mutex.withLock {
                    links.remove(hostKey)
                    live.remove(hostKey)
                }
            removed?.close()
        }
    }

    /**
     * Waits until the connect started by [connect] finishes its first attempt, or [timeoutMs] elapses.
     * A retryable SSH failure still unblocks the caller; the connect loop may keep retrying.
     */
    public suspend fun awaitCurrentConnect(
        hostId: String,
        timeoutMs: Long = 45_000,
    ): Outcome<Unit> {
        val generation = connectWatches.value[hostId]?.generation
        if (generation == null) {
            return if (currentLink(hostId) is HostLink.Online) {
                ok(Unit)
            } else {
                fail(Failure.Transport("connect timeout"))
            }
        }
        val settled =
            withTimeoutOrNull(timeoutMs) {
                connectWatches.first { watches ->
                    val watch = watches[hostId]
                    watch != null && watch.generation == generation && watch.result != null
                }
            }
        val watch = connectWatches.value[hostId]
        val attempt = if (watch != null && watch.generation == generation) watch.result else null
        if (attempt is Outcome.Ok) return ok(Unit)
        if (attempt is Outcome.Err) return fail(attempt.failure)
        if (currentLink(hostId) is HostLink.Online) return ok(Unit)
        if (settled == null) return fail(Failure.Transport("connect timeout"))
        return fail(Failure.Transport("connect timeout"))
    }

    public fun disconnect(hostId: String) {
        mgrScope.launch {
            withContext(NonCancellable) {
                flushTopology(hostId)
                val removed =
                    mutex.withLock {
                        connectJobs.remove(hostId)?.cancel()
                        val host = live.remove(hostId)
                        links[hostId] = HostLink.Idle
                        host
                    }
                removed?.close()
            }
            runCatching {
                store.updateStatus(hostId, HostStatus.Stale, nowEpochMs())
            }
            mutex.withLock {
                publishLocked(catalogHosts)
            }
        }
    }

    public suspend fun refresh(hostId: String): Outcome<Unit> {
        val session =
            mutex.withLock { live[hostId]?.session } ?: return fail(Failure.Closed())
        return pullSessionState(hostId, session)
    }

    public suspend fun openTerminal(hostId: String, identity: TerminalIdentity): Outcome<TerminalControl> {
        val session =
            mutex.withLock { live[hostId]?.session } ?: return fail(Failure.Closed())
        return session.openControl(identity)
    }

    public fun observeTerminal(hostId: String, identity: TerminalIdentity): Flow<TerminalUpdate> {
        val session = live[hostId]?.session ?: return emptyFlow()
        return session.observe(identity)
    }

    /**
     * The live UHP session for a connected Host, or null when not connected.
     * UI layers use it for the structured surface (agents, review, tasks, mission);
     * gate features with [LuviaSession.supports] rather than Host versions.
     */
    public fun session(hostId: String): LuviaSession? = live[hostId]?.session


    private fun beginConnectWatch(hostId: String): Long {
        val generation = (connectWatches.value[hostId]?.generation ?: 0L) + 1L
        connectWatches.value = connectWatches.value + (hostId to ConnectWatch(generation, null))
        return generation
    }

    private fun finishConnectWatch(hostId: String, generation: Long, result: Outcome<Unit>) {
        val current = connectWatches.value[hostId] ?: return
        if (current.generation != generation) return
        connectWatches.value = connectWatches.value + (hostId to current.copy(result = result))
    }

    private fun currentLink(hostId: String): HostLink? =
        hostsState.value.firstOrNull { it.profile.hostId == hostId }?.link

    public fun close() {
        job.cancel()
        cleanupScope.launch(start = CoroutineStart.UNDISPATCHED) {
            withContext(NonCancellable) {
                val (jobs, closing, pendingTopology) =
                    mutex.withLock {
                        val runningJobs = connectJobs.values + topologyJobs.values
                        connectJobs.clear()
                        topologyJobs.clear()
                        val hosts = live.values.toList()
                        val pending =
                            live.mapNotNull { (hostId, host) ->
                                host.cachedTopology()?.let { hostId to it }
                            }
                        live.clear()
                        links.clear()
                        Triple(runningJobs, hosts, pending)
                    }
                jobs.forEach { it.cancel() }
                for ((hostId, topology) in pendingTopology) {
                    runCatching { store.rememberTopology(hostId, topology) }
                }
                closing.forEach { it.close() }
            }
        }
    }

    private suspend fun connectLoop(hostId: String, generation: Long) {
        var attempt = 0
        while (job.isActive) {
            setLink(hostId, HostLink.Connecting)
            val outcome = connectOnce(hostId)
            finishConnectWatch(
                hostId,
                generation,
                when (outcome) {
                    is Outcome.Ok -> ok(Unit)
                    is Outcome.Err -> fail(outcome.failure)
                },
            )
            when (outcome) {
                is Outcome.Ok -> {
                    attempt = 0
                    val session = outcome.value
                    val seed = mutex.withLock { live[hostId]?.snapshot }
                    val collectJob =
                        mgrScope.launch {
                            session
                                .liveUpdates(
                                    afterSequence = seed?.eventSequence,
                                    serverGeneration = seed?.serverGeneration,
                                ).collect { update ->
                                    handleLiveUpdate(hostId, session, update)
                                }
                        }
                    try {
                        collectJob.join()
                    } finally {
                        collectJob.cancel()
                    }
                    if (!job.isActive) return
                    val last = mutex.withLock { live[hostId]?.lastFailure }
                    if (last != null && !isRetryable(last)) {
                        setLink(hostId, HostLink.Failed(last))
                        return
                    }
                }
                is Outcome.Err -> {
                    if (!isRetryable(outcome.failure)) {
                        setLink(hostId, HostLink.Failed(outcome.failure))
                        runCatching {
                            store.updateStatus(hostId, HostStatus.Unreachable, nowEpochMs())
                        }
                        return
                    }
                    attempt += 1
                    setLink(hostId, HostLink.Connecting)
                    delay(backoffMs(attempt))
                }
            }
        }
    }

    private suspend fun connectOnce(hostId: String): Outcome<LuviaSession> {
        val profile =
            store.current().hosts.firstOrNull { it.hostId == hostId }
                ?: return fail(Failure.NotFound("host not found"))
        val attempted =
            if (profile.access == HostAccess.TailnetAccount) {
                openTailnetAccount(profile)
            } else {
                val credential =
                    vault.credential(profile.id)
                        ?: return fail(
                            Failure.ProtocolError(
                                "Device key for this host is gone. Re-pair the host to restore access.",
                            ),
                        )
                openProfile(profile, credential)
            }
        val connected =
            when (val result = attempted.outcome) {
                is Outcome.Err -> return fail(result.failure)
                is Outcome.Ok -> result.value
            }
        var handedOff = false
        try {
            store.setLastConnectedAddress(hostId, connected.address)
            val cachedSessionName = profile.topology?.sessionName?.takeIf { it.isNotEmpty() }
            var chosen: DiscoveredSession? = null
            var session: LuviaSession? = null
            var sessionName = cachedSessionName
            if (cachedSessionName != null) {
                when (val result = connected.host.client.open(cachedSessionName)) {
                    is Outcome.Ok -> session = result.value
                    is Outcome.Err -> {
                        if (!isUnknownSession(result.failure)) {
                            return fail(result.failure)
                        }
                    }
                }
            }
            if (session == null) {
                val discovered =
                    when (val result = connected.host.client.discover()) {
                        is Outcome.Err -> return fail(result.failure)
                        is Outcome.Ok -> result.value
                    }
                chosen =
                    discovered.firstOrNull { it.isDefault && it.running }
                        ?: discovered.firstOrNull { it.running }
                        ?: discovered.firstOrNull { it.isDefault }
                        ?: discovered.firstOrNull()
                sessionName = chosen?.name ?: "default"
                session =
                    when (val result = connected.host.client.open(sessionName)) {
                        is Outcome.Err -> return fail(result.failure)
                        is Outcome.Ok -> result.value
                    }
            }
            val opened = session
            val openedName = sessionName ?: "default"
            val backend =
                opened.backend.takeIf { it == "herdr" } ?: chosen?.backend ?: "luvus"
            val nextHost =
                LiveHost(
                    connection = connected,
                    session = opened,
                    address = connected.address,
                    sessionName = openedName,
                    backend = backend,
                )
            val replaced =
                mutex.withLock {
                    if (!job.isActive) {
                        null
                    } else {
                        val old = live.put(hostId, nextHost)
                        handedOff = true
                        old
                    }
                }
            if (!handedOff) {
                return fail(Failure.Closed())
            }
            replaced?.close()
            val pulled = pullSessionState(hostId, opened)
            if (pulled is Outcome.Err) {
                val removed = mutex.withLock { if (live[hostId] === nextHost) live.remove(hostId) else null }
                removed?.close()
                return fail(pulled.failure)
            }

            syncPushAfterConnect(opened)

            applyAnnouncedAccountRole(hostId, opened.announcedRole())
            store.updateStatus(hostId, HostStatus.Reachable, nowEpochMs())
            setLink(hostId, HostLink.Online(connected.address, openedName))
            return ok(opened)
        } finally {
            if (!handedOff) {
                withContext(NonCancellable) {
                    connected.host.close()
                }
            }
        }
    }

    /**
     * Personal login starts as Observer. The bridge ready frame is the Unix
     * account role (`account-role`, or the host default). A missing role does
     * not become Controller. Device grants keep the role from their profile.
     */
    private suspend fun applyAnnouncedAccountRole(hostId: String, role: HostRole?) {
        if (role == null) return
        val current = store.current().hosts.firstOrNull { it.hostId == hostId } ?: return
        if (current.access != HostAccess.TailnetAccount || current.role == role) return
        val updated = current.copy(role = role, lastUpdatedEpochMs = nowEpochMs())
        store.upsert(updated)
        mutex.withLock {
            catalogHosts = catalogHosts.map { if (it.hostId == hostId) updated else it }
            publishLocked(catalogHosts)
        }
    }

    private suspend fun pullSessionState(hostId: String, session: LuviaSession): Outcome<Unit> =
        coroutineScope {
            val snapshotDeferred = async { session.snapshot() }
            val tasksDeferred = async { listedTasks(session) }
            val agentsDeferred = async { listedAgents(session) }
            val snapshot =
                when (val result = snapshotDeferred.await()) {
                    is Outcome.Err -> return@coroutineScope fail(result.failure)
                    is Outcome.Ok -> result.value
                }
            val (listed, supported) = agentsDeferred.await()
            applySnapshotFence(
                hostId,
                snapshot,
                listedAgents = if (supported) listed else snapshot.agents,
                agentListAuthoritative = supported,
                listedTasks = tasksDeferred.await(),
            )
            ok(Unit)
        }

    /**
     * `session.snapshot` pane rows omit `agent.list` metadata. The list is the
     * roster; a transient list failure must not replace it, or the cached
     * topology, with those thinner rows. The snapshot's generation and event
     * sequence are still captured as the subscribe fence when they are not older.
     */
    private suspend fun applySnapshotFence(
        hostId: String,
        snapshot: SessionSnapshot,
        listedAgents: List<AgentSummary>?,
        agentListAuthoritative: Boolean,
        listedTasks: List<TaskSummary>?,
    ) {
        val resolved =
            mutex.withLock {
                val host = live[hostId]
                if (host != null && !acceptsFence(host.snapshot, snapshot)) {
                    return@withLock null
                }
                val cached =
                    catalogHosts.firstOrNull { it.hostId == hostId }?.topology
                val agents: List<AgentSummary>
                val agentsFromList: Boolean
                when {
                    listedAgents != null && agentListAuthoritative -> {
                        agents = listedAgents
                        agentsFromList = true
                    }
                    listedAgents != null -> {
                        agents = listedAgents
                        agentsFromList = false
                    }
                    host != null && host.agentsFromList -> {
                        agents = host.agents
                        agentsFromList = true
                    }
                    cached != null && cached.agents.isNotEmpty() -> {
                        agents = cached.agents
                        agentsFromList = true
                    }
                    host != null && host.agents.isNotEmpty() -> {
                        agents = host.agents
                        agentsFromList = false
                    }
                    else -> {
                        agents = snapshot.agents
                        agentsFromList = false
                    }
                }
                val tasks: List<TaskSummary>
                val tasksFromList: Boolean
                when {
                    listedTasks != null -> {
                        tasks = listedTasks
                        tasksFromList = true
                    }
                    host != null && host.tasksFromList -> {
                        tasks = host.tasks
                        tasksFromList = true
                    }
                    cached != null && cached.tasks.isNotEmpty() -> {
                        tasks = cached.tasks
                        tasksFromList = true
                    }
                    host != null && host.tasks.isNotEmpty() -> {
                        tasks = host.tasks
                        tasksFromList = false
                    }
                    else -> {
                        tasks = emptyList()
                        tasksFromList = false
                    }
                }
                if (host != null) {
                    host.snapshot = snapshot.copy(agents = agents)
                    host.agents = agents
                    host.tasks = tasks
                    host.agentsFromList = agentsFromList
                    host.tasksFromList = tasksFromList
                }
                PulledRoster(agents, tasks)
            } ?: return
        store.rememberTopology(
            hostId,
            CachedTopology(
                sessionName = snapshot.sessionName,
                serverGeneration = snapshot.serverGeneration,
                eventSequence = snapshot.eventSequence,
                workspaces = snapshot.workspaces,
                agents = resolved.agents,
                tasks = resolved.tasks,
                capturedAtEpochMs = nowEpochMs(),
            ),
        )
        mutex.withLock { publishLocked(catalogHosts) }
    }

    private suspend fun listedAgents(session: LuviaSession): Pair<List<AgentSummary>?, Boolean> {
        if (!session.supports(UhpMethods.AGENT_LIST)) return null to false
        return when (val result = session.listAgents()) {
            is Outcome.Ok -> result.value to true
            is Outcome.Err -> null to true
        }
    }

    private suspend fun listedTasks(session: LuviaSession): List<TaskSummary>? =
        when (val result = session.listTasks()) {
            is Outcome.Ok -> result.value
            is Outcome.Err -> null
        }

    private fun acceptsFence(current: SessionSnapshot?, incoming: SessionSnapshot): Boolean {
        if (current == null) return true
        val currentGeneration = current.serverGeneration
        val incomingGeneration = incoming.serverGeneration
        if (currentGeneration.isNotEmpty() &&
            incomingGeneration.isNotEmpty() &&
            currentGeneration != incomingGeneration
        ) {
            return true
        }
        return incoming.eventSequence >= current.eventSequence
    }

    private suspend fun handleLiveUpdate(
        hostId: String,
        session: LuviaSession,
        update: tech.asahiart.luvia.internal.LiveUpdate,
    ) {
        when (update) {
            is tech.asahiart.luvia.internal.LiveUpdate.Snapshot -> {
                coroutineScope {
                    val agentsDeferred = async { listedAgents(session) }
                    val tasksDeferred = async { listedTasks(session) }
                    val (listed, supported) = agentsDeferred.await()
                    applySnapshotFence(
                        hostId,
                        update.snapshot,
                        listedAgents = if (supported) listed else update.snapshot.agents,
                        agentListAuthoritative = supported,
                        listedTasks = tasksDeferred.await(),
                    )
                }
            }
            is tech.asahiart.luvia.internal.LiveUpdate.Event -> {
                applyBusEvent(hostId, session, update.bus)
            }
            is tech.asahiart.luvia.internal.LiveUpdate.Resyncing -> {
                pullSessionState(hostId, session)
            }
            is tech.asahiart.luvia.internal.LiveUpdate.Failed -> {
                mutex.withLock { live[hostId]?.lastFailure = update.failure }
                if (!isRetryable(update.failure)) {
                    setLink(hostId, HostLink.Failed(update.failure))
                }
            }
        }
    }

    private suspend fun applyBusEvent(hostId: String, session: LuviaSession, event: BusEvent) {
        val current = mutex.withLock { live[hostId] } ?: return
        val projection =
            tech.asahiart.luvia.internal.projectBusEvent(
                event = event,
                snapshot = current.snapshot,
                agents = current.agents,
                tasks = current.tasks,
            )
        when (event) {
            is BusEvent.Ignored -> return
            is BusEvent.ResyncRequired -> {
                pullSessionState(hostId, session)
                return
            }
            is BusEvent.AutomationChanged -> {
                busEventsFlow.tryEmit(hostId to event)
                return
            }
            is BusEvent.AgentStatusChanged,
            is BusEvent.TaskPayload,
            is BusEvent.PaneChanged,
            is BusEvent.PaneRenamed,
            is BusEvent.AgentHook,
            is BusEvent.LeaseChanged,
            is BusEvent.WorkspaceChanged,
            is BusEvent.TerminalChanged,
            -> Unit
        }
        if (projection.resync || projection.pullSession) {
            pullSessionState(hostId, session)
            return
        }

        var tasks = projection.tasks
        if (projection.relistTasks) {
            tasks =
                when (val result = session.listTasks()) {
                    is Outcome.Ok -> result.value
                    is Outcome.Err -> return
                }
        }
        mutex.withLock {
            live[hostId]?.snapshot = projection.snapshot
            live[hostId]?.agents = projection.agents
            live[hostId]?.tasks = tasks
            publishLocked(catalogHosts)
        }
        if (projection.terminalOnly) return
        scheduleTopologyRemember(hostId)
    }

    private suspend fun scheduleTopologyRemember(hostId: String) {
        val next =
            mgrScope.launch {
                delay(TOPOLOGY_REMEMBER_DELAY_MS)
                rememberLiveTopology(hostId)
            }
        val previous =
            mutex.withLock {
                val old = topologyJobs.put(hostId, next)
                old
            }
        previous?.cancel()
    }

    private suspend fun flushTopology(hostId: String) {
        val pending = mutex.withLock { topologyJobs.remove(hostId) }
        pending?.cancel()
        rememberLiveTopology(hostId)
    }

    private suspend fun rememberLiveTopology(hostId: String) {
        val snap = mutex.withLock { live[hostId]?.snapshot } ?: return
        val agents = mutex.withLock { live[hostId]?.agents } ?: snap.agents
        val tasks = mutex.withLock { live[hostId]?.tasks } ?: emptyList()
        store.rememberTopology(
            hostId,
            CachedTopology(
                sessionName = snap.sessionName,
                serverGeneration = snap.serverGeneration,
                eventSequence = snap.eventSequence,
                workspaces = snap.workspaces,
                agents = agents,
                tasks = tasks,
                capturedAtEpochMs = nowEpochMs(),
            ),
        )
        mutex.withLock { publishLocked(catalogHosts) }
    }

    private suspend fun setLink(hostId: String, link: HostLink) {
        mutex.withLock {
            links[hostId] = link
            live[hostId]?.forcedLink = link
            publishLocked(catalogHosts)
        }
    }

    private fun publishLocked(profiles: List<HostProfile>) {
        hostsState.value =
            profiles.map { profile ->
                val session = live[profile.hostId]
                val topology = profile.topology
                // session.snapshot omits agents on 0.13.4; the agent.list result kept
                // in LiveHost.agents is the authoritative list for the runtime.
                val snapshot =
                    session?.snapshot?.let { snap ->
                        if (session.agents.isNotEmpty()) snap.copy(agents = session.agents) else snap
                    } ?: topology?.toSnapshot()
                val tasks = session?.tasks ?: topology?.tasks ?: emptyList()
                val link = links[profile.hostId]
                    ?: session?.forcedLink
                    ?: if (session != null) {
                        HostLink.Online(session.address, session.sessionName)
                    } else {
                        HostLink.Idle
                    }
                val freshness =
                    when (link) {
                        is HostLink.Online -> ConnectionFreshness.Live
                        is HostLink.Connecting ->
                            if (topology != null) ConnectionFreshness.Stale else ConnectionFreshness.Offline
                        is HostLink.Failed -> ConnectionFreshness.Offline
                        is HostLink.Idle ->
                            if (topology != null) ConnectionFreshness.Stale else ConnectionFreshness.Offline
                    }
                HostRuntime(
                    profile = profile,
                    link = link,
                    snapshot = snapshot,
                    tasks = tasks,
                    freshness = freshness,
                    backend = session?.backend ?: "luvus",
                )

            }
    }

    private class LiveHost(
        val connection: HostConnection,
        val session: LuviaSession,
        val address: String,
        val sessionName: String?,
        val backend: String = "luvus",
    ) {

        var snapshot: SessionSnapshot? = null
        var tasks: List<TaskSummary> = emptyList()
        var agents: List<AgentSummary> = emptyList()
        var agentsFromList: Boolean = false
        var tasksFromList: Boolean = false
        var forcedLink: HostLink? = null
        var lastFailure: Failure? = null

        @OptIn(ExperimentalAtomicApi::class)
        private val shutDown = AtomicBoolean(false)

        fun cachedTopology(): CachedTopology? {
            val snap = snapshot ?: return null
            return CachedTopology(
                sessionName = snap.sessionName,
                serverGeneration = snap.serverGeneration,
                eventSequence = snap.eventSequence,
                workspaces = snap.workspaces,
                agents = agents.ifEmpty { snap.agents },
                tasks = tasks,
                capturedAtEpochMs = nowEpochMs(),
            )
        }

        @OptIn(ExperimentalAtomicApi::class)
        suspend fun close() {
            if (shutDown.exchange(true)) return
            session.close()
            withContext(NonCancellable) {
                connection.host.close()
            }
        }
    }

    private suspend fun pushToLiveHosts(registration: PushRegistration) {
        val sessions = mutex.withLock { live.values.map { it.session } }
        for (session in sessions) {
            if (!session.supports(UhpMethods.PUSH_REGISTER)) continue
            when (session.registerPush(registration)) {
                is Outcome.Ok -> Unit
                is Outcome.Err -> Unit
            }
        }
    }

    private suspend fun unregisterLiveHosts() {
        val sessions = mutex.withLock { live.values.map { it.session } }
        for (session in sessions) {
            if (!session.supports(UhpMethods.PUSH_UNREGISTER)) continue
            when (session.unregisterPush()) {
                is Outcome.Ok -> Unit
                is Outcome.Err -> Unit
            }
        }
    }

    private suspend fun setPushEnabledOn(hostId: String, enabled: Boolean) {
        val session = mutex.withLock { live[hostId]?.session } ?: return
        if (enabled) {
            val registration = pushRegistrationState.value ?: return
            if (!session.supports(UhpMethods.PUSH_REGISTER)) return
            session.registerPush(registration)
        } else if (session.supports(UhpMethods.PUSH_UNREGISTER)) {
            session.unregisterPush()
        }
    }

    private suspend fun syncPushAfterConnect(session: LuviaSession) {
        if (!pushEnabled) return
        val registration = pushRegistrationState.value ?: return
        if (!session.supports(UhpMethods.PUSH_REGISTER)) return
        when (session.registerPush(registration)) {
            is Outcome.Ok -> Unit
            is Outcome.Err -> Unit
        }
    }

}

private data class PulledRoster(
    val agents: List<AgentSummary>,
    val tasks: List<TaskSummary>,
)

private data class Reachability(
    val addresses: List<String>,
    val port: Int,
    val user: String,
)

private fun parseReachability(
    addresses: List<String>,
    port: Int?,
    user: String?,
    fallbackAddresses: List<String>,
    fallbackPort: Int,
    fallbackUser: String,
): Outcome<Reachability> {
    val resolvedAddresses =
        addresses
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .distinct()
            .ifEmpty {
                fallbackAddresses.map { it.trim() }.filter { it.isNotEmpty() }
            }
    val resolvedPort = port ?: fallbackPort
    val resolvedUser = user?.trim()?.takeIf { it.isNotEmpty() } ?: fallbackUser.trim()
    if (resolvedAddresses.isEmpty()) {
        return fail(Failure.Transport("Enter a host address."))
    }
    if (resolvedPort !in 1..65535) {
        return fail(Failure.Transport("SSH port must be between 1 and 65535."))
    }
    if (resolvedUser.isEmpty()) {
        return fail(Failure.Transport("Enter a username."))
    }
    return ok(Reachability(resolvedAddresses, resolvedPort, resolvedUser))
}


private fun CachedTopology.toSnapshot(): SessionSnapshot =
    SessionSnapshot(
        sessionName = sessionName ?: "",
        serverGeneration = serverGeneration ?: "",
        eventSequence = eventSequence,
        workspaces = workspaces,
        panes = emptyList(),
        agents = agents,
    )

private data class ConnectWatch(
    val generation: Long,
    val result: Outcome<Unit>? = null,
)

private fun isRetryable(failure: Failure): Boolean {
    return when (failure) {
        is Failure.Forbidden -> false
        is Failure.NotFound -> false
        is Failure.HostKeyMismatch -> false
        is Failure.HostKeyPinRequired -> false
        is Failure.ProveRejected -> false
        is Failure.AuthRejected -> false
        is Failure.AccountRejected -> false
        is Failure.InvalidInvite -> false
        is Failure.InviteFailed -> false
        is Failure.ProtocolError ->
            !failure.reason.contains("Re-pair") &&
                !failure.reason.contains("check URL opener")
        is Failure.Transport -> !failure.reason.contains("host key mismatch")
        else -> true
    }
}

private fun isUnknownSession(failure: Failure): Boolean =
    when (failure) {
        is Failure.ProtocolError -> failure.reason.contains("unknown_session")
        is Failure.Remote -> failure.code == "unknown_session"
        is Failure.Bridge -> failure.reason.contains("unknown_session")
        else -> false
    }


private fun backoffMs(attempt: Int): Long {
    val shift = attempt.coerceAtMost(6)
    val exp = (500L shl shift).coerceAtMost(30_000L)
    val jitter = kotlin.random.Random.nextLong(0, (exp / 4) + 1)
    return exp + jitter
}

@OptIn(ExperimentalTime::class)
private const val TOPOLOGY_REMEMBER_DELAY_MS: Long = 1_000L

private fun nowEpochMs(): Long = Clock.System.now().toEpochMilliseconds()
