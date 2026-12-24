package com.agentc2.companion

import org.junit.Test
import org.junit.Assert.*
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [29, 33, 35])
class NativePolicyTest {
    @Test fun activityUsesNoEmbeddedPage() {
        assertTrue(androidx.activity.ComponentActivity::class.java.isAssignableFrom(MainActivity::class.java))
    }
    @Test fun oldAndroidReadsOnlyTheUploadLimit() {
        val input = byteArrayOf(1, 2, 3).inputStream()
        assertArrayEquals(byteArrayOf(1, 2), input.readBounded(2))
        assertArrayEquals(byteArrayOf(3), input.readBounded(2))
    }
    @Test fun baselineAndRecovery() {
        val a = setOf("alpha:g1")
        val b = setOf("alpha:g2", "beta:g1")
        assertTrue(AlertDelta(null, a).raised.isEmpty())
        assertTrue(AlertDelta(a, a).raised.isEmpty())
        assertEquals(b, AlertDelta(a, b).raised)
        assertEquals(a, AlertDelta(a, b).resolved)
    }
    @Test fun terminalHandlesRedrawsAndOtherScreens() {
        val vt = TerminalScreen(12, 4)
        vt.write("a\rb\n\r中文\u001b[?1049hother")
        assertEquals("other", vt.render().trim())
        vt.write("\u001b[?1049l\r\u001b[2Kdone")
        assertEquals("b\ndone", vt.render().trim())
    }
}
