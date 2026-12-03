package tech.asahiart.luvia

import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import okio.ByteString.Companion.encodeUtf8
import okio.FileSystem
import tech.asahiart.luvia.internal.Methods
import tech.asahiart.luvia.internal.NdjsonFramer
import tech.asahiart.luvia.internal.compactJson
import tech.asahiart.luvia.internal.decodeUhpRequest
import tech.asahiart.luvia.internal.parseObject
import tech.asahiart.luvia.support.ScriptedFactory

@OptIn(ExperimentalCoroutinesApi::class)
class AccountInviteTest {
    @Test
    fun tailnetIdentityAndLoginUrlAreStable() {
        val pin = PIN
        assertEquals("0648803f3718811310df440d7d8f8c2b", tailnetAccountHostId(pin, "misaka"))
        assertEquals(tailnetAccountHostId(pin, "misaka"), tailnetAccountHostId(" $pin ", " misaka "))
        assertFalse(tailnetAccountHostId(pin, "misaka") == tailnetAccountHostId(pin, "other"))
        assertFalse(tailnetAccountHostId(pin, "misaka") == tailnetAccountHostId(OTHER, "misaka"))
        assertEquals(32, tailnetAccountHostId(pin, "misaka").length)

        assertTrue(isTailscaleLoginUrl("https://login.tailscale.com/a/123"))
        assertTrue(isTailscaleLoginUrl("https://login.tailscale.com"))
        assertFalse(isTailscaleLoginUrl("https://login.tailscale.com.evil"))
        assertFalse(isTailscaleLoginUrl("http://login.tailscale.com/a"))
        assertFalse(isTailscaleLoginUrl("https://user:secret@login.tailscale.com/a"))
        assertFalse(isTailscaleLoginUrl("https://evil.example/?next=https://login.tailscale.com/"))
        assertFalse(isTailscaleLoginUrl("https://login.tailscale.com/a/1 "))
        assertFalse(isTailscaleLoginUrl(""))
    }

    @Test
    fun accountDialPrefersLastGoodThenNameThenHint() {
        val profile =
            accountProfile().copy(
                lastGood = "100.89.1.2",
                tailnetFqdn = "studio.ts.net",
                hints = listOf("studio.ts.net"),
            )
        assertEquals("100.89.1.2", profile.accountDialAddress())
        assertEquals("studio.ts.net", profile.copy(lastGood = null).accountDialAddress())
        assertEquals("10.0.0.8", profile.copy(lastGood = " ", tailnetFqdn = null, hints = listOf("10.0.0.8")).accountDialAddress())
        assertEquals(null, accountProfile().copy(hostKeys = emptySet()).accountPin())
        assertEquals(null, accountProfile().copy(hostKeys = setOf(PIN, OTHER)).accountPin())
        assertEquals(PIN, accountProfile().accountPin())
    }

