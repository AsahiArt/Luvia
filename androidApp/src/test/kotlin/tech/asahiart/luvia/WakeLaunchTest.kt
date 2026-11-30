package tech.asahiart.luvia

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotEquals
import kotlin.test.assertNull

class WakeLaunchTest {
    @Test
    fun coldAndWarmKeepEachHostsHashAndWake() {
        val blocked = planWakeNotification(payload("blocked", "da0daaba", 1))
        val permission = planWakeNotification(payload("permission", "ee8210a5", 2))
        val cold = WakeLaunch.cold(blocked.hostHash, blocked.wake)
        val warm = cold.advance(permission.hostHash, permission.wake)
        assertEquals("da0daaba", cold.hostHash)
        assertEquals("blocked", cold.wake)
        assertEquals(0L, cold.eventId)
        assertEquals("ee8210a5", warm.hostHash)
        assertEquals("permission", warm.wake)
        assertEquals(1L, warm.eventId)
        assertNotEquals(blocked.requestCode, permission.requestCode)
        assertNotEquals(blocked.notificationId, permission.notificationId)
        assertNotEquals(blocked.intentData, permission.intentData)
        assertEquals("Agent waiting", blocked.title)
        assertEquals("Approval needed", permission.title)
        assertEquals("2 permission requests are waiting.", permission.text)
    }

    @Test
    fun savedWarmTapWinsOverTheOriginalColdIntent() {
        val cold = WakeLaunch.cold("da0daaba", "blocked")
        val warm = cold.advance("ee8210a5", "done")
        val restored = WakeLaunch.restore(warm, WakeLaunch.cold("da0daaba", "blocked"))
        assertEquals(warm, restored)
        assertEquals("ee8210a5", restored.hostHash)
        assertEquals("done", restored.wake)
        assertEquals(1L, restored.eventId)
    }

    @Test
    fun clearedTapIsNotReplacedByTheOriginalLaunch() {
        val cold = WakeLaunch.cold("da0daaba", "permission")
        val cleared = cold.advance(null, null)
        val restored = WakeLaunch.restore(cleared, cold)
        assertEquals(cleared, restored)
        assertNull(restored.hostHash)
        assertNull(restored.wake)
        assertEquals(false, restored.isWake)
    }

    @Test
    fun sameHostCollapsesIdentityButASecondHostDoesNot() {
        val first = planWakeNotification(payload("blocked", "da0daaba", 1))
        val replaced = planWakeNotification(payload("done", "da0daaba", 3))
        val other = planWakeNotification(payload("permission", "ee8210a5", 1))
        assertEquals(first.notificationId, replaced.notificationId)
        assertEquals(first.requestCode, replaced.requestCode)
        assertEquals(first.intentData, replaced.intentData)
        assertEquals("done", replaced.wake)
        assertEquals("Work finished", replaced.title)
        assertNotEquals(first.notificationId, other.notificationId)
        assertEquals("permission", other.wake)
    }

    @Test
    fun missingHostDoesNotInventARoute() {
        val plan = planWakeNotification("""{"wake":"blocked","count":1}""".encodeToByteArray())
        assertEquals("Agent waiting", plan.title)
        assertNull(plan.hostHash)
        assertNull(plan.wake)
        assertEquals(StatusNotificationController.WAKE_NOTIFICATION_ID, plan.notificationId)
        val broken = planWakeNotification("not-json".encodeToByteArray())
        assertNull(broken.hostHash)
        assertNull(broken.wake)
        assertEquals("Luvia", broken.title)
    }

    private fun payload(wake: String, host: String, count: Int): ByteArray =
        """{"wake":"$wake","host":"$host","count":$count}""".encodeToByteArray()
}
