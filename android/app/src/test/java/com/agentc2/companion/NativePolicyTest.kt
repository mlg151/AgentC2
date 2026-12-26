package com.agentc2.companion

import org.junit.Test
import org.junit.Assert.*
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [29, 33, 35])
class NativePolicyTest {
    @Test fun markdownCodeBlocksKeepOtherFenceCharactersAndShorterRuns() {
        val backticks = "`".repeat(4)
        val shortFence = "`".repeat(3)
        val text = "$backticks kotlin\n# inside\n$shortFence\n~~~\n$backticks\n# outside"
        val formatted = chatText(text)
        assertEquals("# inside\n$shortFence\n~~~\noutside\n", formatted.text)
        assertEquals(4, formatted.spanStyles.size)
        assertEquals(androidx.compose.ui.text.font.FontFamily.Monospace, formatted.spanStyles[2].item.fontFamily)
        assertEquals(androidx.compose.ui.text.font.FontWeight.Bold, formatted.spanStyles[3].item.fontWeight)
    }

    @Test fun markdownRejectsAmbiguousCodeAndHeadingDelimiters() {
        val marker = "`".repeat(3)
        val invalid = "$marker a`b"
        val formatted = chatText("#literal\n$invalid\n~~~\n~~~text\n~~~\n# Title")
        assertEquals("#literal\n$invalid\n~~~text\nTitle\n", formatted.text)
        assertEquals(2, formatted.spanStyles.size)
    }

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
    @Test fun terminalDistinguishesPrivateModesAndUnicodeBoundaries() {
        val first = TerminalScreen(12, 3)
        first.write("a\u0301")
        assertEquals("a\u0301", first.render())
        val vt = TerminalScreen(12, 3)
        vt.write("ab\u0301\u001b[1049h\u001b[2004h")
        assertEquals("ab\u0301", vt.render())
        assertEquals("x\ry", vt.paste("x\ny"))
        // A non-final CSI byte above '~' must not end a command.
        vt.write("\u001b[\u007fJx")
        assertEquals("ab\u0301x", vt.render())
        val narrow = TerminalScreen(3, 2)
        narrow.write("a\uA500\uDBFF\uDFFFz")
        assertEquals("a\uA500\uDBFF\uDFFF\nz", narrow.render())
    }

    @Test fun terminalHandlesRedrawsAndOtherScreens() {
        val vt = TerminalScreen(12, 4)
        vt.write("a\rb\n\r中文\u001b[?1049hother")
        assertEquals("other", vt.render().trim())
        vt.write("\u001b[?1049l\r\u001b[2Kdone")
        assertEquals("b\ndone", vt.render().trim())
    }

    @Test fun terminalScrollsInsideMarginsWithoutLosingTheHeaderOrFooter() {
        val screen = TerminalScreen(12, 4)
        screen.write("Header\r\nFirst\r\nSecond\r\nFooter")
        screen.write("\u001b[2;3r\u001b[3;1H\r\nThird")
        assertEquals("Header\nSecond\nThird\nFooter", screen.render())
        screen.write("\u001b[2;1H\u001bMNew")
        assertEquals("Header\nNew\nSecond\nFooter", screen.render())
        screen.write("\u001b[r\u001b[4;1H\r\nAfter")
        assertEquals("Header\nNew\nSecond\nFooter\nAfter", screen.render())
    }

    @Test fun terminalKeepsMarginsAfterInvalidCommandsAndResetsWithExplicitDefaults() {
        val screen = TerminalScreen(12, 3)
        screen.write("Header\r\nSecond\r\nFooter\u001b[1;2r")
        screen.write("\u001b[?1;3r\u001b[2;2r\u001b[1;99r\u001b[2;1H\r\nNew")
        assertEquals("Second\nNew\nFooter", screen.render())
        screen.write("\u001b[2;1H\u001bMTop")
        assertEquals("Topond\nNew\nFooter", screen.render())
        screen.write("\u001b[0;0r\u001b[3;1H\r\nAfter")
        assertEquals("Topond\nNew\nFooter\nAfter", screen.render())
    }

    @Test fun terminalErasesRelativeToTheCursorAndAdvancesToATabStop() {
        val screen = TerminalScreen(12, 3)
        screen.write("One\r\nTwo\r\nThree\u001b[2;2H\u001b[1J")
        assertEquals("\n  o\nThree", screen.render())
        screen.write("\u001b[3;2H\u001b[K")
        assertEquals("\n  o\nT", screen.render())
        screen.write("\u001b[2J\u001b[H\u0000A\tB")
        assertEquals("A       B", screen.render())
    }

    @Test fun terminalRecoversWhenAControlStringIsCancelledOrFollowedByARedraw() {
        val screen = TerminalScreen(12, 4)
        screen.write("Start\u001b]title")
        screen.write(" private\u0018 visible")
        assertEquals("Start visibl\ne", screen.render())
        screen.write("\u001bPdata\u001b")
        screen.write("[2J\u001b[HRedraw\u001b]other\u001b")
        screen.write("\\ ready")
        assertEquals("Redraw ready", screen.render())
        screen.write("\r\n\u001b[3;\u001afinal")
        assertEquals("Redraw ready\nfinal", screen.render())
    }

    @Test fun terminalRetainsAstralCharactersAndBoundsCombiningMarksInOneCell() {
        val screen = TerminalScreen(4, 2)
        screen.write("😀" + "\u0301".repeat(2000) + "a")
        assertEquals("😀" + "\u0301".repeat(15) + "a", screen.render())
    }

    @Test fun terminalIgnoresAnOversizedControlSequenceAndKeepsDrawing() {
        val screen = TerminalScreen(12, 4)
        screen.write("Ready\u001b[2;" + "0".repeat(200))
        screen.write("J for input")
        assertEquals("Ready for in\nput", screen.render())
    }
}