    @Test
    fun observeDoesNotPersistAndConfirmRejectsADifferentFingerprint() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-observe-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val manager = HostManager(store, MemoryAccountVault(), backgroundScope)
        manager.observeAccountCall = { address, port, timeout ->
            assertEquals("studio.ts.net", address)
            assertEquals(22, port)
            assertEquals(10_000, timeout)
            ok(PIN)
        }
        var dials = 0
        manager.openAccount = { _, _, _ ->
            dials += 1
            ProfileConnectResult(fail(Failure.Transport("should not dial")))
        }
        val observed = manager.observeTailnetAccount(" misaka@studio.ts.net ", 22, "", 10_000)
        val host = assertIs<Outcome.Ok<ObservedAccountHost>>(observed).value
        assertEquals(PIN, host.fingerprint)
        assertTrue(store.current().hosts.isEmpty())
        val blank = manager.observeTailnetAccount("studio.ts.net", 22, " ", 10_000)
        assertIs<Failure.Transport>(assertIs<Outcome.Err<ObservedAccountHost>>(blank).failure)
        val mismatch =
            manager.confirmTailnetAccount(
                host,
                OTHER,
                CheckUrlOpener {},
                30_000,
            )
        val denied = assertIs<Failure.ProtocolError>(assertIs<Outcome.Err<HostProfile>>(mismatch).failure)
        assertTrue(denied.reason.contains("not confirmed"))
        assertFalse(denied.reason.contains(PIN))
        assertEquals(0, dials)
        assertTrue(store.current().hosts.isEmpty())
        if (FileSystem.SYSTEM.exists(path)) {
            val bytes = FileSystem.SYSTEM.read(path) { readUtf8() }
            assertFalse(bytes.contains("BEGIN OPENSSH"))
            assertFalse(bytes.contains(PIN))
        }
        manager.close()
    }

    @Test
    fun confirmFailureWritesNothingAndReconnectUsesTheStoredPin() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-pin-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val manager = HostManager(store, MemoryAccountVault(), backgroundScope)
        var dials = 0
        var seenTimeout = 0
        var seenPin: String? = null
        var opened = ""
        manager.openAccount = { profile, opener, timeout ->
            dials += 1
            seenTimeout = timeout
            seenPin = profile.accountPin()
            opener.open("https://login.tailscale.com/a/1")
            ProfileConnectResult(fail(Failure.AccountRejected("invalid_prelude", "no")))
        }
        val observed = ObservedAccountHost("studio.ts.net", 22, "misaka", PIN)
        val failed =
            manager.confirmTailnetAccount(observed, " $PIN ", CheckUrlOpener { url ->
                opened = url
            }, 30_000)
        assertIs<Failure.AccountRejected>(assertIs<Outcome.Err<HostProfile>>(failed).failure)
        advanceUntilIdle()
        assertEquals(1, dials)
        assertEquals(30_000, seenTimeout)
        assertEquals(PIN, seenPin)
        assertEquals("https://login.tailscale.com/a/1", opened)
        assertTrue(store.current().hosts.isEmpty(), "failed confirm must not leave a host")
        manager.close()

        val reconnect = HostManager(store, MemoryAccountVault(), backgroundScope)
        var reconnectDials = 0
        reconnect.openAccount = { profile, _, timeout ->
            reconnectDials += 1
            seenTimeout = timeout
            seenPin = profile.accountPin()
            ProfileConnectResult(fail(Failure.HostKeyMismatch(PIN, OTHER)))
        }
        store.upsert(accountProfile())
        advanceUntilIdle()
        reconnect.connect(accountProfile().hostId)
        val blocked = reconnect.awaitCurrentConnect(accountProfile().hostId)
        advanceUntilIdle()
        assertIs<Failure.ProtocolError>(assertIs<Outcome.Err<Unit>>(blocked).failure)
        assertEquals(0, reconnectDials, "reconnect without a check URL opener must not dial")
        assertEquals(setOf(PIN), store.current().hosts.single().hostKeys)

        reconnect.setAccountCheckUrlOpener(CheckUrlOpener {})
        reconnect.connect(accountProfile().hostId)
        val mismatch = reconnect.awaitCurrentConnect(accountProfile().hostId)
        advanceUntilIdle()
        assertIs<Failure.HostKeyMismatch>(assertIs<Outcome.Err<Unit>>(mismatch).failure)
        assertEquals(1, reconnectDials)
        assertEquals(accountConnectTimeoutMaxMs(), seenTimeout)
        assertEquals(PIN, seenPin)
        val stored = store.current().hosts.single()
        assertEquals(setOf(PIN), stored.hostKeys)
        assertEquals("100.64.1.1", stored.lastGood)
        assertEquals(HostAccess.TailnetAccount, stored.access)
        val link = assertIs<HostLink.Failed>(reconnect.hosts.value.single().link)
        assertIs<Failure.HostKeyMismatch>(link.failure)
        reconnect.close()
    }

    @Test
    fun confirmedAccountConnectsWithoutADeviceKeyAndDeviceReconnectStaysOnProve() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-ok-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val vault = MemoryAccountVault()
        var accountDials = 0
        var deviceDials = 0
        val manager =
            HostManager(store, vault, backgroundScope) { _, _ ->
                deviceDials += 1
                ProfileConnectResult(fail(Failure.Transport("device dial")))
            }
        manager.openAccount = { profile, _, timeout ->
            accountDials += 1
            assertEquals(PIN, profile.accountPin())
            assertEquals("luvia-host account", profile.bridgePath)
            assertEquals(30_000, timeout)
            val address = profile.accountDialAddress() ?: "missing"
            val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer) }
            ProfileConnectResult(ok(HostConnection(connectedHostForTest(LuviaClient(factory)), address)))
        }
        val observed = ObservedAccountHost("studio.ts.net", 22, "misaka", PIN)
        val confirmed =
            manager.confirmTailnetAccount(observed, PIN, CheckUrlOpener {}, 30_000)
        val profile = assertIs<Outcome.Ok<HostProfile>>(confirmed).value
        advanceUntilIdle()
        assertEquals(1, accountDials)
        assertEquals(0, deviceDials)
        assertEquals(HostAccess.TailnetAccount, profile.access)
        assertEquals(HostRole.Controller, profile.role)
        assertEquals("0648803f3718811310df440d7d8f8c2b", profile.hostId)
        assertEquals("studio.ts.net", store.current().hosts.single().lastGood)
        assertTrue(vault.deviceIds().isEmpty())
        val bytes = FileSystem.SYSTEM.read(path) { readUtf8() }
        assertFalse(bytes.contains("BEGIN OPENSSH"))
        assertTrue(bytes.contains("TailnetAccount"))

        manager.disconnect(profile.hostId)
        runCurrent()
        accountDials = 0
        manager.openAccount = { current, _, timeout ->
            accountDials += 1
            assertEquals(accountConnectTimeoutMaxMs(), timeout)
            assertEquals(PIN, current.accountPin())
            val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer) }
            ProfileConnectResult(
                ok(HostConnection(connectedHostForTest(LuviaClient(factory)), current.accountDialAddress()!!)),
            )
        }
        manager.connect(profile.hostId)
        assertIs<Outcome.Ok<Unit>>(manager.awaitCurrentConnect(profile.hostId))
        assertEquals(1, accountDials)
        assertEquals(0, deviceDials)

        val device = deviceProfile()
        vault.save(device.id, "device-key")
        store.upsert(device)
        advanceUntilIdle()
        manager.connect(device.hostId)
        assertIs<Outcome.Err<Unit>>(manager.awaitCurrentConnect(device.hostId))
        assertEquals(1, deviceDials)
        assertEquals(1, accountDials)
        manager.close()
    }

    @Test
    fun accountRoleComesFromTheBridgeNotFromAnOptimisticController() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-role-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val manager = HostManager(store, MemoryAccountVault(), backgroundScope)
        manager.openAccount = { profile, _, _ ->
            val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer, "observer") }
            ProfileConnectResult(
                ok(HostConnection(connectedHostForTest(LuviaClient(factory)), profile.accountDialAddress()!!)),
            )
        }
        val observed = ObservedAccountHost("studio.ts.net", 22, "misaka", PIN)
        val confirmed = manager.confirmTailnetAccount(observed, PIN, CheckUrlOpener {}, 30_000)
        val profile = assertIs<Outcome.Ok<HostProfile>>(confirmed).value
        advanceUntilIdle()
        assertEquals(HostRole.Observer, profile.role)
        assertEquals(HostRole.Observer, store.current().hosts.single().role)
        manager.close()

        val missing = HostManager(HostStore(tempPath(), backgroundScope), MemoryAccountVault(), backgroundScope)
        missing.openAccount = { current, _, _ ->
            val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer, null) }
            ProfileConnectResult(
                ok(HostConnection(connectedHostForTest(LuviaClient(factory)), current.accountDialAddress()!!)),
            )
        }
        val quiet = missing.confirmTailnetAccount(observed, PIN, CheckUrlOpener {}, 30_000)
        assertEquals(HostRole.Observer, assertIs<Outcome.Ok<HostProfile>>(quiet).value.role)
        missing.close()
    }

    @Test
    fun leavingDuringConfirmDoesNotKeepTheAccount() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-cancel-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val manager = HostManager(store, MemoryAccountVault(), backgroundScope)
        manager.openAccount = { profile, _, _ ->
            manager.cancelInFlightInstall()
            val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer) }
            ProfileConnectResult(
                ok(HostConnection(connectedHostForTest(LuviaClient(factory)), profile.accountDialAddress()!!)),
            )
        }
        val observed = ObservedAccountHost("studio.ts.net", 22, "misaka", PIN)
        val confirmed = manager.confirmTailnetAccount(observed, PIN, CheckUrlOpener {}, 30_000)
        advanceUntilIdle()
        assertIs<Failure.Closed>(assertIs<Outcome.Err<HostProfile>>(confirmed).failure)
        assertTrue(store.current().hosts.isEmpty())
        manager.close()
    }

    @Test
    fun editedAccountAddressReplacesTheNameReconnectDials() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-addr-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val manager = HostManager(store, MemoryAccountVault(), backgroundScope)
        val original =
            accountProfile().copy(lastGood = null, tailnetFqdn = "studio.ts.net", hints = listOf("studio.ts.net"))
        store.upsert(original)
        advanceUntilIdle()
        val renamed =
            manager.updateConnection(original.hostId, original.name, listOf("other.ts.net"), 22, "misaka")
        val byName = assertIs<Outcome.Ok<HostProfile>>(renamed).value
        assertEquals("other.ts.net", byName.tailnetFqdn)
        assertEquals("other.ts.net", byName.accountDialAddress())
        val moved =
            manager.updateConnection(original.hostId, original.name, listOf("100.64.9.9"), 22, "misaka")
        val byIp = assertIs<Outcome.Ok<HostProfile>>(moved).value
        assertEquals(null, byIp.tailnetFqdn)
        assertEquals("100.64.9.9", byIp.accountDialAddress())
        val device = deviceProfile().copy(tailnetFqdn = "keep.ts.net")
        store.upsert(device)
        advanceUntilIdle()
        val deviceUpdated =
            manager.updateConnection(device.hostId, device.name, listOf("10.1.1.1"), 22, "misaka")
        assertEquals("keep.ts.net", assertIs<Outcome.Ok<HostProfile>>(deviceUpdated).value.tailnetFqdn)
        manager.close()
    }

    @Test
    fun inviteFailureAndMismatchedKeyWriteNothing() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-invite-no-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val vault = MemoryAccountVault()
        val manager = HostManager(store, vault, backgroundScope)
        val draft =
            InviteDraft(
                deviceName = "phone",
                authorizedKeysLine = "ssh-ed25519 AAAA",
                deviceKeyFingerprint = OTHER,
                privateKeyOpenssh = "SECRET-KEY",
            )
        manager.redeemInviteCall = { _, _, _, _ ->
            fail(Failure.InviteFailed("denied"))
        }
        val denied = manager.redeemDeviceInvite(draft, "luvia3:one-time", 30_000)
        assertEquals("denied", assertIs<Failure.InviteFailed>(assertIs<Outcome.Err<HostProfile>>(denied).failure).code)
        assertTrue(store.current().hosts.isEmpty())
        assertTrue(vault.deviceIds().isEmpty())

        val raw = inviteCode(role = "observer", deviceKey = PIN)
        val code = assertIs<Outcome.Ok<PairingCode>>(PairingCodes.decode(raw)).value
        manager.redeemInviteCall = { uri, name, key, timeout ->
            assertEquals("luvia3:one-time", uri)
            assertEquals("phone", name)
            assertEquals("ssh-ed25519 AAAA", key)
            assertEquals(30_000, timeout)
            ok(RedeemedInvite(code, raw, code.deviceId, code.deviceKey))
        }
        val mismatch = manager.redeemDeviceInvite(draft, "luvia3:one-time", 30_000)
        assertIs<Failure.ProtocolError>(assertIs<Outcome.Err<HostProfile>>(mismatch).failure)
        assertTrue(store.current().hosts.isEmpty())
        assertTrue(vault.deviceIds().isEmpty())
        val matchingDraft = InviteDraft(draft.deviceName, draft.authorizedKeysLine, code.deviceKey, "SECRET-KEY")
        manager.redeemInviteCall = { _, _, _, _ ->
            manager.cancelInFlightInstall()
            ok(RedeemedInvite(code, raw, code.deviceId, code.deviceKey))
        }
        val cancelled = manager.redeemDeviceInvite(matchingDraft, "luvia3:one-time")
        assertIs<Failure.Closed>(assertIs<Outcome.Err<HostProfile>>(cancelled).failure)
        assertTrue(store.current().hosts.isEmpty())
        assertTrue(vault.deviceIds().isEmpty())
        val zero = manager.redeemDeviceInvite(draft, "luvia3:one-time", 0)
        assertIs<Failure.Transport>(assertIs<Outcome.Err<HostProfile>>(zero).failure)
        manager.close()
    }

    @Test
    fun redeemedInvitePersistsTheHostRoleAndPinsThenReconnectsTheDeviceGrant() = runTest {
        val path = FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-invite-ok-${Random.nextLong()}.json"
        val store = HostStore(path.toString(), backgroundScope)
        val vault = MemoryAccountVault()
        var deviceDials = 0
        var accountDials = 0
        val raw = inviteCode(role = "observer", deviceKey = OTHER)
        val code = assertIs<Outcome.Ok<PairingCode>>(PairingCodes.decode(raw)).value
        val manager =
            HostManager(store, vault, backgroundScope) { profile, credential ->
                deviceDials += 1
                assertEquals(HostAccess.DeviceGrant, profile.access)
                assertEquals(HostRole.Observer, profile.role)
                assertEquals(setOf(PIN), profile.hostKeys)
                assertEquals("/usr/local/bin/luvia-host", profile.bridgePath)
                val key =
                    when (credential) {
                        is DeviceCredential.SoftwareKey -> credential.privateKeyOpenssh
                    }
                assertEquals("SECRET-KEY", key)
                val factory = ScriptedFactory(backgroundScope) { framer -> scriptedAccountBridge(framer) }
                ProfileConnectResult(ok(HostConnection(connectedHostForTest(LuviaClient(factory)), "10.0.0.8")))
            }
        manager.redeemInviteCall = { _, _, _, _ ->
            ok(RedeemedInvite(code, raw, code.deviceId, code.deviceKey))
        }
        manager.openAccount = { _, _, _ ->
            accountDials += 1
            ProfileConnectResult(fail(Failure.Transport("account dial")))
        }
        val draft =
            InviteDraft(
                deviceName = "phone",
                authorizedKeysLine = "ssh-ed25519 AAAA",
                deviceKeyFingerprint = OTHER,
                privateKeyOpenssh = "SECRET-KEY",
            )
        val redeemed = manager.redeemDeviceInvite(draft, "luvia3:one-time")
        val profile = assertIs<Outcome.Ok<HostProfile>>(redeemed).value
        advanceUntilIdle()
        assertEquals(1, deviceDials)
        assertEquals(0, accountDials)
        assertEquals(HostRole.Observer, profile.role)
        assertEquals(setOf(PIN), store.current().hosts.single().hostKeys)
        assertTrue(vault.deviceIds().contains(profile.id))
        val bytes = FileSystem.SYSTEM.read(path) { readUtf8() }
        assertFalse(bytes.contains("SECRET-KEY"))
        assertFalse(bytes.contains("luvia3:"))
        assertFalse(bytes.contains("BEGIN OPENSSH"))

        manager.disconnect(profile.hostId)
        runCurrent()
        deviceDials = 0
        manager.connect(profile.hostId)
        assertIs<Outcome.Ok<Unit>>(manager.awaitCurrentConnect(profile.hostId))
        assertEquals(1, deviceDials)
        assertEquals(0, accountDials)
        manager.close()
    }

    @Test
    fun beginInviteMakesADeviceKeyAndNoRole() = runTest {
        val manager = HostManager(HostStore(tempPath(), backgroundScope), MemoryAccountVault(), backgroundScope)
        val blank = manager.beginInvite("  ")
        assertIs<Failure.ProtocolError>(assertIs<Outcome.Err<InviteDraft>>(blank).failure)
        val draft = assertIs<Outcome.Ok<InviteDraft>>(manager.beginInvite(" phone ")).value
        assertEquals("phone", draft.deviceName)
        val inspected = assertIs<Outcome.Ok<DevicePublicIdentity>>(DeviceKeys.inspect(draft.privateKeyOpenssh)).value
        assertEquals(draft.deviceKeyFingerprint, inspected.fingerprint)
        assertEquals(draft.authorizedKeysLine, inspected.authorizedKeys)
        assertFalse(draft.authorizedKeysLine.contains("role"))
        manager.close()
    }
}

