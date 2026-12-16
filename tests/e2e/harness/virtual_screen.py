from __future__ import annotations

import codecs
import unicodedata


def _char_display_width(ch: str) -> int:
    if not ch or ord(ch) < 32 or ord(ch) == 0x7F:
        return 0
    if unicodedata.combining(ch):
        return 0
    eaw = unicodedata.east_asian_width(ch)
    return 2 if eaw in ("W", "F") else 1


def str_display_width(text: str) -> int:
    return sum(_char_display_width(ch) for ch in text)


class _Cell:
    __slots__ = ("ch", "cont")

    def __init__(self, ch: str = " ", cont: bool = False) -> None:
        self.ch = ch
        self.cont = cont


class VirtualScreen:
    """Pure-Python ANSI/VT100+CSI screen buffer with CJK double-width tracking."""

    def __init__(self, cols: int = 80, rows: int = 24) -> None:
        self.cols = max(1, cols)
        self.rows = max(1, rows)
        self._main_grid = self._make_grid(self.cols, self.rows)
        self._alt_grid = self._make_grid(self.cols, self.rows)
        self._alt_active = False
        self._cursor_row = 0
        self._cursor_col = 0
        self._saved_cursor = (0, 0)
        self._wrap_pending = False
        self._cursor_visible = True
        self._alt_screen_transitions: list[bool] = []
        self._cursor_visibility_transitions: list[bool] = []
        self._pending_replies: list[bytes] = []
        self._utf8_decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._esc_buf = ""
        self._in_esc = False
        self._in_csi = False
        self._in_osc = False
        self._osc_esc = False
        self._in_charset = False

    @staticmethod
    def _make_grid(cols: int, rows: int) -> list[list[_Cell]]:
        return [[_Cell(" ", False) for _ in range(cols)] for _ in range(rows)]

    @property
    def _grid(self) -> list[list[_Cell]]:
        return self._alt_grid if self._alt_active else self._main_grid

    @property
    def alt_screen_active(self) -> bool:
        return self._alt_active

    @property
    def cursor_visible(self) -> bool:
        return self._cursor_visible

    @property
    def exited_alt_screen_cleanly(self) -> bool:
        if not self._alt_screen_transitions:
            return True
        return not self._alt_active and self._alt_screen_transitions[-1] is False

    @property
    def showed_cursor_cleanly(self) -> bool:
        if not self._cursor_visibility_transitions:
            return True
        return self._cursor_visible and self._cursor_visibility_transitions[-1] is True

    def resize(self, cols: int, rows: int) -> None:
        new_cols = max(1, cols)
        new_rows = max(1, rows)

        def _resize_grid(old: list[list[_Cell]]) -> list[list[_Cell]]:
            new = self._make_grid(new_cols, new_rows)
            for r in range(min(len(old), new_rows)):
                for c in range(min(len(old[r]), new_cols)):
                    new[r][c] = _Cell(old[r][c].ch, old[r][c].cont)
                if new_cols < len(old[r]) and new_cols > 0:
                    last = new[r][new_cols - 1]
                    if not last.cont and _char_display_width(last.ch) == 2:
                        new[r][new_cols - 1] = _Cell(" ", False)
            return new

        self._main_grid = _resize_grid(self._main_grid)
        self._alt_grid = _resize_grid(self._alt_grid)
        self.cols = new_cols
        self.rows = new_rows
        self._cursor_row = min(self._cursor_row, self.rows - 1)
        self._cursor_col = min(self._cursor_col, self.cols - 1)
        self._saved_cursor = (
            min(self._saved_cursor[0], self.rows - 1),
            min(self._saved_cursor[1], self.cols - 1),
        )
        self._wrap_pending = False

    def feed(self, data: bytes) -> None:
        text = self._utf8_decoder.decode(data, final=False)
        for ch in text:
            self._process_char(ch)

    def _scroll_up(self) -> None:
        g = self._grid
        g.pop(0)
        g.append([_Cell(" ", False) for _ in range(self.cols)])

    def _newline(self) -> None:
        self._wrap_pending = False
        if self._cursor_row + 1 >= self.rows:
            self._scroll_up()
        else:
            self._cursor_row += 1

    def _put_char(self, ch: str) -> None:
        w = _char_display_width(ch)
        if w == 0:
            return
        if self._wrap_pending:
            self._cursor_col = 0
            self._newline()

        if w == 2 and self._cursor_col + 1 >= self.cols:
            # Wide char doesn't fit on current row; clear last cell and wrap
            if self._cursor_col < self.cols:
                self._grid[self._cursor_row][self._cursor_col] = _Cell(" ", False)
            self._cursor_col = 0
            self._newline()

        row = self._grid[self._cursor_row]
        # If overwriting continuation cell of a previous wide char, clear its head
        if row[self._cursor_col].cont and self._cursor_col > 0:
            row[self._cursor_col - 1] = _Cell(" ", False)
        # If overwriting head of a wide char, clear its continuation
        if self._cursor_col + 1 < self.cols and row[self._cursor_col + 1].cont:
            row[self._cursor_col + 1] = _Cell(" ", False)

        row[self._cursor_col] = _Cell(ch, False)
        if w == 2 and self._cursor_col + 1 < self.cols:
            if self._cursor_col + 2 < self.cols and row[self._cursor_col + 2].cont:
                row[self._cursor_col + 2] = _Cell(" ", False)
            row[self._cursor_col + 1] = _Cell("", True)

        if self._cursor_col + w >= self.cols:
            self._cursor_col = self.cols - 1
            self._wrap_pending = True
        else:
            self._cursor_col += w

    def _process_char(self, ch: str) -> None:
        if self._in_charset:
            self._in_charset = False
            return

        if self._in_osc:
            if self._osc_esc:
                self._osc_esc = False
                if ch == "\\":
                    self._in_osc = False
                    return
            if ch == "\x07":
                self._in_osc = False
            elif ch == "\x1b":
                self._osc_esc = True
            return

        if self._in_csi:
            self._esc_buf += ch
            if "@" <= ch <= "~":
                self._in_csi = False
                seq = self._esc_buf
                self._esc_buf = ""
                self._handle_csi(seq)
            return

        if self._in_esc:
            self._in_esc = False
            if ch == "[":
                self._in_csi = True
                self._esc_buf = ""
            elif ch == "]":
                self._in_osc = True
                self._osc_esc = False
            elif ch in ("(", ")", "*", "+"):
                self._in_charset = True
            elif ch == "7":
                self._saved_cursor = (self._cursor_row, self._cursor_col)
            elif ch == "8":
                self._cursor_row = min(self._saved_cursor[0], self.rows - 1)
                self._cursor_col = min(self._saved_cursor[1], self.cols - 1)
                self._wrap_pending = False
            elif ch == "M":
                if self._cursor_row > 0:
                    self._cursor_row -= 1
                else:
                    self._grid.pop()
                    self._grid.insert(0, [_Cell(" ", False) for _ in range(self.cols)])
            elif ch == "c":
                self._main_grid = self._make_grid(self.cols, self.rows)
                self._alt_grid = self._make_grid(self.cols, self.rows)
                self._alt_active = False
                self._cursor_row = 0
                self._cursor_col = 0
                self._saved_cursor = (0, 0)
                self._wrap_pending = False
                self._in_csi = False
                self._in_osc = False
                self._osc_esc = False
                self._in_charset = False
            return

        if ch == "\x1b":
            self._in_esc = True
            return
        if ch == "\r":
            self._cursor_col = 0
            self._wrap_pending = False
            return
        if ch == "\n":
            self._newline()
            return
        if ch == "\b":
            if self._cursor_col > 0:
                self._cursor_col -= 1
            self._wrap_pending = False
            return
        if ch == "\t":
            next_stop = min(self.cols - 1, ((self._cursor_col // 8) + 1) * 8)
            self._cursor_col = next_stop
            self._wrap_pending = False
            return
        if ord(ch) < 32 or ord(ch) == 0x7F:
            return

        self._put_char(ch)

    def _parse_params(self, raw: str, default: int = 1) -> list[int]:
        if not raw:
            return [default]
        out: list[int] = []
        for part in raw.split(";"):
            if part == "":
                out.append(default)
            else:
                try:
                    out.append(int(part))
                except ValueError:
                    out.append(default)
        return out

    def _handle_csi(self, seq: str) -> None:
        if not seq:
            return
        final = seq[-1]
        body = seq[:-1]

        if body.startswith("?"):
            codes = self._parse_params(body[1:], default=0)
            is_set = final == "h"
            is_reset = final == "l"
            if is_set or is_reset:
                for code in codes:
                    if code in (1049, 1047, 47):
                        self._alt_active = is_set
                        self._alt_screen_transitions.append(is_set)
                        if is_set:
                            self._alt_grid = self._make_grid(self.cols, self.rows)
                            self._cursor_row = 0
                            self._cursor_col = 0
                            self._wrap_pending = False
                    elif code == 25:
                        self._cursor_visible = is_set
                        self._cursor_visibility_transitions.append(is_set)
            return

        # Strip intermediate '>' / '=' / '!' modifiers if present
        clean_body = body.lstrip("><=!")

        if final == "m":
            return  # SGR styling
        if final in ("A", "B", "C", "D", "E", "F", "G", "d"):
            n = max(1, self._parse_params(clean_body, 1)[0])
            self._wrap_pending = False
            if final == "A":
                self._cursor_row = max(0, self._cursor_row - n)
            elif final == "B":
                self._cursor_row = min(self.rows - 1, self._cursor_row + n)
            elif final == "C":
                self._cursor_col = min(self.cols - 1, self._cursor_col + n)
            elif final == "D":
                self._cursor_col = max(0, self._cursor_col - n)
            elif final == "E":
                self._cursor_row = min(self.rows - 1, self._cursor_row + n)
                self._cursor_col = 0
            elif final == "F":
                self._cursor_row = max(0, self._cursor_row - n)
                self._cursor_col = 0
            elif final == "G":
                self._cursor_col = max(0, min(self.cols - 1, n - 1))
            elif final == "d":
                self._cursor_row = max(0, min(self.rows - 1, n - 1))
        elif final in ("H", "f"):
            parts = clean_body.split(";") if clean_body else []
            r = int(parts[0]) if len(parts) >= 1 and parts[0].isdigit() else 1
            c = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 1
            self._cursor_row = max(0, min(self.rows - 1, r - 1))
            self._cursor_col = max(0, min(self.cols - 1, c - 1))
            self._wrap_pending = False
        elif final == "J":
            mode = self._parse_params(clean_body, 0)[0]
            g = self._grid
            if mode == 0:
                for c in range(self._cursor_col, self.cols):
                    g[self._cursor_row][c] = _Cell(" ", False)
                for r in range(self._cursor_row + 1, self.rows):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
            elif mode == 1:
                for r in range(self._cursor_row):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
                for c in range(min(self.cols, self._cursor_col + 1)):
                    g[self._cursor_row][c] = _Cell(" ", False)
            elif mode in (2, 3):
                for r in range(self.rows):
                    g[r] = [_Cell(" ", False) for _ in range(self.cols)]
        elif final == "K":
            mode = self._parse_params(clean_body, 0)[0]
            row = self._grid[self._cursor_row]
            if mode == 0:
                for c in range(self._cursor_col, self.cols):
                    row[c] = _Cell(" ", False)
            elif mode == 1:
                for c in range(min(self.cols, self._cursor_col + 1)):
                    row[c] = _Cell(" ", False)
            elif mode == 2:
                self._grid[self._cursor_row] = [
                    _Cell(" ", False) for _ in range(self.cols)
                ]
        elif final == "L":
            n = max(1, self._parse_params(clean_body, 1)[0])
            for _ in range(n):
                if self._cursor_row < self.rows:
                    self._grid.insert(
                        self._cursor_row, [_Cell(" ", False) for _ in range(self.cols)]
                    )
                    self._grid.pop()
        elif final == "M":
            n = max(1, self._parse_params(clean_body, 1)[0])
            for _ in range(n):
                if self._cursor_row < self.rows:
                    self._grid.pop(self._cursor_row)
                    self._grid.append([_Cell(" ", False) for _ in range(self.cols)])
        elif final == "s":
            self._saved_cursor = (self._cursor_row, self._cursor_col)
        elif final == "u":
            self._cursor_row = min(self._saved_cursor[0], self.rows - 1)
            self._cursor_col = min(self._saved_cursor[1], self.cols - 1)
            self._wrap_pending = False
        elif final == "n":
            code = self._parse_params(clean_body, 0)[0]
            if code == 6:
                reply = f"\x1b[{self._cursor_row + 1};{self._cursor_col + 1}R".encode(
                    "ascii"
                )
                self._pending_replies.append(reply)
            elif code == 5:
                self._pending_replies.append(b"\x1b[0n")

    def pop_replies(self) -> list[bytes]:
        if not self._pending_replies:
            return []
        out = list(self._pending_replies)
        self._pending_replies.clear()
        return out

    def lines(self) -> list[str]:
        result: list[str] = []
        for row in self._grid:
            chars = [cell.ch for cell in row if not cell.cont]
            result.append("".join(chars).rstrip())
        return result

    def text(self) -> str:
        lines = self.lines()
        while lines and lines[-1] == "":
            lines.pop()
        return "\n".join(lines)

    def contains(self, needle: str) -> bool:
        return needle in self.text()
