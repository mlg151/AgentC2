package com.agentc2.companion

/** Bounded incremental VT screen. Escape/OSC contents never become executable links. */
internal class TerminalScreen(private val cols: Int = 80, private val rows: Int = 24) {
    private class Buffer(cols: Int, rows: Int) {
        val lines = MutableList(rows) { Array(cols) { " " } }
        var x = 0
        var y = 0
        var saved = 0 to 0
        var top = 0
        var bottom = rows - 1
    }
    private val primary = Buffer(cols, rows)
    private var screen = primary
    private val history = ArrayDeque<String>()
    private var sequence = ""
    private var stringMode = false
    private var discardSequence = false
    private var bracketedPaste = false

    private fun lineFeed() {
        if (screen.y != screen.bottom) {
            screen.y = (screen.y + 1).coerceAtMost(rows - 1)
            return
        }
        val line = screen.lines.removeAt(screen.top)
        if (screen === primary && screen.top == 0 && screen.bottom == rows - 1) {
            history.addLast(line.joinToString("").trimEnd())
            if (history.size > 1500) history.removeFirst()
        }
        screen.lines.add(screen.bottom, Array(cols) { " " })
    }

    private fun reverseIndex() {
        if (screen.y != screen.top) {
            screen.y = (screen.y - 1).coerceAtLeast(0)
            return
        }
        screen.lines.removeAt(screen.bottom)
        screen.lines.add(screen.top, Array(cols) { " " })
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
            'r' -> {
                val bottom = (args.getOrNull(1)?.takeIf { it > 0 } ?: rows) - 1
                if (n - 1 < bottom && bottom < rows && sequence.getOrNull(2) != '?') {
                    b.top = n - 1
                    b.bottom = bottom
                    b.x = 0
                    b.y = 0
                }
            }
            'K', 'J' -> {
                val start = if (command == 'J') 0 else b.y
                val end = if (command == 'J') rows - 1 else b.y
                for (row in start until end + 1) for (col in 0 until cols) {
                    val diff = (row - b.y) * cols + col - b.x
                    if (args[0] >= 2 || (args[0] == 0 && diff >= 0) || (args[0] == 1 && diff <= 0)) {
                        b.lines[row][col] = " "
                    }
                }
                if (command == 'J' && args[0] == 3) history.clear()
            }
            'h', 'l' -> if (sequence.startsWith("\u001b[?")) {
                if (2004 in args) bracketedPaste = command == 'h'
                if (args.any { it == 47 || it == 1047 || it == 1049 }) {
                    screen = if (command == 'h') Buffer(cols, rows) else primary
                }
            }
            else -> return
        }
        b.x = b.x.coerceIn(0, cols - 1)
        b.y = b.y.coerceIn(0, rows - 1)
    }
    fun write(text: String) {
        text.codePoints().forEach { cp ->
            val c = cp.toChar()
            if (cp == 0x18 || cp == 0x1a || cp == 0x9c) {
                stringMode = false
                sequence = ""
                discardSequence = false
                return@forEach
            }
            if (stringMode) {
                when {
                    cp == 7 || (sequence == "\u001b" && c == '\\') -> {
                        stringMode = false
                        sequence = ""
                        return@forEach
                    }
                    cp == 27 -> {
                        sequence = "\u001b"
                        return@forEach
                    }
                    sequence == "\u001b" -> stringMode = false
                    else -> return@forEach
                }
            }
            when {
                cp == 27 -> { sequence = "\u001b"; discardSequence = false }
                sequence == "\u001b" -> {
                    if (c in "]P_^") stringMode = true
                    if (c == 'M') reverseIndex()
                    if (c == 'c') bracketedPaste = false
                    sequence = if (c == '[') "\u001b[" else ""
                }
                sequence.isNotEmpty() -> {
                    if (c in '@'..'~') {
                        if (!discardSequence) control(c)
                        sequence = ""
                        discardSequence = false
                    }
                    else if (sequence.length < 96) sequence += c
                    else discardSequence = true
                }
                cp == 13 -> screen.x = 0
                cp == 10 -> lineFeed()
                cp == 8 -> screen.x = (screen.x - 1).coerceAtLeast(0)
                cp == 9 -> screen.x = ((screen.x / 8 + 1) * 8).coerceAtMost(cols - 1)
                cp < 32 || cp == 127 -> Unit
                Character.getType(cp) == Character.NON_SPACING_MARK.toInt() -> {
                    val line = screen.lines[screen.y]
                    var column = (screen.x - 1).coerceAtLeast(0)
                    if (column > 0 && line[column].isEmpty()) column--
                    val cell = line[column]
                    if (cell.codePointCount(0, cell.length) < 16) {
                        line[column] += String(Character.toChars(cp))
                    }
                }
                else -> {
                    val wide = cp in 0x2e80..0xa4cf || cp in 0xac00..0xd7a3 || cp in 0x1f300..0x1faff
                    if (screen.x >= cols || wide && screen.x == cols - 1) { screen.x = 0; lineFeed() }
                    screen.lines[screen.y][screen.x++] = String(Character.toChars(cp))
                    if (wide) screen.lines[screen.y][screen.x++] = ""
                }
            }
        }
    }

    fun paste(text: String): String {
        val normalized = text.replace("\r\n", "\r").replace('\n', '\r')
        return if (bracketedPaste) "\u001b[200~$normalized\u001b[201~" else normalized
    }

    fun render(): String = ((if (screen === primary) history else emptyList<String>()) +
        screen.lines.map { it.joinToString("").trimEnd() }).joinToString("\n").trimEnd()
}