private const val PIN: String = "SHA256:ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs"
private const val OTHER: String = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"

private fun tempPath(): String =
    (FileSystem.SYSTEM_TEMPORARY_DIRECTORY / "luvia-acct-${Random.nextLong()}.json").toString()

private fun accountProfile(): HostProfile =
    HostProfile(
        id = "0648803f3718811310df440d7d8f8c2b",
        hostId = "0648803f3718811310df440d7d8f8c2b",
        name = "studio.ts.net",
        user = "misaka",
        hostKeys = setOf(PIN),
        bridgePath = "luvia-host account",
        role = HostRole.Controller,
        lastStatus = HostStatus.Unknown,
        lastUpdatedEpochMs = 1,
        topology = null,
        tailnetFqdn = "studio.ts.net",
        hints = listOf("studio.ts.net"),
        port = 22,
        lastGood = "100.64.1.1",
        access = HostAccess.TailnetAccount,
    )

private fun deviceProfile(): HostProfile =
    HostProfile(
        id = "host-1",
        hostId = "ab".repeat(16),
        name = "studio",
        user = "misaka",
        hostKeys = setOf(PIN),
        bridgePath = "/usr/local/bin/luvia-host",
        role = HostRole.Controller,
        lastStatus = HostStatus.Unknown,
        lastUpdatedEpochMs = 1,
        port = 22,
        hints = listOf("10.0.0.2"),
        topology = null,
    )

