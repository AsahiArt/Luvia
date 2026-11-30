package tech.asahiart.luvia.thread

import tech.asahiart.luvia.AgentKind
import tech.asahiart.luvia.AgentStatus
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertNotEquals

class PushWakeTest {
    @Test
    fun hostHashIsTheFirstEightHexCharsOfSha256() {
        assertEquals("da0daaba", pushHostHash("studio"))
        assertNotEquals(pushHostHash("studio"), pushHostHash("studio.local"))
        assertNotEquals(pushHostHash("studio"), pushHostHash("192.168.1.16"))
    }

    @Test
    fun parseKeepsHostHashAndWakeKind() {
        val payload = """{"wake":"permission","host":"DA0DAABA","count":2,"sent_at":1}""".encodeToByteArray()
        val parsed = parsePushWake(payload)
        assertEquals("permission", parsed?.wake)
        assertEquals("DA0DAABA", parsed?.host)
        assertEquals(2, parsed?.count)
        assertNull(parsePushWake("""{"wake":"blocked"}""".encodeToByteArray())?.host)
        assertEquals("blocked", parsePushWake("""{"wake":"blocked"}""".encodeToByteArray())?.wake)
        assertNull(parsePushWake("not-json".encodeToByteArray()))
    }

    @Test
    fun matchUsesTheStoredHostnameOnly() {
        val studio = host("studio-id", "studio")
        val yui = host("yui-id", "Yui")
        assertEquals("studio-id", matchPushHost("da0daaba", listOf(yui, studio)))
        assertEquals("studio-id", matchPushHost("DA0DAABA", listOf(studio)))
        assertNull(matchPushHost(pushHostHash("192.168.1.16"), listOf(studio.copy(hostname = "studio"))))
        assertNull(matchPushHost("da0daaba", listOf(yui)))
        assertNull(matchPushHost("da0daaba", listOf(studio, studio.copy(hostId = "other", hostname = "studio"))))
        assertNull(matchPushHost("zzzzzzzz", listOf(studio)))
        assertNull(matchPushHost("short", listOf(studio)))
    }

