package com.agentc2.companion

/** Bounded incremental VT screen. Escape/OSC contents never become executable links. */
internal class TerminalScreen(private val cols: Int = 80, private val rows: Int = 24) {
    private class Buffer(cols: Int, rows: Int) {
        val lines = MutableList(rows) { Array(cols) { " " } }
        var x = 0
        var y = 0
        var saved = 0 to 0
    }
    private val primary = Buffer(cols, rows)
    private var screen = primary
    private val history = ArrayDeque<String>()
    private var sequence = ""
    private var stringMode = false
    private var escape = false
    private fun lineFeed() {
        if (++screen.y < rows) return
        screen.y = rows - 1
        val line = screen.lines.removeAt(0)
        if (screen === primary) {
            history.addLast(line.joinToString("").trimEnd())
            if (history.size > 1500) history.removeFirst()
        }
        screen.lines.add(Array(cols) { " " })
    }
    private fun control(command: Char) {
        val args = sequence.drop(2).removePrefix("?").split(';').map { it.toIntOrNull()?.coerceIn(0, 10000) ?: 0 }
        val n = args[0].coerceAtLeast(1)
        val b = screen
        when (command) {
            'H', 'f' -> { b.y = n - 1; b.x = (args.getOrNull(1) ?: 1) - 1 }
            'G' -> b.x = n - 1
            'd' -> b.y = n - 1
            'A' -> b.y -= n
            'B' -> b.y += n
            'C' -> b.x += n
            'D' -> b.x -= n
            's' -> b.saved = b.x to b.y
            'u' -> { b.x = b.saved.first; b.y = b.saved.second }
            'K', 'J' -> {
                val start = if (command == 'J') 0 else b.y
                val end = if (command == 'J') rows - 1 else b.y
                for (row in start..end) for (col in 0 until cols) {
                    val diff = (row - b.y) * cols + col - b.x
                    if (args[0] >= 2 || (args[0] == 0 && diff >= 0) || (args[0] == 1 && diff <= 0)) {
                        b.lines[row][col] = " "
                    }
                }
                if (command == 'J' && args[0] == 3) history.clear()
            }
            'h', 'l' -> if (sequence.startsWith("\u001b[?") && n in listOf(47, 1047, 1049)) {
                screen = if (command == 'h') Buffer(cols, rows) else primary
            }
            else -> return
        }
        b.x = b.x.coerceIn(0, cols - 1)
        b.y = b.y.coerceIn(0, rows - 1)
    }
    fun write(text: String) {
        text.codePoints().forEach { cp ->
            val c = cp.toChar()
            when {
                stringMode -> {
                    if (cp == 7 || (escape && c == '\\')) stringMode = false
                    escape = cp == 27
                }
                cp == 27 -> sequence = "\u001b"
                sequence == "\u001b" -> {
                    if (c in "]P_^") stringMode = true
                    sequence = if (c == '[') "\u001b[" else ""
                }
                sequence.isNotEmpty() -> {
                    if (c in '@'..'~') { control(c); sequence = "" }
                    else if (sequence.length < 96) sequence += c
                }
                cp == 13 -> screen.x = 0
                cp == 10 -> lineFeed()
                cp == 8 -> screen.x = (screen.x - 1).coerceAtLeast(0)
                cp == 9 -> screen.x = ((screen.x / 8 + 1) * 8).coerceAtMost(cols - 1)
                cp < 32 || cp == 127 -> Unit
                Character.getType(cp) == Character.NON_SPACING_MARK.toInt() ->
                    screen.lines[screen.y][(screen.x - 1).coerceAtLeast(0)] += String(Character.toChars(cp))
                else -> {
                    val wide = cp in 0x2e80..0xa4cf || cp in 0xac00..0xd7a3 || cp in 0x1f300..0x1faff
                    if (screen.x >= cols || wide && screen.x == cols - 1) { screen.x = 0; lineFeed() }
                    screen.lines[screen.y][screen.x++] = String(Character.toChars(cp))
                    if (wide) screen.lines[screen.y][screen.x++] = ""
                }
            }
        }
    }
    fun render(): String = ((if (screen === primary) history else emptyList<String>()) +
        screen.lines.map { it.joinToString("").trimEnd() }).joinToString("\n").trimEnd()
}