private fun inviteCode(role: String, deviceKey: String): String {
    val hostId = "cd".repeat(16)
    val deviceId = "ab".repeat(16)
    val body =
        """{"name":"studio","user":"misaka","port":22,"bridge":"/usr/local/bin/luvia-host","hk":["$PIN"],"hints":["10.0.0.8"],"host_id":"$hostId","device_id":"$deviceId","device_key":"$deviceKey","role":"$role"}"""
    return "luvia2:" + body.encodeUtf8().base64().trimEnd('=').replace('+', '-').replace('/', '_')
}

private class MemoryAccountVault : DeviceKeyVault {
    private val keys = LinkedHashMap<String, String>()

    override fun save(deviceId: String, privateKeyOpenssh: String) {
        keys[deviceId] = privateKeyOpenssh
    }

    override fun credential(deviceId: String): DeviceCredential? =
        keys[deviceId]?.let { DeviceCredential.SoftwareKey(it) }

    override fun delete(deviceId: String) {
        keys.remove(deviceId)
    }

    override fun deviceIds(): List<String> = keys.keys.toList()
}

private suspend fun scriptedAccountBridge(framer: NdjsonFramer, role: String? = "controller") {
    try {
        scriptedAccountSession(framer, role)
    } catch (error: CancellationException) {
        throw error
    } catch (_: Exception) {
        return
    }
}