    @Test
    fun blockedOpensThePaneAndNotThePermission() {
        val permission = permissionThread("studio-id", "acp:1")
        val pane = blockedPane("studio-id", "pane-9")
        val decision = reducePushWake(
            WakeCursor(),
            event(0, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            listOf(permission, pane),
            catalogReady = true,
        )
        assertEquals(WakeRoute.Blocked, decision.selection?.route)
        assertEquals("studio-id", decision.selection?.hostId)
        assertEquals("pane-9", decision.openThread?.paneId)
        assertEquals(0L, decision.cursor.consumedEventId)
        val again = reducePushWake(
            decision.cursor,
            event(0, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            listOf(permission, pane),
            catalogReady = true,
        )
        assertNull(again.selection)
        assertNull(again.openThread)
        assertEquals(decision.cursor, again.cursor)
    }

    @Test
    fun permissionOpensTheAcpAskAndNotTheBlockedPane() {
        val pane = blockedPane("studio-id", "pane-1")
        val permission = permissionThread("studio-id", "acp:9")
        val decision = reducePushWake(
            WakeCursor(),
            event(0, "da0daaba", "permission"),
            listOf(host("studio-id", "studio", acpOpen = true)),
            listOf(pane, permission),
            catalogReady = true,
        )
        assertEquals(WakeRoute.Permission, decision.selection?.route)
        assertEquals("acp:9", decision.openThread?.id)
        assertEquals(0L, decision.cursor.consumedEventId)
    }

    @Test
    fun doneSelectsTheHostAndDoesNotOpenAThread() {
        val decision = reducePushWake(
            WakeCursor(),
            event(0, "da0daaba", "done"),
            listOf(host("studio-id", "studio", agentsReady = true)),
            listOf(blockedPane("studio-id", "pane-1"), permissionThread("studio-id", "acp:1")),
            catalogReady = true,
        )
        assertEquals(WakeRoute.Done, decision.selection?.route)
        assertEquals("studio-id", decision.selection?.hostId)
        assertNull(decision.openThread)
        assertEquals(0L, decision.cursor.consumedEventId)
        assertEquals(WakeCursor.NONE, decision.cursor.pendingEventId)
    }

    @Test
    fun blockedWaitsUntilAgentsAreReadyThenDoesNotOpenAPermission() {
        val waiting = reducePushWake(
            WakeCursor(),
            event(3, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio", agentsReady = false)),
            listOf(permissionThread("studio-id", "acp:1")),
            catalogReady = true,
        )
        assertEquals("studio-id", waiting.selection?.hostId)
        assertNull(waiting.openThread)
        assertEquals(3L, waiting.cursor.pendingEventId)
        assertEquals(WakeCursor.NONE, waiting.cursor.consumedEventId)
        val settled = reducePushWake(
            waiting.cursor,
            event(3, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio", agentsReady = true)),
            listOf(permissionThread("studio-id", "acp:1")),
            catalogReady = true,
        )
        assertNull(settled.selection)
        assertNull(settled.openThread)
        assertEquals(3L, settled.cursor.consumedEventId)
    }

    @Test
    fun permissionWaitsForAcpAndDoesNotOpenTheBlockedPane() {
        val waiting = reducePushWake(
            WakeCursor(),
            event(1, "da0daaba", "permission"),
            listOf(host("studio-id", "studio", agentsReady = true, acpOpen = false)),
            listOf(blockedPane("studio-id", "pane-1")),
            catalogReady = true,
        )
        assertNull(waiting.openThread)
        assertEquals(1L, waiting.cursor.pendingEventId)
        val observed = reducePushWake(
            waiting.cursor,
            event(1, "da0daaba", "permission"),
            listOf(host("studio-id", "studio", agentsReady = true, acpOpen = true)),
            listOf(blockedPane("studio-id", "pane-1")),
            catalogReady = true,
        )
        assertNull(observed.openThread)
        assertNull(observed.selection)
        assertEquals(1L, observed.cursor.consumedEventId)
    }

    @Test
    fun secondHostIsNotSwallowedAndTheOlderEventDoesNotOverwrite() {
        val first = reducePushWake(
            WakeCursor(),
            event(0, "da0daaba", "done"),
            listOf(host("studio-id", "studio"), host("yui-id", "Yui")),
            emptyList(),
            catalogReady = true,
        )
        assertEquals("studio-id", first.selection?.hostId)
        val second = reducePushWake(
            first.cursor,
            event(1, pushHostHash("Yui"), "permission"),
            listOf(host("studio-id", "studio"), host("yui-id", "Yui", acpOpen = true)),
            listOf(permissionThread("yui-id", "acp:2"), blockedPane("studio-id", "pane-1")),
            catalogReady = true,
        )
        assertEquals("yui-id", second.selection?.hostId)
        assertEquals(WakeRoute.Permission, second.selection?.route)
        assertEquals("acp:2", second.openThread?.id)
        val replay = reducePushWake(
            second.cursor,
            event(0, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio", agentsReady = true), host("yui-id", "Yui")),
            listOf(blockedPane("studio-id", "pane-1")),
            catalogReady = true,
        )
        assertNull(replay.selection)
        assertNull(replay.openThread)
        assertEquals(second.cursor, replay.cursor)
    }

    @Test
    fun coldCatalogDoesNotGuessAndAReadyMissSelectsNobody() {
        val waiting = reducePushWake(
            WakeCursor(),
            event(0, "da0daaba", "blocked"),
            emptyList(),
            emptyList(),
            catalogReady = false,
        )
        assertNull(waiting.selection)
        assertEquals(0L, waiting.cursor.pendingEventId)
        assertEquals(WakeCursor.NONE, waiting.cursor.consumedEventId)
        val missed = reducePushWake(
            waiting.cursor,
            event(0, "da0daaba", "blocked"),
            listOf(host("yui-id", "Yui")),
            listOf(blockedPane("yui-id", "pane-1")),
            catalogReady = true,
        )
        assertNull(missed.selection)
        assertNull(missed.openThread)
        assertEquals(0L, missed.cursor.consumedEventId)
    }

    @Test
    fun repeatedSelectionOfTheSamePendingEventDoesNotSelectAgain() {
        val first = reducePushWake(
            WakeCursor(),
            event(4, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            emptyList(),
            catalogReady = true,
        )
        assertEquals("studio-id", first.selection?.hostId)
        val again = reducePushWake(
            first.cursor,
            event(4, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            emptyList(),
            catalogReady = true,
        )
        assertNull(again.selection)
        assertNull(again.openThread)
        assertEquals(first.cursor, again.cursor)
        val arrived = reducePushWake(
            again.cursor,
            event(4, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            listOf(blockedPane("studio-id", "pane-4")),
            catalogReady = true,
        )
        assertEquals("pane-4", arrived.openThread?.paneId)
        assertNull(arrived.selection)
        val afterOpen = reducePushWake(
            arrived.cursor,
            event(4, "da0daaba", "blocked"),
            listOf(host("studio-id", "studio")),
            listOf(blockedPane("studio-id", "pane-4")),
            catalogReady = true,
        )
        assertNull(afterOpen.openThread)
        assertEquals(arrived.cursor, afterOpen.cursor)
    }

    @Test
    fun twoHostsDoNotShareATapIdentity() {
        val studio = wakeTapIdentity("da0daaba", "blocked")
        val yui = wakeTapIdentity(pushHostHash("Yui"), "done")
        checkNotNull(studio)
        checkNotNull(yui)
        assertEquals("da0daaba", studio.hostHash)
        assertEquals("blocked", studio.wake)
        assertEquals("done", yui.wake)
        assertNotEquals(studio.notificationId, yui.notificationId)
        assertNotEquals(studio.requestCode, yui.requestCode)
        assertNotEquals(studio.intentData, yui.intentData)
        assertEquals(studio.notificationId, wakeTapIdentity("da0daaba", "permission")?.notificationId)
        assertEquals(studio.notificationId, wakeTapIdentity("DA0DAABA", "done")?.notificationId)
        assertEquals("DA0DAABA", wakeTapIdentity("DA0DAABA", "done")?.hostHash)
        assertNull(wakeTapIdentity("", "blocked"))
        assertNull(wakeTapIdentity("da0daaba", ""))
    }

    private fun event(id: Long, hostHash: String, wake: String) = WakeEvent(id, hostHash, wake)

    private fun host(
        id: String,
        hostname: String,
        agentsReady: Boolean = false,
        acpOpen: Boolean = false,
    ) = WakeHost(id, hostname, agentsReady, acpOpen)

    private fun blockedPane(hostId: String, paneId: String) = AgentThread(
        id = paneId,
        kind = AgentKind.Pane,
        hostId = hostId,
        projectKey = null,
        projectLabel = null,
        title = paneId,
        agentType = null,
        status = AgentStatus.Blocked,
        ask = Ask("waiting", emptyList()),
        summary = null,
        updatedEpochMs = null,
        paneId = paneId,
    )

    private fun permissionThread(hostId: String, id: String) = AgentThread(
        id = id,
        kind = AgentKind.Acp,
        hostId = hostId,
        projectKey = null,
        projectLabel = null,
        title = id,
        agentType = "claude",
        status = AgentStatus.Blocked,
        ask = Ask(
            question = "allow?",
            options = listOf(AskOption("Allow", AskTone.Primary, AskAction.AcpOption("req", "allow"))),
        ),
        summary = null,
        updatedEpochMs = null,
        acpSessionId = id.substringAfter(':'),
    )
}
