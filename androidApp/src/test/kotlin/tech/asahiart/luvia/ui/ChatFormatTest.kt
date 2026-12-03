package tech.asahiart.luvia.ui

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import tech.asahiart.luvia.HANDSHAKE_FAILED_EN
import tech.asahiart.luvia.HANDSHAKE_FAILED_ZH
import tech.asahiart.luvia.PROVE_REJECTED_EN
import tech.asahiart.luvia.PROVE_REJECTED_ZH

class ChatFormatTest {
    @Test
    fun proveRejectedCopyHidesTheHostReason() {
        val raw = "no pairing grant for host-1"
        val shown = localizeUiMessage(raw)
        assertEquals(PROVE_REJECTED_ZH, shown)
        assertFalse(shown.contains("no pairing grant"))
        assertFalse(shown.contains("host-1"))
        assertFalse(shown.contains("unknown_device"))
        assertEquals(PROVE_REJECTED_ZH, localizeUiMessage(PROVE_REJECTED_EN))
        assertEquals(HANDSHAKE_FAILED_ZH, localizeUiMessage(HANDSHAKE_FAILED_EN))
    }

    @Test
    fun pairingFailuresUseTheChineseCopy() {
        assertEquals("这台电脑拒绝了这台手机。", localizeUiMessage("The computer declined this phone."))
        assertEquals(
            "邀请已过期。请在电脑上重新运行 pair。",
            localizeUiMessage("This invitation expired. Run pair again."),
        )
        assertEquals("这台电脑拒绝了个人登录。", localizeUiMessage("The computer rejected the personal login."))
        assertEquals("SSH 端口必须在 1 到 65535 之间。", localizeUiMessage("SSH port must be between 1 and 65535."))
        assertEquals("相机不可用。", localizeUiMessage("相机不可用。"))
        val changed = localizeUiMessage("Host key changed. Re-pair this Host.")
        assertEquals("主机密钥变了。请重新登录并接受新指纹。已保存的一行会留到你取消配对。", changed)
        assertFalse(changed.contains("重新配对"))
    }
}