private suspend fun scriptedAccountSession(framer: NdjsonFramer, role: String?) {
    val roleField = role?.let { ",\"role\":\"$it\"" }.orEmpty()
    val first = parseObject(framer.readFrame())
    when ((first["operation"] as? JsonPrimitive)?.content) {
        "discover" -> {
            framer.writeFrame(
                """{"version":1,"sessions":[{"name":"default","default":true,"running":true,"transport":"unix_socket"}]$roleField}""",
            )
            return
        }
        "open" -> framer.writeFrame("""{"version":1,"status":"ready","session":"default"$roleField}""")
        else -> return
    }
    while (true) {
        val request =
            try {
                decodeUhpRequest(framer.readFrame())
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                return
            }
        val result =
            when (request.method) {
                Methods.CAPABILITIES ->
                    """{"type":"uhp_capabilities","protocol":{"name":"luvus-uhp","major":1,"minor":0},"methods":["uhp.capabilities","session.snapshot","events.subscribe"],"session":"default","event_sequence":10,"server_generation":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"""
                Methods.SNAPSHOT ->
                    """{"type":"session_snapshot","protocol":{"name":"luvus-uhp","major":1,"minor":0},"session":"default","server_generation":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","event_sequence":10,"workspaces":[]}"""
                Methods.EVENTS_SUBSCRIBE ->
                    """{"type":"subscription_started","sequence":10,"queue_capacity":256,"loss_behavior":"resync_required_then_close"}"""
                else -> """{"type":"ok"}"""
            }
        val envelope =
            buildJsonObject {
                put("id", request.id)
                put("result", parseObject(result))
            }
        framer.writeFrame(compactJson.encodeToString(JsonObject.serializer(), envelope))
        if (request.method == Methods.EVENTS_SUBSCRIBE) {
            try {
                while (true) {
                    framer.readFrame()
                }
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                return
            }
        }
    }
}
