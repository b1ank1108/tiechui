#!/usr/bin/env python3
"""Offline, screen-asserted chui integration tests. Python 3.9+, POSIX, stdlib only."""
import argparse
import base64
import codecs
import concurrent.futures
import errno
import fcntl
import hashlib
import http.server
import json
import os
from pathlib import Path
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import unicodedata

ROOT = Path(__file__).resolve().parents[2]

BIN = Path(os.environ.get("TIECHUI_BIN", ROOT / "target/debug/chui")).resolve()
ESC = "\x1b"
SGR_BOLD = 1
SGR_REVERSE = 2
FOLLOW_NOISE = ("Back to bottom", "New activity", "↓ Bottom", "esc latest", "pgup/pgdn")
OPENPTY_LOCK = threading.Lock()
ACTIVE_LOCK = threading.Lock()
ACTIVE_FIXTURES = set()


def default_jobs():
    return min(4, os.cpu_count() or 1)


def abort_active_fixtures():
    with ACTIVE_LOCK:
        active = list(ACTIVE_FIXTURES)
    for fixture in active:
        fixture.abort()


class Screen:
    """Incremental VT subset used by chui; cells include wide-character continuations.

    This deliberately does not model terminal width-reflow or font/color rendering.
    Alternate screen saves the main buffer and cursor; 3J erases scrollback only.
    """
    def __init__(self, columns=100, rows=32, background="dark", alt_scroll_initial=None):
        self.background = background
        self.alt_scroll_initial = alt_scroll_initial
        self.columns, self.rows = columns, rows
        self.cells = self.blank()
        self.attrs = self.blank(0)
        self.sgr = 0
        self.row = self.col = 0
        self.saved = None
        self.updating = False
        self.pending = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self.replies = []
        self.queries = set()

    def blank(self, fill=" "):
        return [[fill] * self.columns for _ in range(self.rows)]

    def resize(self, columns, rows):
        def fit(grid, fill):
            return [(line[:columns] + [fill] * columns)[:columns] for line in
                    (grid[:rows] + [[fill] * columns for _ in range(rows)])[:rows]]
        self.cells = fit(self.cells, " ")
        self.attrs = fit(self.attrs, 0)
        if self.saved:
            cells, attrs, row, col = self.saved
            self.saved = (fit(cells, " "), fit(attrs, 0), min(row, rows - 1), min(col, columns - 1))
        self.columns, self.rows = columns, rows
        self.row, self.col = min(self.row, rows - 1), min(self.col, columns - 1)

    def newline(self):
        self.row += 1
        if self.row == self.rows:
            self.cells.pop(0)
            self.cells.append([" "] * self.columns)
            self.attrs.pop(0)
            self.attrs.append([0] * self.columns)
            self.row -= 1

    def apply_sgr(self, params):
        raw = params.split(";") if params else ["0"]
        index = 0
        while index < len(raw):
            token = raw[index]
            if not token:
                code = 0
            elif token.isdigit():
                code = int(token)
            else:
                index += 1
                continue
            if code in (38, 48, 58) and index + 1 < len(raw) and raw[index + 1].isdigit():
                sub = int(raw[index + 1])
                index += 3 if sub == 5 else 5 if sub == 2 else 2
                continue
            if code == 0:
                self.sgr = 0
            elif code == 1:
                self.sgr |= SGR_BOLD
            elif code == 7:
                self.sgr |= SGR_REVERSE
            elif code == 22:
                self.sgr &= ~SGR_BOLD
            elif code == 27:
                self.sgr &= ~SGR_REVERSE
            index += 1

    def csi(self, params, final):
        if params == "?" and final == "u":
            self.queries.add("keyboard")
            self.replies.append(ESC + "[?0u")
        elif final == "c":
            self.replies.append(ESC + "[?1;2c")
        elif params == "?1007$" and final == "p":
            if self.alt_scroll_initial is not None:
                self.replies.append(
                    ESC + ("[?1007;1$y" if self.alt_scroll_initial else "[?1007;2$y")
                )
            return
        elif params.startswith("?"):
            if params == "?2026":
                self.updating = final == "h"
            if params == "?1049":
                if final == "h" and self.saved is None:
                    self.saved = (self.cells, self.attrs, self.row, self.col)
                    self.cells, self.attrs, self.row, self.col = self.blank(), self.blank(0), 0, 0
                elif final == "l" and self.saved is not None:
                    self.cells, self.attrs, self.row, self.col = self.saved
                    self.saved = None
            return
        elif final == "m":
            if not params.startswith((">", "<", "=")):
                self.apply_sgr(params)
            return
        elif not params.startswith((">", "<", "=")):
            values = [int(p or 0) for p in params.split(";") if p.isdigit() or not p]
            n = (values[0] if values else 0) or 1
            mode = values[0] if values else 0
            if final in "Hf":
                self.row = n - 1
                self.col = ((values[1] if len(values) > 1 else 1) or 1) - 1
            elif final == "A": self.row -= n
            elif final == "B": self.row += n
            elif final == "C": self.col += n
            elif final == "D": self.col -= n
            elif final == "E": self.row, self.col = self.row + n, 0
            elif final == "F": self.row, self.col = self.row - n, 0
            elif final == "G": self.col = n - 1
            elif final == "d": self.row = n - 1
            elif final == "J":
                if mode == 2:
                    self.cells = self.blank()
                    self.attrs = self.blank(0)
                elif mode in (0, 1):
                    for row in range(self.rows):
                        for col in range(self.columns):
                            if ((row, col) >= (self.row, self.col) if mode == 0 else
                                    (row, col) <= (self.row, self.col)):
                                self.cells[row][col] = " "
                                self.attrs[row][col] = 0
            elif final == "K":
                start, end = ((0, self.columns) if mode == 2 else
                              (0, self.col + 1) if mode == 1 else (self.col, self.columns))
                self.cells[self.row][start:end] = [" "] * (end - start)
                self.attrs[self.row][start:end] = [0] * (end - start)
            self.row = max(0, min(self.row, self.rows - 1))
            self.col = max(0, min(self.col, self.columns - 1))

    def feed(self, data):
        self.pending += self.decoder.decode(data)
        while self.pending:
            text = self.pending
            if text.startswith(ESC):
                if len(text) < 2:
                    break
                if text[1] == "[":
                    match = re.match(r"\x1b\[([0-?]*[ -/]*)([@-~])", text)
                    if not match:
                        break
                    self.csi(*match.groups())
                    used = match.end()
                elif text[1] == "]":
                    match = re.match(r"\x1b\](.*?)(?:\x07|\x1b\\)", text, re.S)
                    if not match:
                        break
                    query = match.group(1)
                    if query in ("10;?", "11;?"):
                        code = query[:2]
                        self.queries.add(code)
                        rgb = "dcdc/e1e1/ebeb" if code == "10" else "1414/1919/2828"
                        if self.background == "light":
                            rgb = "2020/2525/3030" if code == "10" else "ffff/ffff/ffff"
                        self.replies.append(ESC + "]" + code + ";rgb:" + rgb + "\x07")
                    used = match.end()
                else:
                    used = 2
                self.pending = text[used:]
                continue
            char, self.pending = text[0], text[1:]
            if char == "\r": self.col = 0
            elif char == "\n": self.newline()
            elif char == "\b": self.col = max(0, self.col - 1)
            elif char == "\t": self.col = min(self.columns - 1, (self.col // 8 + 1) * 8)
            elif char.isprintable() or unicodedata.category(char) == "Co":
                if unicodedata.combining(char):
                    self.cells[self.row][max(0, self.col - 1)] += char
                    continue
                width = 2 if unicodedata.east_asian_width(char) in "WF" else 1
                if self.col + width > self.columns:
                    self.col = 0
                    self.newline()
                self.cells[self.row][self.col] = char
                self.attrs[self.row][self.col] = self.sgr
                if width == 2:
                    self.cells[self.row][self.col + 1] = ""
                    self.attrs[self.row][self.col + 1] = self.sgr
                self.col += width

    def text(self):
        return "\n".join("".join(line).rstrip() for line in self.cells)


class Reply:
    def __init__(self, text="", tools=(), hold=False, usage=100, tail="", status=200):
        self.status = status
        self.tail = tail
        self.text, self.tools, self.usage = text, tools, usage
        self.release = threading.Event()
        if not hold:
            self.release.set()


class Mock:
    models = ["alpha", "beta"]

    def __init__(self, replies):
        self.replies = replies
        self.requests, self.errors = [], []
        mock = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                if not self.path.endswith("/models"):
                    self.send_error(404)
                    return
                body = json.dumps({"data": [{"id": model} for model in mock.models]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                index = len(mock.requests)
                mock.requests.append(request)
                if index >= len(mock.replies):
                    mock.errors.append("Unexpected provider request: " + json.dumps(request))
                    self.send_error(500)
                    return
                reply = mock.replies[index]
                if reply.status != 200:
                    self.send_response(reply.status)
                    self.send_header("Content-Type", "application/json")
                    self.end_headers()
                    self.wfile.write(json.dumps({"error": {"message": "temporarily unavailable"}}).encode())
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def event(delta, finish=None):
                    self.wfile.write(("data: " + json.dumps({"choices": [
                        {"index": 0, "delta": delta, "finish_reason": finish}]}) + "\n\n").encode())
                    self.wfile.flush()
                try:
                    event({"role": "assistant", "content": reply.text})
                    if not reply.release.wait(15):
                        mock.errors.append("Scripted reply was never released")
                        return
                    if reply.tail:
                        event({"content": reply.tail})
                    if reply.tools:
                        event({"tool_calls": [{"index": i, "id": "call_" + str(index) + "_" + str(i),
                               "type": "function", "function": {"name": name, "arguments": json.dumps(args(request) if callable(args) else args)}}
                              for i, (name, args) in enumerate(reply.tools)]})
                    event({}, "tool_calls" if reply.tools else "stop")
                    self.wfile.write(("data: " + json.dumps({"choices": [], "usage": {
                        "prompt_tokens": reply.usage, "completion_tokens": 10}}) +
                        "\n\ndata: [DONE]\n\n").encode())
                    self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError):
                    pass  # Esc intentionally closes an in-flight response.

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self):
        for reply in self.replies:
            reply.release.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


class Session:
    def __init__(self, fixture, *args, columns=100, rows=32, alt_scroll_initial=None):
        self.fixture = fixture
        self.screen = Screen(
            columns=columns,
            rows=rows,
            background=fixture.background,
            alt_scroll_initial=alt_scroll_initial,
        )
        with OPENPTY_LOCK:
            self.master, slave = pty.openpty()
        self.original_termios = termios.tcgetattr(slave)
        self.resize(columns, rows)
        self.process = subprocess.Popen([str(BIN), *args], cwd=fixture.cwd, env=fixture.env,
                                        stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
        os.close(slave)
        self.raw = bytearray()
        fixture.sessions.append(self)

    def send(self, text):
        os.write(self.master, text.encode())

    def pump(self, duration=0.05):
        deadline = time.monotonic() + duration
        while time.monotonic() < deadline:
            if not select.select([self.master], [], [], max(0, deadline - time.monotonic()))[0]:
                break
            try:
                data = os.read(self.master, 65536)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not data:
                break
            self.raw.extend(data)
            self.screen.feed(data)
            for reply in self.screen.replies:
                self.send(reply)
            self.screen.replies.clear()

    def check(self, condition, message):
        if not condition:
            raise AssertionError(message + "\n--- screen ---\n" + self.screen.text())

    def wait(self, expected, absent=None, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump()
            text = self.screen.text()
            if not self.screen.updating and expected in text and (absent is None or absent not in text):
                return text
            if self.process.poll() is not None:
                break
        self.check(False, "Timed out waiting for %r (absent=%r)" % (expected, absent))

    def wait_until(self, predicate, message, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.pump()
            if not self.screen.updating:
                result = predicate()
                if result:
                    return result
            if self.process.poll() is not None:
                break
        self.check(False, "Timed out waiting for " + message)

    def draft(self, text):
        self.send(ESC + "[200~" + text + ESC + "[201~")
        self.pump(0.08)

    def command(self, text, expected):
        self.draft(text)
        self.send("\r")
        return self.wait(expected)

    def resize(self, columns, rows):
        self.screen.resize(columns, rows)
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        if hasattr(self, "process"):
            os.killpg(self.process.pid, signal.SIGWINCH)

    def exit(self):
        self.send("\x04")
        deadline = time.monotonic() + 5
        while self.process.poll() is None and time.monotonic() < deadline:
            self.pump()
        self.check(self.process.poll() == 0, "Ctrl+D did not exit cleanly")
        self.check(self.screen.saved is None, "Exit left alternate screen active")
        self.check(termios.tcgetattr(self.master) == self.original_termios,
                   "Exit did not restore terminal attributes")

    def terminate(self):
        if self.process.poll() is None:
            try:
                os.killpg(self.process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass

    def close(self):
        if self.process.poll() is None:
            self.terminate()
            try:
                self.process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                self.process.wait(timeout=3)
        os.close(self.master)


class Fixture:
    def __init__(self, name, replies, background="dark"):
        self.background = background
        temp_base = Path("/tmp").resolve() if Path("/tmp").is_dir() else Path(tempfile.gettempdir()).resolve()
        self.root = Path(tempfile.mkdtemp(prefix="tc-pty-", dir=temp_base))
        self.home, self.cwd = self.root / "home", self.root / "work"
        self.home.mkdir()
        self.cwd.mkdir()
        subprocess.run(["git", "init", "-q", str(self.cwd)], check=True,
                       env={"PATH": os.environ["PATH"], "HOME": str(self.root),
                            "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull})
        self.mock = Mock(replies)
        self.sessions = []
        self.env = {"PATH": os.environ["PATH"], "HOME": str(self.root),
                    "TIECHUI_HOME": str(self.home), "TC_PTY_FAKE_KEY": "not-a-real-key",
                    "TERM": "xterm-256color", "COLORTERM": "truecolor", "LANG": "en_US.UTF-8"}
        self.config = self.home / "config.toml"
        self.config.write_text('# preserve this comment\nmodel = "fixture/alpha"\n', encoding="utf-8")
        self.providers = self.home / "providers.toml"
        self.providers.write_text('[fixture]\nwire = "openai-completions"\n'
                                  'base_url = "http://127.0.0.1:%d"\napi_key_env = "TC_PTY_FAKE_KEY"\n'
                                  'models = [%s]\n' % (self.mock.server.server_port, ", ".join(
                                      '{id = "%s", context_window = 10000, max_output = 512}' % model
                                      for model in self.mock.models)), encoding="utf-8")

    def start(self, *args, columns=100, rows=32, alt_scroll_initial=None):
        session = Session(
            self,
            *args,
            columns=columns,
            rows=rows,
            alt_scroll_initial=alt_scroll_initial,
        )
        session.wait("── Resume ──" if "--resume" in args else "alpha")
        return session

    def cli(self, *args):
        return subprocess.run([str(BIN), *args], cwd=self.cwd, env=self.env, check=True,
                              stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)

    def abort(self):
        for reply in self.mock.replies:
            reply.release.set()
        for session in list(self.sessions):
            session.terminate()

    def close(self, failed):
        for i, session in enumerate(self.sessions):
            session.close()
            if failed:
                (self.root / ("terminal-%d.raw" % i)).write_bytes(session.raw)
                (self.root / ("screen-%d.txt" % i)).write_text(session.screen.text(), encoding="utf-8")
        self.mock.close()
        if failed:
            (self.root / "requests.json").write_text(json.dumps(self.mock.requests, indent=2), encoding="utf-8")
        else:
            shutil.rmtree(self.root)


def message_text(message):
    content = message["content"]
    return content if isinstance(content, str) else "".join(part.get("text", "") for part in content)


def startup(f):
    s = f.start()
    s.wait("›")
    s.wait("/resume past sessions")
    s.check({"keyboard", "10", "11"} <= s.screen.queries, "Terminal queries were not answered")
    s.check(s.screen.text().count("Tiechui  v") == 1, "Session header missing or repeated")
    s.exit()


def mouse_click(s, row, col):
    s.send(f"\x1b[<0;{col + 1};{row + 1}M\x1b[<0;{col + 1};{row + 1}m")


def mouse_double_click(s, row, col):
    mouse_click(s, row, col)
    s.pump(0.05)
    mouse_click(s, row, col)


def wait_pill(s, pill):
    start = (s.screen.columns - len(pill)) // 2
    end = start + len(pill)

    def match():
        for row in range(s.screen.rows - 1, -1, -1):
            line = "".join(s.screen.cells[row])
            if line[start:end] == pill and not line[:start].strip() and not line[end:].strip():
                return (row, start, end)
        return None

    return s.wait_until(match, "centered pill %r at width %d" % (pill, s.screen.columns))


def fullscreen(f):
    s = Session(f)
    s.screen.feed(b"SHELL_HISTORY\r\n")
    s.wait("alpha")
    s.check(s.screen.saved is not None, "Main chat did not enter alternate screen")
    s.check("SHELL_HISTORY" not in s.screen.text(), "Shell history leaked into fullscreen chat")
    s.check(b"\x1b[?1000h" in s.raw, "Fullscreen chat did not enable mouse capture")
    s.command("long output", "FULL_HOLD")
    s.draft("preserved draft")
    s.wait("preserved draft")
    composer_row = s.screen.row
    s.send("\x1b[5~")
    pill_row, _, _ = wait_pill(s, " ↓ Back to bottom · esc ")
    s.check("FULL_HOLD" not in s.screen.text(), "PageUp did not scroll away from bottom")
    s.check("FULL_ROW_" in "".join(s.screen.cells[pill_row - 1]),
            "Back to bottom pill is not on the transcript bottom row")
    s.check(s.screen.row == composer_row, "Scrolling moved the composer")
    s.send(ESC)
    s.wait("FULL_HOLD", absent="Back to bottom")
    s.check("preserved draft" in s.screen.text(), "Esc back to bottom cleared draft")
    s.check("Conversation interrupted" not in s.screen.text(),
            "Esc back to bottom interrupted the running turn")

    s.send("\x1b[5~")
    wait_pill(s, " ↓ Back to bottom · esc ")
    before = s.screen.text().splitlines()[:20]
    f.mock.replies[0].release.set()
    wait_pill(s, " New activity · ↓ Back to bottom · esc ")
    s.check(s.screen.text().splitlines()[:20] == before, "New output moved the paused transcript")
    for columns, expected in [
        (80, " New activity · ↓ Back to bottom · esc "),
        (30, " New activity · ↓ Bottom "),
        (16, " New · ↓ Bottom "),
        (100, " New activity · ↓ Back to bottom · esc "),
    ]:
        s.resize(columns, 32)
        wait_pill(s, expected)
        s.check(s.screen.saved is not None, "Resize left fullscreen mode")

    pill_row, start, end = wait_pill(s, " New activity · ↓ Back to bottom · esc ")
    hover_mask = SGR_REVERSE | SGR_BOLD
    s.send(f"\x1b[<35;{start};{pill_row + 1}M")
    s.wait_until(lambda: (s.screen.attrs[pill_row][start + 2] & hover_mask) == 0,
                 "unhovered pill style")
    s.send(f"\x1b[<35;{start + 3};{pill_row + 1}M")
    s.wait_until(lambda: (s.screen.attrs[pill_row][start + 2] & hover_mask) == hover_mask,
                 "hovered pill reverse+bold style")
    s.send(f"\x1b[<35;{start};{pill_row + 1}M")
    s.wait_until(lambda: (s.screen.attrs[pill_row][start + 2] & hover_mask) == 0,
                 "cleared hover style")

    s.send(f"\x1b[<0;{start + 3};{pill_row + 1}M")
    s.send(f"\x1b[<32;{end + 3};{pill_row + 1}M")
    s.send(f"\x1b[<0;{end + 3};{pill_row + 1}m")
    s.pump(0.15)
    s.check("FULL_DONE" not in s.screen.text() and "New activity · ↓ Back to bottom · esc" in s.screen.text(),
            "Drag-out release on pill jumped to bottom")

    s.send("\x03")
    s.wait("New activity · ↓ Back to bottom · esc", absent="preserved draft")
    s.send("/")
    s.wait("/resume")
    s.check("Back to bottom" not in s.screen.text() and "New activity" not in s.screen.text(),
            "Slash menu did not hide follow pill")
    mouse_click(s, pill_row, start + 2)
    s.pump(0.15)
    s.check("FULL_DONE" not in s.screen.text(), "Click on hidden pill under slash menu jumped to bottom")
    s.send(ESC)
    s.pump(0.05)
    s.send("\x7f")
    pill_row, start, _ = wait_pill(s, " New activity · ↓ Back to bottom · esc ")

    mouse_click(s, pill_row, start + 2)
    s.wait("FULL_DONE", absent="Back to bottom")
    s.send("\x1b[5~")
    wait_pill(s, " ↓ Back to bottom · esc ")
    s.check("New activity" not in s.screen.text(), "Clicking pill did not clear New activity")

    s.send("?")
    s.wait("pgup / pgdn")
    s.wait("alt+< / alt+>")
    s.check("FULL_DONE" not in s.screen.text(), "Opening help jumped to bottom")
    s.send(ESC)
    s.wait("↓ Back to bottom · esc", absent="alt+< / alt+>")
    s.check("FULL_DONE" not in s.screen.text(), "First Esc from help also jumped to bottom")
    s.draft("preserved draft")
    s.wait("preserved draft")
    s.send(ESC)
    s.wait("FULL_DONE", absent="Back to bottom")
    s.wait("preserved draft")

    for top_seq, bottom_seq in [("\x1b<", "\x1b>"), ("\x1b[44;4u", "\x1b[46;4u"), ("\x1b[1;5H", "\x1b[1;5F")]:
        s.send(top_seq)
        s.wait("FULL_ROW_00", absent="FULL_DONE")
        wait_pill(s, " ↓ Back to bottom · esc ")
        s.check("› preserved draft" in s.screen.text(), "Top jump leaked into draft")
        s.send(bottom_seq)
        s.wait("FULL_DONE", absent="Back to bottom")
        s.check("› preserved draft" in s.screen.text(), "Bottom jump leaked into draft")

    s.send("\x03")
    s.wait("FULL_DONE", absent="preserved draft")
    s.send("\x1b[5~")
    wait_pill(s, " ↓ Back to bottom · esc ")
    for noop in ("\t", "\x1b\r", "\x1b[13;3u"):
        s.send(noop)
        s.pump(0.1)
        s.check("FULL_DONE" not in s.screen.text() and "↓ Back to bottom · esc" in s.screen.text(),
                "Empty composer key %r unexpectedly jumped to bottom" % (noop,))
    s.send("\r")
    s.wait("FULL_DONE", absent="Back to bottom")
    s.check(len(f.mock.requests) == 1, "Empty Enter back-to-bottom sent a request")

    s.draft("preserved draft")
    s.wait("preserved draft")
    for columns, rows in [(40, 18), (100, 32)]:
        s.resize(columns, rows)
        s.wait("preserved draft")
        s.check(s.screen.saved is not None, "Resize left fullscreen mode")
    s.send("\x0f")
    s.wait("── Transcript ")
    s.send("q")
    s.wait("preserved draft", absent="── Transcript ")
    s.check(s.screen.saved is not None, "Closing a viewer returned to the shell")
    previous = len(s.raw)
    s.send("\x1a")
    s.pump(0.2)
    os.killpg(s.process.pid, signal.SIGCONT)
    s.pump(0.3)
    s.wait("preserved draft")
    resumed = s.raw[previous:]
    s.check(b"\x1b[?1049l" in resumed and b"\x1b[?1049h" in resumed,
            "Suspend/resume did not restore and reclaim the terminal")
    s.check(b"\x1b[?1000h" in resumed, "Resume did not restore mouse capture")
    s.send("\x03")
    s.wait("alpha", absent="preserved draft")
    s.exit()
    s.check("SHELL_HISTORY" in s.screen.text(), "Exit destroyed the shell history")
    s.check("FULL_DONE" not in s.screen.text(), "Fullscreen output leaked into the shell")

    narrow = f.start("--resume")
    narrow.send("\r")
    narrow.wait("FULL_DONE", absent="── Resume ──")
    narrow.send("\x1b[5~")
    wait_pill(narrow, " ↓ Back to bottom · esc ")
    for columns, expected in [(12, " ↓ Bottom "), (8, " ↓ ")]:
        narrow.resize(columns, 32)
        wait_pill(narrow, expected)
        narrow.check(narrow.screen.saved is not None, "Narrow resize left fullscreen mode")
    narrow.exit()


def inline(f):
    s = f.start("--no-alt-screen")
    s.check(s.screen.saved is None, "Inline launch entered alternate screen")
    s.command("inline", "INLINE_DONE")
    s.send("\x0f")
    s.wait("── Transcript ")
    s.send("q")
    s.wait("INLINE_DONE", absent="── Transcript ")
    s.check(s.screen.saved is None, "Inline viewer did not restore the main buffer")
    s.exit()
    s.check("INLINE_DONE" in s.screen.text(), "Inline exit lost the native transcript")


def streaming(f):
    s = f.start()
    s.command("stream", "STREAM_PART")
    s.check("STREAM_DONE" not in s.screen.text(), "Held stream already finished")
    f.mock.replies[0].release.set()
    s.wait("STREAM_DONE")
    s.exit()


def tools(f):
    (f.cwd / "one.txt").write_text("one\n")
    (f.cwd / "two.txt").write_text("two\n")
    s = f.start()
    s.command("tools", "TOOLS_DONE")
    s.wait("Explored")
    s.wait("one.txt")
    s.wait("two.txt")
    s.wait("Ran")
    s.check(any(m["role"] == "tool" for m in f.mock.requests[-1]["messages"]), "Missing tool results")
    s.wait("+ Show details")
    row = next(i for i, line in enumerate(s.screen.text().splitlines()) if "+ Show details" in line) + 1
    s.send(f"\x1b[<0;7;{row}M\x1b[<0;7;{row}m")
    s.wait("− Hide details", absent="+ Show details")
    s.exit()


def interrupt(f):
    s = f.start()
    s.command("hold", "INTERRUPT_PART")
    s.send(ESC)
    s.wait("Conversation interrupted")
    s.draft("draft survives")
    s.wait("draft survives")
    s.send("\x03")
    s.wait("alpha", absent="draft survives")
    s.exit()


def retry_interrupt(f):
    with f.config.open("a") as config:
        config.write("\n[retry]\nbase_delay_ms=30000\nmax_delay_ms=60000\n")
    s = f.start()
    s.command("retry wait", "Retrying request")
    s.wait("esc to interrupt")
    timer = re.search(r"Retrying request \(([^•]+) • esc to interrupt\)", s.screen.text()).group(1)
    s.pump(1.2)
    s.check("Retrying request (" + timer + " • esc to interrupt)" in s.screen.text(),
            "Retry wait advanced the activity timer")
    start = time.monotonic()
    s.send(ESC)
    s.wait("Conversation interrupted", absent="Retrying request", timeout=2)
    s.check(time.monotonic() - start < 2, "Esc did not cancel retry promptly")
    s.check(len(f.mock.requests) == 1, "Cancelled retry sent another request")
    s.exit()
    s = f.start("--resume")
    s.send("\r")
    s.wait("retry wait", absent="── Resume ──")
    s.command("continue after cancellation", "RETRY_RESUMED")
    s.check(len(f.mock.requests) == 2, "Resume repeated the failed attempt")
    s.exit()


def ask(f):
    s = f.start()
    s.command("ask questions", "1 of 2")
    s.wait("Which implementation?")
    s.send("\t")
    s.draft("discard this note")
    s.send(ESC)
    s.wait("tab add note", absent="discard this note")
    s.send("\t")
    s.draft("keep it small")
    s.send("\x0e")
    s.wait("2 of 2")
    s.send("\r")
    s.wait("Submit anyway?")
    s.send(ESC)
    s.wait("1 of 2")
    s.wait("keep it small")
    s.send("\r")
    s.wait("2 of 2")
    s.draft("free text answer")
    s.send("\r")
    s.wait("ASK_DONE")
    results = [m["content"] for m in f.mock.requests[-1]["messages"] if m["role"] == "tool"]
    response = json.loads(results[0])
    s.check(response == {"answers": {
        "plan": {"answers": ["Small change (Recommended)", "user_note: keep it small"]},
        "notes": {"answers": ["user_note: free text answer"]}}}, "Incorrect Ask answers")
    s.exit()
    s = f.start("--resume")
    s.send("\r")
    s.wait("ASK_DONE", absent="── Resume ──")
    s.wait("Which implementation?")
    s.wait("answer: free text answer")
    s.check(len(f.mock.requests) == 2, "Resume issued a model request")
    s.exit()


def retry_manual(f):
    with f.config.open("a") as config:
        config.write("\n[retry]\nenabled=false\n")
    s = f.start()
    s.command("original task", "/retry retry the failed request")
    s.check(len(f.mock.requests) == 1, "Automatic retry was enabled")
    s.exit()
    s = f.start("--resume")
    s.send("\r")
    s.wait("/retry retry the failed request", absent="── Resume ──")
    s.command("/retry extra", "Usage: /retry")
    s.check(len(f.mock.requests) == 1, "Invalid retry arguments issued a request")
    s.command("/retry", "MANUAL_RECOVERED")
    s.check(len(f.mock.requests) == 2, "Manual retry issued extra requests")
    s.check(f.mock.requests[0]["messages"] == f.mock.requests[1]["messages"],
            "Retry changed context or added a user message")
    s.command("/retry", "No failed request to retry.")
    s.check(len(f.mock.requests) == 2, "Retry replayed a successful request")
    s.exit()


def ask_killed(f):
    s = f.start()
    s.command("ask before crash", "enter answer")
    os.killpg(s.process.pid, signal.SIGKILL)
    s.process.wait(timeout=3)
    resumed = f.start("--resume")
    resumed.send("\r")
    resumed.wait("ask before crash", absent="── Resume ──")
    resumed.command("continue after crash", "ASK_CRASH_RECOVERED")
    results = [m["content"] for m in f.mock.requests[-1]["messages"] if m["role"] == "tool"]
    resumed.check(results == ["No result provided"], "Pending Ask was answered or rerun after crash")
    resumed.check(len(f.mock.requests) == 2, "Resume reran the pending Ask")
    resumed.exit()


def ask_cancelled(f):
    s = f.start()
    s.command("ask then cancel", "enter answer")
    s.send(ESC)
    s.wait("Questions 0/1 answered (interrupted)")
    s.wait("What should we consider? (unanswered)")
    s.exit()
    resumed = f.start("--resume")
    resumed.send("\r")
    resumed.wait("Questions 0/1 answered (interrupted)", absent="── Resume ──")
    resumed.check(len(f.mock.requests) == 1, "Cancelled Ask issued another request")
    resumed.exit()


def queue(f):
    s = f.start()
    s.command("hold queue", "QUEUE_HOLD")
    s.draft("follow one")
    s.send("\t")
    s.wait("Queued follow-up inputs")
    s.draft("follow two")
    s.send("\t")
    s.wait("follow two")
    s.draft("steer first")
    s.send("\r")
    s.wait("steer first")
    s.check(len(f.mock.requests) == 1, "Queue sent before the active reply settled")
    f.mock.replies[0].release.set()
    s.wait("QUEUE_LAST")
    users = [[message_text(m) for m in r["messages"] if m["role"] == "user"] for r in f.mock.requests]
    s.check(len(users) == 4 and users[1][-1] == "steer first" and
            users[2][-1] == "follow one" and users[3][-1] == "follow two", "Wrong queue order: " + repr(users))
    s.exit()


def queue_hold(f):
    (f.cwd / "note.txt").write_text("hello\n", encoding="utf-8")
    with f.config.open("a") as config:
        config.write("\n[retry]\nenabled=false\n")
    s = f.start()
    s.draft("/queue")
    s.wait("No matching commands")
    s.check("/queue " not in s.screen.text() and "Resume the paused input queue" not in s.screen.text(),
            "Unpaused queue listed /queue in / menu")
    s.send("\x03")
    s.wait("alpha", absent="No matching commands")
    s.command("start task", "HOLD_BEFORE_FAIL")
    s.draft("queued next")
    s.send("\t")
    s.wait("Queued follow-up inputs")
    s.wait("queued next")
    s.check(len(f.mock.requests) == 1, "Queued message sent before active turn finished")
    f.mock.replies[0].release.set()
    s.wait("queue paused after a failed turn")
    s.wait("/queue resume")
    s.pump(0.2)
    s.check(len(f.mock.requests) == 2, "Failed turn dequeued the held message")
    s.command("/queue resume", "RESUMED_NEXT")
    s.wait("RESUMED_NEXT", absent="queue paused after a failed turn")
    users = [[message_text(m) for m in r["messages"] if m["role"] == "user"] for r in f.mock.requests]
    s.check(len(users) == 3 and users[2][-1] == "queued next", "Wrong resumed queue requests: " + repr(users))
    s.exit()


def paste(f):
    s = f.start()
    payload = "paste first\nsecond line\nthird line\n" + "long text " * 100
    s.draft(payload)
    s.wait("Pasted")
    s.send("\r")
    s.wait("PASTE_DONE")
    s.check(message_text(f.mock.requests[0]["messages"][-1]) == payload, "Paste payload changed")
    s.exit()


def cjk(f):
    s = f.start()
    for char in "测试中文输入":
        s.send(char)
        s.pump(0.035)
    s.wait("测试中文输入")
    s.send("\r")
    s.wait("中文回答完成")
    s.check(message_text(f.mock.requests[0]["messages"][-1]) == "测试中文输入", "CJK input changed")
    s.exit()


def resize(f):
    s = f.start()
    s.draft("resize draft")
    for columns, rows in [(50, 16), (120, 32), (80, 24)]:
        s.resize(columns, rows)
        s.pump(0.15)
        s.wait("resize draft")
        s.wait("alpha")
        s.check(any("─" * 20 in line for line in s.screen.text().splitlines()), "Composer rule missing after resize")
    s.send("\x03")
    s.wait("alpha", absent="resize draft")
    s.exit()


def viewport_reflow(f):
    s = f.start()
    s.command("reflow", "STREAM_HEAD")
    for columns, rows in [(40, 32), (100, 32), (60, 28)]:
        s.resize(columns, rows)
        s.pump(0.3)
        s.wait("STREAM_HEAD")
        s.check(s.screen.text().count("STREAM_HEAD") == 1, "Duplicated stream during resize")
        s.check(s.screen.text().count("中") == 12, "Torn CJK stream during resize")
    f.mock.replies[0].release.set()
    s.wait("STREAM_END")
    for columns in [40, 100, 60]:
        s.resize(columns, 32)
        s.pump(0.3)
        s.wait("STREAM_END")
        s.check(s.screen.text().count("STREAM_HEAD") == 1, "Duplicated finalized history")
        s.check(s.screen.text().count("STREAM_END") == 1, "Duplicated final stream tail")
        s.check(s.screen.text().count("中") == 12, "Lost finalized CJK history")
    s.draft("safe draft")
    for fragment in ["\x1b]11;", "rgb:ff/ff/ff", "\x1b\\", "!"]:
        s.send(fragment)
    s.wait("safe draft!")
    s.send("\x03")
    s.send("\x0f")
    s.wait("── Transcript ")
    s.check(b"\x1b[?1000h" in s.raw, "Pager did not enable mouse capture")
    mouse_copy(s, "STREAM_HEAD")
    s.send("\x1b")
    s.send("q")
    s.wait("alpha", absent="── Transcript ")
    s.exit()


def copied_texts(s, start):
    return [base64.b64decode(payload, validate=True).decode("utf-8") for payload in
            re.findall(rb"\x1b\]52;c;([A-Za-z0-9+/=]*)\x1b\\", bytes(s.raw[start:]))]


def mouse_copy(s, text, enabled=True):
    s.wait(text)
    s.pump(0.15)
    row, line = next((row, "".join(cells)) for row, cells in enumerate(s.screen.cells)
                     if text in "".join(cells))
    column = line.index(text)
    start = len(s.raw)
    s.send(f"\x1b[<0;{column + 1};{row + 1}M")
    s.pump(0.1)
    s.check(b"\x1b]52;" not in s.raw[start:], "Mouse press copied before release")
    s.send(f"\x1b[<32;{column + 1 + len(text) // 2};{row + 1}M")
    s.pump(0.15)
    s.check(b"\x1b]52;" not in s.raw[start:], "Mouse drag copied before release")
    release = f"\x1b[<0;{column + 1 + len(text)};{row + 1}m"
    s.send(release)
    s.pump(0.15)
    expected = [text] if enabled else []
    s.check(copied_texts(s, start) == expected, "Release did not copy the selected text exactly once")
    s.send(release)
    s.pump(0.15)
    s.check(copied_texts(s, start) == expected, "Repeated release or redraw copied again")
    if enabled:
        s.wait("chars to clipboard")
    else:
        s.check("chars to clipboard" not in s.screen.text(), "Disabled automatic copy showed a hint")
    return start


def selection_copy(f):
    for args in [(), ("--no-alt-screen",)]:
        s = f.start(*args)
        s.command("copy mouse gesture", "COPY_ON_RELEASE")
        if args:
            s.send("\x0f")
            s.wait("── Transcript ")
        start = mouse_copy(s, "COPY_ON_RELEASE")
        s.wait("── Transcript " if args else "alpha", absent="chars to clipboard")
        s.check(copied_texts(s, start) == ["COPY_ON_RELEASE"], "Hint expiry copied again")
        s.send(ESC)
        s.pump(0.1)
        if args:
            s.send("q")
            s.wait("alpha", absent="── Transcript ")
        s.exit()


def selection_code(f):
    s = f.start()
    s.command("copy code block", "CODE_OUTRO")
    s.pump(0.15)

    def drag(top, bottom, start_col=0):
        start = len(s.raw)
        s.send(f"\x1b[<0;{start_col + 1};{top + 1}M")
        s.pump(0.08)
        s.send(f"\x1b[<0;100;{bottom + 1}m")
        s.pump(0.15)
        copies = copied_texts(s, start)
        s.check(len(copies) == 1, "Expected 1 OSC 52 copy, got %d" % len(copies))
        s.send(ESC)
        s.pump(0.1)
        return copies[0]

    intro, _ = find_cell(s, "CODE_INTRO")
    first, column = find_cell(s, "let first = 1;")
    outro, _ = find_cell(s, "CODE_OUTRO")
    mixed = drag(intro, outro)
    s.check(mixed == "• CODE_INTRO\n\n```rust\nlet first = 1;\nlet second = 2;\n```\n\n  CODE_OUTRO",
            "Mixed selection copied %r" % mixed)
    code = drag(first, first + 1, column - 2)
    s.check(code == "let first = 1;\nlet second = 2;", "Code-only selection copied %r" % code)
    s.exit()


def selection_copy_config(f):
    f.config.write_text(f.config.read_text() + "\n[tui]\ncopy_on_select = false\n")
    s = f.start()
    s.command("COPY_CONFIG_SESSION", "COPY_CONFIG_TEXT")
    start = mouse_copy(s, "COPY_CONFIG_TEXT", enabled=False)
    s.send("\r")
    s.wait("chars to clipboard")
    s.check(copied_texts(s, start) == ["COPY_CONFIG_TEXT"], "Explicit copy failed with automatic copy disabled")
    s.send(ESC)
    s.pump(0.1)
    f.config.write_text(f.config.read_text().replace("copy_on_select = false", "copy_on_select = true"))
    s.command("/reload", "Reloaded")
    mouse_copy(s, "COPY_CONFIG_TEXT")
    s.send(ESC)
    s.pump(0.1)
    s.command("/new", "New session started")
    s.wait("Tiechui  v", absent="COPY_CONFIG_TEXT")
    s.command("new copy session", "COPY_NEW_TEXT")
    mouse_copy(s, "COPY_NEW_TEXT")
    s.send(ESC)
    s.pump(0.1)
    s.command("/resume", "── Resume ──")
    s.send("COPY_CONFIG_SESSION")
    s.wait("COPY_CONFIG_SESSION")
    s.send("\r")
    s.wait("COPY_CONFIG_TEXT", absent="── Resume ──")
    mouse_copy(s, "COPY_CONFIG_TEXT")
    s.send(ESC)
    s.pump(0.1)
    f.config.write_text(f.config.read_text().replace("copy_on_select = true", "copy_on_select = false"))
    s.command("/reload", "Reloaded")
    mouse_copy(s, "COPY_CONFIG_TEXT", enabled=False)
    s.send(ESC)
    s.pump(0.1)
    s.exit()


def find_cell(s, needle):
    for row, cells in enumerate(s.screen.cells):
        line = "".join(cells)
        if needle in line:
            return row, line.index(needle)
    s.check(False, "Text not found on screen: %r" % needle)


def assert_scroll_rows(s, text, lo, hi):
    pos = -1
    for n in range(lo, hi + 1):
        marker = "SCROLL_ROW_%02d_END" % n
        nxt = text.find(marker, pos + 1)
        s.check(nxt > pos, "Missing or out-of-order %s in %d..%d copy: %r" % (marker, lo, hi, text))
        pos = nxt


def assert_no_follow_text(s, text, context):
    for forbidden in FOLLOW_NOISE:
        s.check(forbidden not in text, "Follow text %r leaked into %s" % (forbidden, context))


def visible_scroll_rows(s):
    return [(r, "".join(cells).rstrip()) for r, cells in enumerate(s.screen.cells)
            if "SCROLL_ROW_" in "".join(cells)]


def selection_scroll(f):
    s = f.start()
    s.command("long scroll reply", "SCROLL_ROW_59_END")
    s.pump(0.15)

    row59, col59 = find_cell(s, "SCROLL_ROW_59_END")
    end_col59 = col59 + 1 + len("SCROLL_ROW_59_END")
    start = len(s.raw)
    s.send(f"\x1b[<0;{end_col59};{row59 + 1}M")
    s.pump(0.08)
    for _ in range(10):
        s.send(f"\x1b[<64;{end_col59};{row59 + 1}M")
        s.pump(0.04)
    s.wait("SCROLL_ROW_", absent="SCROLL_ROW_59_END")
    s.pump(0.25)
    s.check("SCROLL_ROW_59_END" not in s.screen.text(),
            "Bottom-row wheel scroll auto-scrolled back to bottom")
    assert_no_follow_text(s, s.screen.text(), "screen during wheel drag selection")
    s.check(b"\x1b]52;" not in s.raw[start:], "Wheel drag emitted OSC 52 before release")
    row_top, col_top = next(
        (r, "".join(cells).index("SCROLL_ROW_"))
        for r, cells in enumerate(s.screen.cells)
        if "SCROLL_ROW_" in "".join(cells)
    )
    top_marker = "".join(s.screen.cells[row_top])[col_top:col_top + len("SCROLL_ROW_00_END")]
    top_idx = int(top_marker.split("_")[2])
    s.send(f"\x1b[<0;{col_top + 1};{row_top + 1}m")
    s.pump(0.15)
    copies = copied_texts(s, start)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after wheel drag, got %d" % len(copies))
    assert_scroll_rows(s, copies[0], top_idx, 59)
    assert_no_follow_text(s, copies[0], "wheel drag copy")

    during_sel = visible_scroll_rows(s)
    s.send(ESC)
    wait_pill(s, " ↓ Back to bottom · esc ")
    s.check(visible_scroll_rows(s) == during_sel, "Showing follow pill after clearing selection shifted rows")
    s.send(ESC)
    s.wait("SCROLL_ROW_59_END", absent="Back to bottom")

    row59, col59 = find_cell(s, "SCROLL_ROW_59_END")
    start = len(s.raw)
    s.send(f"\x1b[<0;{col59 + 1 + len('SCROLL_ROW_59_END')};{row59 + 1}M")
    s.pump(0.05)
    s.send("\x1b[<32;1;1M")
    s.wait("SCROLL_ROW_00_END")
    assert_no_follow_text(s, s.screen.text(), "screen during top auto-scroll selection")
    s.check(b"\x1b]52;" not in s.raw[start:], "Top edge auto-scroll emitted OSC 52 before release")
    s.send("\x1b[<0;1;1m")
    s.pump(0.15)
    copies = copied_texts(s, start)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after top auto-scroll, got %d" % len(copies))
    assert_scroll_rows(s, copies[0], 0, 59)
    assert_no_follow_text(s, copies[0], "top auto-scroll copy")

    s.send(ESC)
    s.wait("SCROLL_ROW_00_END")
    wait_pill(s, " ↓ Back to bottom · esc ")
    before_sel = visible_scroll_rows(s)
    row01, col01 = find_cell(s, "SCROLL_ROW_01_END")
    start = len(s.raw)
    s.send(f"\x1b[<0;{col01 + 1};{row01 + 1}M")
    s.wait("SCROLL_ROW_00_END", absent="Back to bottom")
    s.check(visible_scroll_rows(s) == before_sel, "Hiding follow pill on selection press shifted rows")
    s.send(f"\x1b[<32;5;{s.screen.rows - 1}M")
    s.wait("SCROLL_ROW_59_END")
    s.check(b"\x1b]52;" not in s.raw[start:], "Bottom edge auto-scroll emitted OSC 52 before release")
    s.send(f"\x1b[<0;5;{s.screen.rows - 1}m")
    s.pump(0.15)
    copies = copied_texts(s, start)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after bottom auto-scroll, got %d" % len(copies))
    assert_scroll_rows(s, copies[0], 1, 59)
    assert_no_follow_text(s, copies[0], "bottom auto-scroll copy")
    s.check("alpha" not in copies[0], "Bottom chrome leaked into bottom auto-scroll copy")

    s.send(ESC)
    s.pump(0.05)
    row56, col56 = find_cell(s, "SCROLL_ROW_56_END")
    s.send(f"\x1b[<0;{col56 + 1};{row56 + 1}M")
    s.send(f"\x1b[<32;{col56 + 8};{row56 + 1}M")
    s.send(f"\x1b[<0;{col56 + 1 + len('SCROLL_ROW_56_END')};{row56 + 1}m")
    s.wait("chars to clipboard")
    after_release = len(s.raw)
    s.send("\x1b<")
    s.wait("SCROLL_ROW_00_END")
    assert_no_follow_text(s, s.screen.text(), "screen during selection Alt+<")
    s.send("\x1b>")
    s.wait("SCROLL_ROW_59_END")
    for seq in ["\x1b[<64;10;10M", "\x1b[<65;10;10M", "\x1b[5~", "\x1b[6~", "\x1b[1;5F", "\x1b[1;5H"]:
        s.send(seq)
        s.pump(0.1)
    s.wait("SCROLL_ROW_00_END")
    s.check(not copied_texts(s, after_release), "Scrolling after release emitted duplicate OSC 52")
    row02, col02 = find_cell(s, "SCROLL_ROW_02_END")
    s.send(f"\x1b[<4;{col02 + 1};{row02 + 1}M")
    s.pump(0.08)
    s.check(not copied_texts(s, after_release), "Shift+Click press emitted OSC 52 before release")
    s.send(f"\x1b[<4;{col02 + 1};{row02 + 1}m")
    s.pump(0.15)
    copies = copied_texts(s, after_release)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after Shift+Click release, got %d" % len(copies))
    s.check(copies[0].startswith("SCROLL_ROW_02_END") and copies[0].endswith("SCROLL_ROW_56_END"),
            "Shift+Click extension bounds mismatch: " + repr(copies[0]))
    assert_scroll_rows(s, copies[0], 2, 56)
    assert_no_follow_text(s, copies[0], "Shift+Click copy")

    s.send(ESC)
    s.pump(0.05)
    s.send(ESC)
    s.wait("SCROLL_ROW_59_END", absent="Back to bottom")
    s.send("\x0f")
    s.wait("── Transcript ")
    s.wait("SCROLL_ROW_59_END")

    p_row58, p_col58 = find_cell(s, "SCROLL_ROW_58_END")
    start = len(s.raw)
    s.send(f"\x1b[<0;{p_col58 + 1 + len('SCROLL_ROW_58_END')};{p_row58 + 1}M")
    s.pump(0.05)
    s.send("\x1b[<32;10;1M")
    s.wait("SCROLL_ROW_00_END")
    s.check(b"\x1b]52;" not in s.raw[start:], "Ctrl+O top drag emitted OSC 52 before release")
    s.send("\x1b[<0;10;1m")
    s.pump(0.15)
    copies = copied_texts(s, start)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after Ctrl+O top drag, got %d" % len(copies))
    assert_scroll_rows(s, copies[0], 0, 58)
    for forbidden in ("── Transcript ", "%", "to scroll", "to quit"):
        s.check(forbidden not in copies[0], "Ctrl+O chrome %r leaked into copy" % forbidden)

    s.send(ESC)
    s.pump(0.1)
    s.check("── Transcript " in s.screen.text(), "First Esc closed Ctrl+O before clearing selection")
    p_row01, p_col01 = find_cell(s, "SCROLL_ROW_01_END")
    start = len(s.raw)
    s.send(f"\x1b[<0;{p_col01 + 1};{p_row01 + 1}M")
    s.pump(0.05)
    s.send(f"\x1b[<32;10;{s.screen.rows - 2}M")
    s.wait("SCROLL_ROW_59_END")
    s.check(b"\x1b]52;" not in s.raw[start:], "Ctrl+O bottom drag emitted OSC 52 before release")
    s.send(f"\x1b[<0;10;{s.screen.rows - 2}m")
    s.pump(0.15)
    copies = copied_texts(s, start)
    s.check(len(copies) == 1, "Expected 1 OSC 52 copy after Ctrl+O bottom drag, got %d" % len(copies))
    assert_scroll_rows(s, copies[0], 1, 59)
    for forbidden in ("── Transcript ", "%", "to scroll", "to quit"):
        s.check(forbidden not in copies[0], "Ctrl+O chrome %r leaked into bottom drag copy" % forbidden)

    s.send(ESC)
    s.pump(0.1)
    s.check("── Transcript " in s.screen.text(), "First Esc closed Ctrl+O instead of clearing selection")
    s.send(ESC)
    s.wait("alpha", absent="── Transcript ")
    s.exit()


def ctrl_enter_send(f):
    ctrl_enter = ESC + "[13;5u"
    (f.cwd / "notes target.txt").write_text("NOTES_FILE\n")
    (f.cwd / "sample.txt").write_text("SAMPLE_BODY\n")
    f.config.write_text(
        f.config.read_text()
        + '\n[tui.status_line]\nitems = ["model", "run-state"]\n'
        + '[[permissions.rules]]\nsurface = "*"\npattern = "*"\naction = "allow"\n'
    )
    s = f.start()
    s.wait("Ready")

    s.draft("IDLE_MAIN_PROMPT")
    s.wait("› IDLE_MAIN_PROMPT")
    s.send(ctrl_enter)
    s.wait("IDLE_MAIN_DONE")
    s.wait("Ready")
    s.check(message_text(f.mock.requests[0]["messages"][-1]) == "IDLE_MAIN_PROMPT",
            "Idle Ctrl+Enter did not send main prompt")

    s.command("/btw", "Ask a follow-up question")
    s.draft("IDLE_SIDE_PROMPT")
    s.wait("› IDLE_SIDE_PROMPT")
    s.send(ctrl_enter)
    s.wait("SIDE_HOLD")
    s.draft("SIDE_BUSY_KEEP")
    s.wait("SIDE_BUSY_KEEP")
    s.send(ctrl_enter)
    s.wait("Side reply is still running")
    s.check("SIDE_BUSY_KEEP" in s.screen.text(), "Busy /btw Ctrl+Enter lost draft")
    s.check(len(f.mock.requests) == 2, "Busy /btw Ctrl+Enter issued another request")
    s.send("\x03")
    f.mock.replies[1].release.set()
    s.wait("IDLE_SIDE_DONE")
    s.send("\x1f")
    s.wait("ctrl+/ for side", absent="── Side ──")

    s.command("SLOW_ONE", "HOLD_ONE")
    s.send(ctrl_enter)
    s.pump(0.2)
    s.check("Conversation interrupted" not in s.screen.text() and len(f.mock.requests) == 3,
            "Empty composer + empty queue Ctrl+Enter interrupted the running turn")

    s.draft("LITERAL_AT @notes")
    s.wait("notes target.txt")
    s.wait("› LITERAL_AT @notes")
    copy_start = mouse_copy(s, "HOLD_ONE")
    s.send(ctrl_enter)
    s.wait("HOLD_TWO")
    s.check(copied_texts(s, copy_start) == ["HOLD_ONE"],
            "Ctrl+Enter re-copied active selection instead of clearing and sending")
    s.check("Conversation interrupted" in s.screen.text(),
            "Ctrl+Enter with draft did not interrupt the active turn")
    s.check(message_text(f.mock.requests[3]["messages"][-1]) == "LITERAL_AT @notes",
            "Ctrl+Enter completed @mention instead of sending literal draft: "
            + repr(f.mock.requests[3]["messages"][-1]))

    s.draft("!echo IMMEDIATE_SHELL")
    s.wait("! echo IMMEDIATE_SHELL")
    s.send(ctrl_enter)
    s.wait("IMMEDIATE_SHELL", absent="esc to interrupt")
    s.wait("Ready")
    s.check(len(f.mock.requests) == 4, "Immediate !command issued an extra model request")

    s.draft("START_SLOW_TOOL")
    s.send("\r")
    s.wait("sleep 10")
    s.wait("esc to interrupt")
    s.draft("M1_FIRST")
    s.send("\r")
    s.wait("Messages to be submitted after next tool call")
    s.wait("M1_FIRST")
    s.draft("M2_SECOND")
    s.send("\r")
    s.wait("M2_SECOND")
    s.draft("DRAFT_KEEP")
    s.wait("› DRAFT_KEEP")
    s.check(len(f.mock.requests) == 5, "Queued steering fired before slow tool ended")

    s.send(ctrl_enter)
    s.wait("M1_AFTER_TOOL_HOLD")
    s.wait("Queued follow-up inputs")
    s.check("M2_SECOND" in s.screen.text(), "M2 was not retained in follow-up queue")
    s.check("Messages to be submitted after next tool call" not in s.screen.text(),
            "Remaining steering item was not demoted to follow-up")
    s.check("› DRAFT_KEEP" in s.screen.text(), "Ctrl+Enter with non-empty queue modified draft")
    s.check(len(f.mock.requests) == 7, "Expected M1 initial + M1 post-tool requests only")
    for idx in (5, 6):
        payload = json.dumps(f.mock.requests[idx])
        s.check("M1_FIRST" in payload and "M2_SECOND" not in payload and "DRAFT_KEEP" not in payload,
                "Unexpected messages in M1 request %d: %s" % (idx, payload))

    f.mock.replies[6].release.set()
    s.wait("M2_COMPLETE", absent="Queued follow-up inputs")
    s.wait("Ready")
    s.check("› DRAFT_KEEP" in s.screen.text(), "Draft disappeared after queued turns finished")
    s.check(message_text(f.mock.requests[7]["messages"][-1]) == "M2_SECOND",
            "M2 did not run after M1 finished")
    s.check(all("DRAFT_KEEP" not in json.dumps(r) for r in f.mock.requests),
            "Unsent composer draft leaked into provider requests")

    s.send("\x03")
    s.wait("Ready", absent="DRAFT_KEEP")
    s.exit()


def theme(f):
    s = f.start()
    s.wait("alpha")
    s.command("theme history", "THEME_HISTORY")
    s.pump(0.2)
    # The status line keeps terminal palette colors; the picker's code sample follows the theme.
    def sample_style():
        matches = re.findall(rb"\x1b\[([0-9;]+)m[^\x1b\r\n]*greet", bytes(s.raw))
        s.check(bool(matches), "Theme sample style missing")
        return matches[-1]
    start = len(s.raw)
    s.command("/theme", "Select Syntax Theme")
    s.pump(0.3)
    original = sample_style()
    s.send("\x1b[B\x1b[B\x1b[B")  # Past both Catppuccin themes, one of which is automatic.
    s.pump(0.3)
    s.check(sample_style() != original, "Theme preview did not update sample colors")
    s.send("\x1b[A\x1b[B")
    s.pump(0.3)
    s.send("\x1b")
    s.wait("alpha", absent="Select Syntax Theme")
    s.pump(0.3)
    s.check("theme =" not in f.config.read_text(), "Cancel saved the preview")
    s.check(b"\x1b[3J" not in s.raw[start:], "Theme preview or cancel erased scrollback")
    s.command("/theme", "Select Syntax Theme")
    s.pump(0.3)
    s.check(sample_style() == original, "Cancel did not restore theme colors")
    s.send("\x1b[B\r")
    s.wait("alpha", absent="Select Syntax Theme")
    s.pump(0.3)
    s.check('theme = "Catppuccin Latte"' in f.config.read_text(), "Selected theme was not saved")
    s.check(b"\x1b[3J" not in s.raw[start:], "Saving a theme erased scrollback")
    if s.screen.saved is None:
        s.check(b"THEME_HISTORY" not in s.raw[start:], "Theme picker reprinted committed history")
    else:
        s.check(s.screen.text().count("THEME_HISTORY") == 1, "Theme picker lost or duplicated visible history")
    s.command("/reload", "Reloaded")
    s.command("/theme", "› Catppuccin Latte")
    s.send("\x1b")
    s.wait("alpha", absent="Select Syntax Theme")
    s.exit()


def resume_list_row(s, title):
    for row, cells in enumerate(s.screen.cells):
        left = "".join(cells).split("│", 1)[0].lstrip()
        if left.startswith("› "):
            left = left[2:]
        if left.startswith(title):
            return row
    return None


def resume_order(s, first, second):
    a, b = resume_list_row(s, first), resume_list_row(s, second)
    return a is not None and b is not None and a < b


def resume(f):
    alias = f.root / "linked-work"
    alias.symlink_to(f.cwd, target_is_directory=True)
    other = f.root / "other-proj"
    other.mkdir()
    f.cli("exec", "--cwd", str(alias), "RESUME_ALPHA")
    alpha_id = json.loads(next(f.home.rglob("*.jsonl")).read_text().splitlines()[0])["id"]
    f.cli("exec", "RESUME_BETA")
    f.cli("exec", "--cwd", str(other), "OTHER_FOLDER_PROMPT")
    f.cli("exec", "--cwd", str(alias), "--resume", alpha_id, "ALPHA_SECOND_PROMPT")
    before = {p: p.read_bytes() for p in f.home.rglob("*.jsonl")}

    s = f.start("--cwd", str(alias), "--resume", columns=114, rows=30)
    s.check(any(json.loads(data.splitlines()[0])["cwd"] == str(alias) for data in before.values()),
            "Session header lost the lexical cwd")
    s.wait("RESUME_ALPHA")
    s.wait("RESUME_BETA")
    s.wait("2 turns")
    s.wait("1. RESUME_ALPHA")
    s.wait("2. ALPHA_SECOND_PROMPT")
    s.wait("• ALPHA_HISTORY")
    s.wait("ctrl+t to view full conversation")

    text = s.screen.text()
    s.check("●" not in text and "○" not in text, "Legacy radio bullets appeared in /resume")
    s.check("creat..." not in text and "creat…" not in text, "Truncated created label appeared in /resume")
    s.check("ALPHA_TURN1_LINE_00" not in text, "Right pane showed older turn body instead of latest reply summary")
    search_row, search_col = find_cell(s, "type to filter…")
    s.check(all((s.screen.attrs[search_row][search_col + i] & SGR_REVERSE) == 0
                for i in range(len("type to filter…"))),
            "Empty search placeholder had reversed cursor highlight")

    header_line = "".join(s.screen.cells[1]).rstrip()
    s.check(header_line.endswith("Scope This folder  All    Sort Updated  Created") and len(header_line) == 112,
            "Unexpected /resume toolbar margin: %r" % (header_line,))
    r_alpha = resume_list_row(s, "RESUME_ALPHA")
    r_beta = resume_list_row(s, "RESUME_BETA")
    s.check(r_alpha is not None and r_beta == r_alpha + 1,
            "Left session list is not compact single-line: alpha=%r beta=%r" % (r_alpha, r_beta))
    alpha_line = "".join(s.screen.cells[r_alpha])
    bar_col = alpha_line.index("│")
    s.check(bar_col == 114 * 42 // 100 and alpha_line[:bar_col].endswith("now  ")
            and alpha_line[bar_col:].startswith("│  "),
            "Unexpected split/right-alignment on list row: %r" % (alpha_line,))

    mouse_click(s, r_beta, 8)
    s.wait("› RESUME_BETA")
    s.wait("1. RESUME_BETA")
    s.wait("• BETA_HISTORY")
    s.wait("1 turn")

    this_col = header_line.index("This folder")
    all_col = header_line.index("All")
    updated_col = header_line.index("Updated")
    created_col = header_line.index("Created")

    mouse_click(s, 1, all_col)
    s.wait("all folders")
    s.wait("OTHER_FOLDER_PROMPT")
    s.wait("other-proj")

    mouse_click(s, 1, this_col)
    s.wait("linked-work", absent="OTHER_FOLDER_PROMPT")

    mouse_click(s, 1, created_col)
    s.wait_until(lambda: resume_order(s, "RESUME_BETA", "RESUME_ALPHA"), "Created sort order")
    s.check((s.screen.attrs[1][created_col] & SGR_BOLD) != 0
            and (s.screen.attrs[1][updated_col] & SGR_BOLD) == 0,
            "Created sort option was not highlighted bold")

    mouse_click(s, 1, updated_col)
    s.wait_until(lambda: resume_order(s, "RESUME_ALPHA", "RESUME_BETA"), "Updated sort order")

    s.send(f"\x1b[<64;10;{r_alpha + 1}M")
    s.wait("› RESUME_ALPHA")
    s.wait("• ALPHA_HISTORY")

    old_beta_row = resume_list_row(s, "RESUME_BETA")
    s.send("\x14")
    s.wait("── Transcript ·")
    s.wait("ALPHA_TURN1_LINE_00")
    s.wait("1 / ")
    mouse_click(s, 1, all_col)
    mouse_double_click(s, old_beta_row, 8)
    s.pump(0.15)
    s.check("── Transcript ·" in s.screen.text(), "Clicking old hit coords misfired inside Ctrl+T view")
    s.send("\x1b[<65;10;6M")
    s.wait("4 / ")
    mouse_copy(s, "ALPHA_TURN1_LINE_05")
    s.send(ESC)
    s.pump(0.1)
    s.check("── Transcript ·" in s.screen.text(), "First Esc closed Ctrl+T instead of clearing selection")
    s.send(ESC)
    s.wait("── Resume ──")
    s.check("linked-work" in "".join(s.screen.cells[0]) and "OTHER_FOLDER_PROMPT" not in s.screen.text(),
            "Old toolbar click inside Ctrl+T changed scope")
    s.check("› RESUME_ALPHA" in s.screen.text() and "ALPHA_HISTORY" in s.screen.text(),
            "Old list click inside Ctrl+T changed selection")

    s.send("ALPHA")
    s.wait("RESUME_ALPHA", absent="RESUME_BETA")
    s.send(ESC)
    s.wait("RESUME_BETA")
    s.send(ESC)
    s.wait("alpha", absent="── Resume ──")
    s.wait("linked-work")
    s.check(all(p.read_bytes() == data for p, data in before.items()), "Browsing modified old history")

    s.command("/resume", "── Resume ──")
    s.wait("RESUME_ALPHA")
    s.wait("RESUME_BETA")
    mouse_double_click(s, resume_list_row(s, "RESUME_ALPHA"), 8)
    s.wait("ALPHA_HISTORY", absent="── Resume ──")
    s.wait("linked-work")
    s.command("continue resumed", "RESUMED_DONE")
    s.check("ALPHA_HISTORY" in json.dumps(f.mock.requests[-1]["messages"]), "Resumed history absent from request")
    s.exit()

    startup = f.start("--resume", columns=114, rows=30)
    startup.wait("RESUME_ALPHA")
    startup.wait("RESUME_BETA")
    mouse_double_click(startup, resume_list_row(startup, "RESUME_BETA"), 8)
    startup.wait("BETA_HISTORY", absent="── Resume ──")
    startup.check(len(f.mock.requests) == 5, "Picker made a provider request")
    startup.exit()


def model(f):
    s = f.start()
    s.command("/model", "enter select")
    s.wait("alpha ✓   fixture")
    s.wait("beta      fixture")
    s.send("beta\r")
    s.wait("beta", absent="enter select")
    s.command("use beta", "BETA_DONE")
    s.check(f.mock.requests[-1]["model"] == "beta", "Model selection did not reach provider")
    s.command("/model", "enter select")
    s.send("alpha\r")
    s.wait("alpha", absent="enter select")
    s.command("use alpha", "ALPHA_DONE")
    s.check(f.mock.requests[-1]["model"] == "alpha", "Model did not switch back")
    s.draft("/thinking off")
    s.send("\r")
    s.command("/permissions auto", "Permission mode: auto")
    s.wait("⏵⏵ auto")
    s.exit()
    config = f.config.read_text()
    s.check('model = "fixture/alpha"' in config, "Picked model was not saved")
    s.check('thinking = "off"' in config, "Picked thinking level was not saved")
    s.check('mode = "auto"' in config, "Picked permission mode was not saved")
    s = f.start()
    s.wait("⏵⏵ auto")
    s.exit()


def tool_results(f):
    return "\n".join(str(m["content"]) for m in f.mock.requests[-1]["messages"] if m["role"] == "tool")


def approval(f):
    project = f.cwd / ".agents"
    project.mkdir()
    (project / "config.toml").write_text(
        '[[permissions.rules]]\nsurface="bash"\npattern="*"\naction="ask"\n'
        '[[permissions.rules]]\nsurface="path"\npattern="blocked.secret"\naction="deny"\n'
    )
    f.cli("trust", "allow")
    s = f.start()
    s.command("approval", "Run this command?")
    s.wait("printf")
    s.send("1")
    s.wait("Run this command?")
    # The second command has a distinct marker, so the first prompt cannot satisfy this wait.
    s.wait("DENIED_SIDE_EFFECT")
    s.send("\x1b[A\r")  # Wrap to the final choice: deny with reason.
    s.wait("Tell the agent what to do instead")
    s.draft("keep the fixture safe")
    s.send("\r")
    s.wait("APPROVAL_DONE")
    s.check("keep the fixture safe" in tool_results(f), "Denial reason did not reach provider")
    s.check((f.cwd / "allowed.txt").read_text() == "approved", "Allow once did not execute")
    s.check(not (f.cwd / "denied.txt").exists(), "Denied command executed")
    s.exit()
    yolo = f.start("--yolo")
    yolo.wait("⏵⏵ yolo")
    yolo.command("yolo approval", "YOLO_DONE")
    for prompt in (b"Run this command?", b"Apply these edits?", b"Allow this operation?"):
        yolo.check(prompt not in yolo.raw, "Yolo mode opened an approval prompt")
    yolo.check((f.cwd / ".env").read_text() == "SECRET=yolo\n", "Yolo protected write did not execute")
    yolo.check((f.cwd / "yolo-bash.txt").read_text() == "yolo-bash", "Yolo ask command did not execute")
    yolo.check(not (f.cwd / "blocked.secret").exists(), "Yolo executed a denied write")
    yolo.check("Denied by policy" in tool_results(f), "Policy denial did not reach provider")
    yolo.exit()
    yolo.check("mode =" not in f.config.read_text(), "--yolo modified user config.toml")


def consent(f):
    project = f.cwd / ".agents"
    project.mkdir()
    (project / "hooks.json").write_text(json.dumps({"hooks": {"Stop": [{"hooks": [
        {"type": "command", "command": "printf reviewed"}]}]}}))
    decisions = f.home / "trust.json"
    approvals = f.home / "hooks-trust.json"
    s = Session(f)
    s.wait("Trust this folder?")
    s.exit()
    s.check(not decisions.exists(), "Quitting saved a trust decision")
    s = Session(f)
    s.wait("Trust this folder?")
    s.send("\r")
    s.wait("Hooks need review")
    s.wait("Stop: printf reviewed")
    s.send("\x1b[B\r")  # Continue without approving.
    s.wait("alpha", absent="Hooks need review")
    s.exit()
    s.check(json.loads(decisions.read_text()) == {str(f.cwd.resolve()): True}, "Trust was not saved")
    s.check(not approvals.exists(), "Skipping approved hooks")
    s = Session(f)
    s.wait("Hooks need review")
    s.check("Trust this folder?" not in s.screen.text(), "Saved trust asked again")
    s.send("\r")
    s.wait("alpha", absent="Hooks need review")
    s.exit()
    listed = json.loads(f.cli("hooks", "list", "--json").stdout)
    s.check(listed["hooks"][0]["enabled"], "Approval did not enable the hook")
    f.start().exit()
    decisions.unlink()
    approvals.unlink()
    s = Session(f)
    s.wait("Trust this folder?")
    s.send("\x1b[B\r")  # Continue without project settings: nothing left for hooks to ask.
    s.wait("alpha", absent="Trust this folder?")
    s.check("Hooks need review" not in s.screen.text(), "Untrusted project asked about hooks")
    s.exit()
    s.check(json.loads(decisions.read_text()) == {str(f.cwd.resolve()): False}, "Denial was not saved")


def setup(f):
    f.providers.unlink()
    f.config.write_text("# preserve this comment\n", encoding="utf-8")
    s = Session(f)
    s.wait("Choose the API format")
    s.send("\x1b[B\r")  # OpenAI Chat Completions.
    s.wait("API address")
    s.send("http://127.0.0.1:%d\r" % f.mock.server.server_port)
    s.wait("Paste a key")
    s.send("\x1b[B\r")  # From an environment variable.
    s.wait("Environment variable")
    s.send("TC_PTY_MISSING_KEY\r")
    s.wait("TC_PTY_MISSING_KEY is not set")
    s.send("\x7f" * len("MISSING_KEY") + "FAKE_KEY\r")
    s.wait("2 models at")
    s.send("bt")
    s.wait("1. [ ] beta", absent="alpha")
    s.send(" \x7f\x7f ")  # Check beta, clear the search, check alpha.
    s.wait("2 checked")
    s.wait("2. [x] beta")
    s.send("\r")
    s.wait("Context window")
    s.send("\r")
    s.wait("Max output")
    s.send("\x7f" * 5 + "512\r")
    s.wait("Reasoning")
    s.send("\x1b[B\r")  # No.
    s.wait("/resume past sessions")
    s.exit()
    s.check(f.mock.requests[0]["model"] == "alpha", "The check did not use the first chosen model")
    config = f.config.read_text().splitlines()
    s.check('model = "local/alpha"' in config and "# preserve this comment" in config, "Model not selected")
    providers = f.providers.read_text()
    expected = ('[local]\nwire = "openai-completions"\nbase_url = "http://127.0.0.1:%d"\n'
                'api_key_env = "TC_PTY_FAKE_KEY"\n' % f.mock.server.server_port) + "".join(
        '\n[[local.models]]\nid = "%s"\ncontext_window = 200000\nmax_output = 512\n'
        'reasoning = false\nimages = false\n' % model for model in ["alpha", "beta"])
    s.check(providers == expected, "Unexpected providers.toml:\n" + providers)


def statusline(f):
    s = f.start()
    original = f.config.read_bytes()
    s.command("/statusline", "Configure Status Line")
    s.send("context-remaining\t")
    s.wait("[Icon]")
    s.send(ESC)
    s.wait("alpha", absent="Configure Status Line")
    s.check(f.config.read_bytes() == original, "Cancelled status selection was saved")
    s.command("/statusline", "Configure Status Line")
    s.send("context-remaining\t")
    s.wait("[Icon]")
    s.send("\r")
    s.wait("alpha", absent="Configure Status Line")
    s.command("usage", "USAGE_DONE")
    s.wait("90%")
    s.check(any(chr(code) in s.screen.text() for code in range(0xF240, 0xF245)), "Battery glyph missing")
    s.command("/reload", "Reloaded")
    s.command("/statusline", "Configure Status Line")
    s.send("context-remaining")
    s.wait("[Icon]")
    s.check("# preserve this comment" in f.config.read_text(), "Status save lost config comment")
    s.send(ESC)
    s.wait("alpha", absent="Configure Status Line")
    s.command("/trust", "unknown:")
    s.command("/trust allow", "allowed:")
    s.wait("Applies from the next session.")
    s.exit()


def context(f):
    f.providers.write_text(f.providers.read_text().replace("context_window = 10000", "context_window = 200000"))
    s = f.start()
    s.command("/context", "Session estimate")
    s.check(s.screen.saved is not None, "Context did not enter alternate screen")
    s.check(len(f.mock.requests) == 0, "Opening context sent a probe")
    s.send("i")
    s.send(ESC + "[F")
    s.wait("No request captured")
    s.send(ESC)
    s.wait("Session estimate", absent="· Details")
    s.send(ESC)
    s.wait("›", absent="── Context ")
    s.command("inspect messages", "CONTEXT_DONE")
    before = json.dumps(f.mock.requests, sort_keys=True)
    s.command("/context", "Session estimate")
    s.send("z")
    s.wait("Fit ")
    # Wide sheets name every tab in the title, so each view is told apart by its description.
    for view, description in [("System", "Effective system prompt"), ("Tools", "Tool definitions declared"),
                              ("Injections", "References already counted"), ("Messages", "Current branch messages")]:
        s.send(ESC + "[C")
        s.wait(description)
        if view == "Tools":
            s.send("\r")
            s.wait("Definition")
            s.send(ESC)
            s.wait("Tool definitions declared", absent="Definition")
            s.send(ESC + "[F")
            s.wait("TOTAL")
    s.send("/")
    s.wait("esc clear")
    s.send("assistant\r")
    s.wait("Search: assistant")
    s.send("\r")
    s.wait("CONTEXT_DONE")
    s.send(ESC)
    s.wait("Current branch messages", absent="CONTEXT_DONE")
    s.send(ESC + "[C")
    s.wait("Session estimate")
    s.send("c")
    s.wait("Context · Cache")
    s.send(ESC + "[F")
    s.wait("unattributed")
    s.resize(40, 20)
    s.wait("esc back")
    s.send(ESC)
    s.wait("Context · Overview")
    s.send(ESC)
    s.wait("›", absent="Context · Overview")
    for view in ["system", "tools", "injections", "messages", "cache"]:
        s.command("/context " + view, "Context · " + view.title())
        s.send("\x03")
        s.wait("›", absent="Context · ")
    s.check(json.dumps(f.mock.requests, sort_keys=True) == before, "Inspection changed or added a model request")
    s.exit()


def btw(f):
    s = f.start()
    s.wait("›")
    s.command("MAIN_CONTEXT", "MAIN_RUNNING")
    s.command("/btw SIDE_QUESTION", "SIDE_PARTIAL")
    s.wait("── Side ──")
    s.wait("ctrl+s share")
    s.check(len(f.mock.requests) == 2, "Side request missing")
    side = f.mock.requests[1]
    s.check(bool(side.get("tools")), "Side request is missing tools")
    s.check(not any(tool["function"]["name"] in ("subagent", "create_goal", "compact_history") for tool in side["tools"]), "Side request exposed parent-only tools")
    system = "\n".join(message_text(m) for m in side["messages"] if m["role"] == "system")
    s.check("MAIN_CONTEXT" in system and "<main_instructions>" in system,
            "Side request lacks frozen main snapshot")
    s.draft("SIDE_DRAFT")
    s.send(ESC + "[47;5u")
    s.wait("Side working · ctrl+/ for side")
    f.mock.replies[0].release.set()
    s.wait("MAIN_DONE")
    s.command("/btw REJECT_WHILE_BUSY", "Side reply is still running")
    s.wait("SIDE_DRAFT")
    s.check(len(f.mock.requests) == 2, "Busy question replaced the request")
    s.send(ESC + "[47;5u")
    s.wait("ctrl+/ for side", absent="Ask a follow-up question")
    s.send(ESC + "[55;5u")
    s.wait("SIDE_DRAFT")
    s.send("\x03")  # clear, retaining the side thread
    f.mock.replies[1].release.set()
    s.wait("SIDE_DONE")
    s.send("\x13")
    s.wait("Shared with main conversation")
    s.check(len(f.mock.requests) == 2, "Sharing started a main request")
    s.send("\x04")
    s.wait("›", absent="── Side ──")
    s.command("NEXT_MAIN_QUESTION", "NEXT_MAIN_DONE")
    shared = [message_text(m) for m in f.mock.requests[2]["messages"] if "Side conversation result" in message_text(m)]
    s.check(len(shared) == 1 and "SIDE_DONE" in shared[0], "Next request lacks the single shared answer")
    s.check(all("Side conversation result" not in message_text(m) for m in f.mock.requests[0]["messages"]), "Sharing changed the in-flight main request")
    s.command("/btw", "Ask a follow-up question")
    s.check("SIDE_QUESTION" not in s.screen.text(), "Close retained side history")
    s.check("ctrl+s share" in s.screen.text(), "Side footer missing ctrl+s share")
    s.send(ESC)
    s.wait("ctrl+/ for side", absent="── Side ──")
    s.check("›" in s.screen.text(), "Idle empty Esc did not return to main prompt")
    s.send("\x1f")
    s.wait("Ask a follow-up question")
    s.draft("/model fixture/beta")
    s.send("\r")
    s.wait("beta")
    s.check("── Side ──" in s.screen.text(), "/model left the side panel")
    s.check(len(f.mock.requests) == 3, "Side /model sent a request to the model")
    s.draft("SIDE_KEEP ")
    s.draft("SIDE_UNDO")
    s.wait("SIDE_KEEP SIDE_UNDO")
    s.send("\x1f")
    s.wait("SIDE_KEEP", absent="SIDE_UNDO")
    s.check("── Side ──" in s.screen.text(), "Legacy Ctrl+_ with non-empty draft left the side panel")
    s.send("\x03")
    s.wait("Ask a follow-up question")
    s.send("\x04")
    s.wait("›", absent="── Side ──")
    s.exit()


def btw_tools(f):
    f.config.write_text(f.config.read_text() + '\n[[permissions.rules]]\nsurface="*"\npattern="*"\naction="allow"\n[[permissions.rules]]\nsurface="write"\npattern="*"\naction="ask"\n')
    s = f.start()
    s.command("MAIN_CONTEXT", "MAIN_RUNNING")
    s.command("/btw Create side.txt with SIDE_FILE and read it back", "── Side ──")
    s.wait("main needs approval")
    s.send("\x1f")
    s.wait("Apply these edits?")
    s.wait("side.txt")
    s.send("1")
    s.wait("ctrl+/ for side", absent="Apply these edits?")
    s.send("\x1f")
    s.wait("SIDE_TOOLS_DONE")
    s.check((f.cwd / "side.txt").read_text() == "SIDE_FILE", "Side write did not execute")
    results = [m for m in f.mock.requests[2]["messages"] if m["role"] == "tool"]
    s.check(len(results) == 2 and "SIDE_FILE" in str(results), "Side tool results did not reach its model")
    s.check(len(f.mock.requests) == 3, "Side tools unexpectedly continued main")
    s.send("\x1f")
    f.mock.replies[0].release.set()
    s.wait("MAIN_DONE")
    s.exit()


def btw_ask(f):
    s = f.start()
    s.wait("›")
    s.command("MAIN_WITH_ASK", "MAIN_WAITING")
    s.command("/btw side question", "SIDE_ANSWER")
    s.draft("SIDE_DRAFT")
    f.mock.replies[0].release.set()
    s.wait("main needs input")
    s.check("SIDE_DRAFT" in s.screen.text() and "Choose a path" not in s.screen.text(), "Main Ask replaced the side view")
    s.send(ESC + "[47;5u")
    s.wait("Choose a path")
    s.send("\r")
    s.wait("MAIN_RESUMED")
    s.send("\x1f")
    s.wait("SIDE_DRAFT")
    s.send("\x03\x04")
    s.wait("›", absent="── Side ──")
    s.exit()


def goal(f):
    s = f.start()
    s.command("/goal verify local artifacts", "GOAL_FINISHED")
    s.wait("Goal achieved")
    s.pump(0.3)
    s.check(len(f.mock.requests) == 6, "Goal did not stop after completion")
    s.command("/goal", "Status: complete")
    s.check(len(f.mock.requests) == 6, "Viewing goal sent a model request")
    session_file = next((f.home / "sessions").rglob("*.jsonl"))
    entries = [json.loads(line) for line in session_file.read_text().splitlines()]
    states = [e["data"] for e in entries if e.get("custom_kind") == "tiechui.goal.state"]
    s.check(states[-1]["goal"]["status"] == "complete", "Goal completion was not saved")
    s.check(states[-1]["goal"]["tokens_used"] == 660, "Goal accounting formula changed")
    s.send(ESC + "[A")
    s.pump(0.1)
    s.check("<active_goal" not in s.screen.text(), "Hidden continuation entered input history")
    s.send("\x03")
    s.exit()


def goal_pause(f):
    s = f.start()
    s.command("/goal inspect and wait", "GOAL_CONTINUING")
    s.send(ESC)
    s.wait("Goal paused")
    f.mock.replies[2].release.set()
    s.pump(0.3)
    s.check(len(f.mock.requests) == 3, "Interrupted goal continued")
    s.command("/goal", "Status: paused")
    s.exit()


def scheduled(f):
    s = f.start()
    text = s.command("/loop 7m check LOOP_PROMPT", "LOOP_RAN")
    task = re.search(r"Scheduled ([0-9a-f]{8})", text).group(1)
    s.check("every 6 minutes" in text and "7m rounded" in text, "Interval rounding was not reported")
    s.check(any(m["role"] == "user" and message_text(m) == "check LOOP_PROMPT"
                for m in f.mock.requests[0]["messages"]), "The loop prompt was not the turn's input")
    s.wait("1 scheduled task")
    s.command("/cron-list", task + " · every 6 minutes · session")
    s.command("/cron-delete " + task, "Deleted " + task)
    s.wait("Deleted " + task, absent="1 scheduled task")
    s.command("keep a daily check", "DURABLE_DONE")
    saved = json.loads((f.cwd / ".agents/scheduled_tasks.json").read_text())
    s.check([t["prompt"] for t in saved["tasks"]] == ["DURABLE_PROMPT"], "Durable task was not saved")
    s.pump(0.3)
    s.check(len(f.mock.requests) == 3, "A deleted or future task ran")
    s.exit()


def rewind(f):
    f.config.write_text(f.config.read_text() + '\n[tui.status_line]\nitems=["model", "run-state"]\n')
    path = f.cwd / "rewind.txt"
    path.write_text("original\n")
    s = f.start()
    s.command("change the tracked file", "Apply these edits?")
    s.send("1")
    s.wait("REWIND_EDIT_DONE")
    s.wait("Ready")  # Streamed answer text can arrive before TurnCompleted.
    s.check(path.read_text() == "changed\n", "Mock edit did not change the file")
    requests = len(f.mock.requests)
    s.send(ESC)
    s.wait("esc again to rewind")
    s.wait("alpha", absent="esc again to rewind")
    s.send(ESC)
    s.pump(0.03)
    s.send(ESC)
    s.wait("Pick a prompt to go back to")
    s.send("\r")
    s.wait("Restore code and conversation")
    s.send("\r")
    s.wait("prompt returned unsent")
    s.wait("› change the tracked file")
    s.check(path.read_text() == "original\n", "Rewind did not restore the file")
    s.pump(0.2)
    s.check(len(f.mock.requests) == requests, "Rewind sent a model request")
    s.send(ESC)
    s.wait("esc again to clear input")
    s.wait("alpha", absent="esc again to clear input")
    s.send(ESC)
    s.pump(0.03)
    s.send(ESC)
    s.wait("\n›\n", absent="esc again to clear input")
    session_file = next((f.home / "sessions").rglob("*.jsonl"))
    def drafts():
        return [entry for entry in map(json.loads, session_file.read_text().splitlines())
                if entry.get("custom_kind") == "tiechui.composer.draft"]
    s.check(not drafts(), "Text-only refill wrote a draft entry")
    for character in "/reload":
        s.send(character)
        s.pump(0.03)
    s.check(not drafts(), "Typing /reload wrote draft entries")
    old_count = s.screen.text().count("REWIND_EDIT_DONE")
    start = len(s.raw)
    s.send("\r")
    s.wait("Reloaded")
    s.pump(0.2)
    if s.screen.saved is None:
        s.check(b"REWIND_EDIT_DONE" not in s.raw[start:], "Reload replayed old history")
    s.check(s.screen.text().count("REWIND_EDIT_DONE") == old_count, "Reload duplicated visible history")
    s.check(b"\x1b[3J" not in s.raw[start:], "Reload erased scrollback")
    s.check("› /reload" not in s.screen.text(), "Reload restored the submitted command")
    s.command("/rewind", "No previous message or control operation to rewind.")
    s.check(not drafts(), "Reload wrote a text draft")
    s.check(len(f.mock.requests) == requests, "Reload sent a model request")
    s.exit()


def wait_requests(s, f, count, timeout=5.0):
    deadline = time.monotonic() + timeout
    while len(f.mock.requests) < count and time.monotonic() < deadline:
        s.pump(0.05)


def compaction(f):
    f.config.write_text(f.config.read_text() + '\n[compaction]\nreserve_tokens=1000\nkeep_recent_tokens=40\n')
    s = f.start()
    old = "ANCIENT_HISTORY " * 100
    recent = "RECENT_HISTORY " * 30
    following = "FOLLOWING_REQUEST " * 30
    s.command(old, "FIRST_COMPACTION_TURN")
    s.command(recent, "Auto-compacting")
    wait_requests(s, f, 3)
    s.check(len(f.mock.requests) == 3, "Threshold did not issue exactly one summary request")
    summary = f.mock.requests[2]
    s.check(not summary.get("tools"), "Summary request included tools")
    s.check("ANCIENT_HISTORY" in json.dumps(summary), "Summary missed old conversation")
    f.mock.replies[2].release.set()
    s.wait("Compacted context", absent="Auto-compacting")
    s.command(following, "AFTER_AUTO_COMPACTION")
    request = json.dumps(f.mock.requests[3])
    s.check("AUTO_CHECKPOINT" in request and "RECENT_HISTORY" in request,
            "Next request lost the summary or kept messages")
    s.check("ANCIENT_HISTORY" not in request, "Next request retained compacted messages")
    s.command("/compact preserve file paths exactly", "Compacting context")
    wait_requests(s, f, 5)
    s.check(len(f.mock.requests) == 5, "Manual compaction did not issue summary request")
    manual = f.mock.requests[4]
    s.check("Additional focus: preserve file paths exactly" in json.dumps(manual),
            "Manual compaction omitted custom instructions")
    s.check("<previous-summary>" in json.dumps(manual) and "AUTO_CHECKPOINT" in json.dumps(manual),
            "Repeated compaction did not update the previous summary")
    f.mock.replies[4].release.set()
    s.wait("Compacted context", absent="Compacting context")
    s.exit()
    resumed = f.start("--resume")
    resumed.send("\r")
    resumed.wait("Compacted context", absent="── Resume ──")
    resumed.command("continue after compaction", "COMPACTION_RESUMED")
    request = json.dumps(f.mock.requests[5])
    resumed.check("MANUAL_CHECKPOINT" in request and "FOLLOWING_REQUEST" in request,
                  "Resume lost the checkpoint or retained tail")
    resumed.check("ANCIENT_HISTORY" not in request and "AUTO_CHECKPOINT" not in request,
                  "Resume included replaced history")
    resumed.exit()


RANGE_SUMMARY = "Historical report review completed: obsolete diagnostic noise was examined. Preserve current constraints and use read_history for original evidence."


def first_candidate(request):
    status = next(m for m in reversed(request["messages"]) if m["role"] == "tool")
    return json.loads(status["content"])["candidates"][0]["id"]


def range_compaction(f):
    f.config.write_text(f.config.read_text() + '\n[compaction]\nenabled=false\npreserve_recent_messages=0\npreserve_recent_tokens=0\n[compaction.output]\nenabled=false\n')
    s = f.start()
    s.command("Review the old report", "REPORT_END")
    s.command("Continue with the current task", "RANGE_COMPACTED")
    s.wait("Maintained context")
    s.check(len(f.mock.requests) == 5, "Range compaction made an extra summary request")
    status = json.dumps(f.mock.requests[2])
    s.check("candidate" in status and "summary_limit_chars" in status, "Status did not expose candidates")
    receipt = json.dumps(f.mock.requests[3])
    s.check("net_saved_tokens_estimate" in receipt, "Compaction did not return a receipt")
    request = json.dumps(f.mock.requests[3])
    s.check(request.count(RANGE_SUMMARY) == 1, "Summary was absent or duplicated")
    # Status excerpts quote the report's start, so its tail marks the compacted body.
    s.check("REPORT_END" not in request, "Compressed report remained in next request")
    cooling = json.loads(next(m for m in reversed(f.mock.requests[4]["messages"]) if m["role"] == "tool")["content"])
    s.check(cooling["maintenance"]["state"] == "cooldown" and not cooling.get("candidates"), "Status offered candidates during cooldown")
    raw = "".join(path.read_text() for path in f.home.glob("sessions/**/*.jsonl"))
    s.check("OLD_RANGE_EVIDENCE" in raw and "tiechui.compaction.v1" in raw, "Session did not retain raw history and state")
    s.command("/reload", "Reloaded")
    s.check(len(f.mock.requests) == 5, "Reload called the model")
    s.command("Continue after reload", "RANGE_RELOADED")
    request = json.dumps(f.mock.requests[5])
    s.check(request.count(RANGE_SUMMARY) == 1 and "REPORT_END" not in request, "Reload lost the range projection")
    s.command("/context cache", "compression-associated")
    s.check(len(f.mock.requests) == 6, "Context inspection called the model")
    s.send(ESC)
    s.wait("Session estimate")
    s.send(ESC)
    s.wait("›", absent="── Context ")
    s.exit()


def subagents(f):
    f.config.write_text(f.config.read_text() + '\n[[permissions.rules]]\nsurface="*"\npattern="*"\naction="allow"\n[[permissions.rules]]\nsurface="write"\npattern="*"\naction="ask"\n')
    s = f.start()
    s.command("delegate two tasks", "Apply these edits?")
    s.wait("child.txt")
    s.send("1")
    # The writer remains active after its edit while the other task has finished.
    deadline = time.monotonic() + 8
    while len(f.mock.requests) < 4 and time.monotonic() < deadline:
        s.pump()
    s.check(len(f.mock.requests) == 4, "Child did not continue after forwarded approval")
    s.check((f.cwd / "child.txt").read_text() == "child edit", "Approved child edit did not execute")
    s.send(ESC + "[1;3C")
    s.wait("── Subagents ")
    s.send(ESC + "[C")
    s.wait("ag1 · default · foreground")
    if "● running" not in s.screen.text():
        s.send(ESC + "[C")
        s.wait("ag2 · default · foreground")
    s.wait("x/ctrl+x stop")
    s.send("\x18")
    s.wait("− cancelled")
    s.send(ESC)
    s.wait("PARENT_DONE", absent="esc to interrupt")
    s.wait("· cancelled")
    s.wait("FINISHED_RESULT")
    s.send("\x0f")
    s.wait("· fixture/alpha")
    s.send(ESC)
    s.wait("›", absent="esc back")
    s.command("/subagents", "── Subagents ")
    s.wait("ag1 · default")
    s.wait("ag2 · default")
    if "default · foreground" not in s.screen.text():
        s.send(ESC + "[C")
    s.wait("default · foreground")
    s.check("agents ·" in s.screen.text(), "Subagents title rule missing agent count meta")
    s.check("fixture…" not in s.screen.text(), "Subagents left column truncated model name")
    s.check("OUTPUT" in s.screen.text(), "Subagents detail pane missing OUTPUT section")
    s.send(ESC)
    s.wait("›", absent="esc back")
    s.check(len(f.mock.requests) == 5, "Cancellation started an unexpected child or request")

    s.draft("promote foreground subagent")
    s.send("\r")
    s.wait("Delegating")
    s.wait("ctrl+b background")
    s.draft("ab")
    s.wait("› ab")
    s.send("\x02X")
    s.wait("› aXb")
    s.check("Delegated in background" not in s.screen.text(), "Non-empty composer Ctrl+B promoted subagent")
    s.send("\x03")
    s.wait("›", absent="aXb")
    s.send("\x02")
    s.wait("• Delegated in background")
    s.wait("1 agent")
    s.wait("PROMOTED_TURN_RELEASED", absent="esc to interrupt")
    s.check(len(f.mock.requests) == 8, "In-place background promotion restarted child or skipped parent turn")
    f.mock.replies[6].release.set()
    s.wait("BG_CONTINUATION_SUMMARY", absent="1 agent")
    s.wait("BG_CONTINUATION_SUMMARY", absent="esc to interrupt")
    screen = s.screen.text()
    wakeup = json.dumps(f.mock.requests[8])
    s.check("<task-notification>" not in screen, "Legacy <task-notification> leaked to transcript")
    s.check("<task-notification>" not in wakeup, "Continuation request still contains <task-notification>")
    s.check("Background subagent finished." not in screen, "Hidden continuation pointer text leaked to transcript")
    s.check("subagent_result" in wakeup and "ag3" in wakeup, "Continuation request missed pointer for ag3")
    s.check("BG_PROMOTED_CHILD_OUT" not in wakeup, "Continuation request leaked raw child output")
    s.check("✓ ag3 · completed ·" in screen, "Compact notification line missing from transcript")
    s.check(len(f.mock.requests) == 9, "Unexpected provider request count after continuation")
    s.exit()
    resumed = f.start("--resume")
    resumed.send("\r")
    resumed.wait("BG_CONTINUATION_SUMMARY", absent="── Resume ──")
    resumed_screen = resumed.screen.text()
    resumed.check("✓ ag3 · completed ·" in resumed_screen, "Compact notification line missing after --resume")
    resumed.check("Background subagent finished." not in resumed_screen, "Pointer text leaked after --resume")
    resumed.check("<task-notification>" not in resumed_screen, "Legacy tag leaked after --resume")
    resumed.exit()


def shells(f):
    (f.cwd / "run.sh").write_text(
        "printf 'SHELL_STREAMING\\n' && until [ -f release_sh ]; do sleep 0.05; done && printf 'SHELL_FINISHED\\n'\n"
    )
    f.config.write_text(f.config.read_text() + '\n[[permissions.rules]]\nsurface="*"\npattern="*"\naction="allow"\n')
    s = f.start()
    s.draft("run slow shell")
    s.send("\r")
    s.wait("Running sh run.sh")
    s.wait("ctrl+b background")
    s.draft("xy")
    s.wait("› xy")
    s.send("\x02Z")
    s.wait("› xZy")
    s.send("\x03")
    s.wait("›", absent="xZy")
    s.send("\x02")
    s.wait("1 shell")
    s.wait("SHELL_TURN_RELEASED", absent="esc to interrupt")
    s.command("/shells", "── Shells ")
    s.wait("sh1")
    s.wait("SHELL_STREAMING")
    s.send(ESC)
    s.wait("›", absent="── Shells ")
    (f.cwd / "release_sh").write_text("go")
    s.wait("SHELL_CONT_SUMMARY", absent="1 shell")
    s.wait("SHELL_CONT_SUMMARY", absent="esc to interrupt")
    screen = s.screen.text()
    wakeup = json.dumps(f.mock.requests[2])
    s.check("<task-notification>" not in screen, "Legacy <task-notification> leaked to transcript")
    s.check("A background shell task finished:" not in screen, "Shell pointer text leaked to transcript")
    s.check("✓ sh run.sh · completed ·" in screen, "Compact shell notification line missing from transcript")
    s.check("Running in background sh run.sh · sh1" in screen, "Background shell dedicated line missing from transcript")
    s.check("output and stop in /shells" in screen, "Background shell hint missing from transcript")
    s.check("The user moved this command to the background" not in screen, "Model-facing background prose leaked to transcript")
    s.check("The user moved this command to the background" in json.dumps(f.mock.requests[1]), "Model-facing background tool result changed")
    s.check("A background shell task finished:" in wakeup,
            "Shell completion notification missing from continuation request")
    s.check("SHELL_FINISHED" not in wakeup, "Continuation request leaked raw shell stdout")
    s.check(len(f.mock.requests) == 3, "Unexpected provider request count in shells case")
    s.exit()


def composer_resources(f):
    # Native discovery must work without fd, rg, or git on the child's PATH.
    f.env["PATH"] = str(f.root / "no-search-programs")
    skill = f.home / "skills" / "review" / "SKILL.md"
    skill.parent.mkdir(parents=True)
    skill.write_text("---\nname: review\ndescription: Review a fixture\ndisable-model-invocation: true\n---\nSKILL_BODY_ON_SUBMIT\n")
    (f.cwd / "中文 notes.txt").write_text("FILE_BODY_NOT_INSERTED")
    (f.cwd / "ignored notes.txt").write_text("IGNORED")
    (f.cwd / ".gitignore").write_text("ignored*\n")
    (f.cwd / "src").mkdir()
    (f.cwd / "src" / "main.rs").write_text("FILE_BODY_NOT_INSERTED")
    s = f.start()
    s.draft('@notes')
    s.wait('中文 notes.txt')
    rows = s.screen.text().splitlines()
    s.check(next(i for i, r in enumerate(rows) if '› 中文 notes.txt' in r) < next(i for i, r in enumerate(rows) if '› @notes' in r), "Candidates are below the composer")
    s.send("\t")
    s.wait('› @"中文 notes.txt"')
    s.draft('$review')
    s.wait('manual')
    s.send("\t")
    s.wait('› @"中文 notes.txt" $review')
    s.check(not f.mock.requests, "Selecting references submitted the draft")
    s.send("\r")
    s.wait('RESOURCES_DONE')
    sent = json.dumps(f.mock.requests[0], ensure_ascii=False)
    s.check(str(skill) in sent and '中文 notes.txt' in sent, "References lost real paths")
    s.check('FILE_BODY_NOT_INSERTED' not in sent and 'SKILL_BODY_ON_SUBMIT' in sent, "Explicit skill was not loaded on submission")
    s.draft('@src')
    s.wait('src/')
    s.send("\t")
    s.wait('main.rs')
    s.wait('› @src/')
    s.send("\r")
    s.wait('› @src/main.rs')
    s.check(len(f.mock.requests) == 1, "Directory navigation submitted input")
    s.send("\x15")
    s.draft('@review')
    s.wait('No matches')
    s.send(ESC + '[Z')
    s.wait('$review')
    s.send("\t")
    s.wait('› $review')
    s.send("\x15")
    s.command('/skills', 'Skills')
    s.wait('manual')
    s.send(ESC)
    s.wait('›', absent='Tab/Enter insert')
    s.command('/skills', 'Skills')
    s.send("\r")
    s.wait('› $review')
    s.check(len(f.mock.requests) == 1, "Skill picker sent a provider request")
    s.send("\x15")
    s.command('/permissions show', 'Effective rules (later matches win per surface)')
    s.send(ESC)
    s.wait('›', absent='Effective rules (later matches win per surface)')
    s.exit()
    listing = f.cli('skills', 'list').stdout.decode()
    if 'review' not in listing or str(skill) not in listing:
        raise AssertionError('Headless skills list did not list loaded skills')
    # The same menu must remain usable in a short inline terminal.
    s = f.start('--no-alt-screen')
    s.resize(40, 8)
    s.pump(0.2)
    s.draft('$review')
    s.wait('  › $review')
    s.wait('› $review')
    s.send("\t")
    s.send("\x15")
    s.exit()


def diagnostics_disabled(f):
    f.config.write_text(f.config.read_text() + '\n[modules]\nediting=false\npermissions=false\nskills=false\nmcp=false\nsubagents=false\ncontext=false\nbtw=false\ngoal=false\nloop=false\nrewind=false\ncompaction=false\nask=false\nhooks=false\nexec=false\ncontext-files=false\n')
    s = f.start()
    s.command('/status', 'editing: disabled')
    s.wait('User config:')
    s.check(not f.mock.requests, "Diagnostics called the model")
    s.exit()


def wheel_progress(f):
    (f.cwd / "progress.sh").write_text(
        "printf '\\rProgress 10%%'\nsleep 0.15\nprintf '\\rProgress 100%%\\n'\n",
        encoding="utf-8",
    )
    (f.cwd / "cha_progress.log").write_bytes(b"Loading 10%\x1b[2K\x1b[1GLoaded 100%\n")
    f.config.write_text(
        f.config.read_text(encoding="utf-8")
        + '\n[[permissions.rules]]\nsurface="*"\npattern="*"\naction="allow"\n',
        encoding="utf-8",
    )
    s = f.start()
    s.command("scroll burst", "BURST_ROW_89")
    s.check("BURST_ROW_00" not in s.screen.text(), "Initial viewport already showed top row")

    before_up = len(s.raw)
    started = time.monotonic()
    s.send("\x1b[<64;20;10M" * 20)
    s.wait("Back to bottom", absent="BURST_ROW_89", timeout=3)
    s.pump(0.15)
    elapsed_up = time.monotonic() - started
    frames_up = s.raw[before_up:].count(b"\x1b[?2026h")
    s.check(elapsed_up < 2.0, "20 wheel-up burst stalled: %.2fs" % elapsed_up)
    s.check(frames_up < 10, "20 wheel-up burst was not coalesced (%d frames)" % frames_up)
    s.check("BURST_ROW_25" in s.screen.text(), "20 wheel-up burst did not scroll ~60 rows")

    s.send("\x1b[<65;20;10M" * 25)
    s.wait("BURST_ROW_89", absent="Back to bottom", timeout=3)

    s.command("run progress", "PROGRESS_DONE")
    s.wait("Progress 100%", absent="Progress 10%")
    screen = s.screen.text()
    s.check("  └ Progress 100%" in screen, "Final progress line missing")
    s.check("Progress 10%" not in screen, "Stale 10% progress residue remained")

    s.send("\x0f")
    s.wait("── Transcript ")
    transcript = s.screen.text()
    s.check("  └ Progress 100%" in transcript, "Transcript missing final progress line")
    s.check("Progress 10%" not in transcript, "Transcript kept stale 10% progress residue")
    s.check("  └ Loaded 100%" in transcript, "Transcript missing CHA column-1 rewrite line")
    s.check("  └  Loaded 100%" not in transcript, "Transcript CHA rewrite left leading spaces")
    s.check("Loading 10%" not in transcript, "Transcript kept stale Loading 10% residue")
    s.send("q")
    s.wait("PROGRESS_DONE", absent="── Transcript ")
    s.exit()


def slash_mru_args(f):
    os.chmod(f.home, 0o700)
    f.providers.write_text(
        '[fixture]\nwire = "openai-completions"\n'
        'base_url = "http://127.0.0.1:%d"\napi_key_env = "TC_PTY_FAKE_KEY"\n'
        'models = [{id = "alpha", context_window = 10000, max_output = 512, reasoning = true}, '
        '{id = "beta", context_window = 10000, max_output = 512}]\n'
        % f.mock.server.server_port,
        encoding="utf-8",
    )
    s = f.start()
    s.send("/")
    s.wait("Commands")
    initial_menu = s.screen.text()
    s.check("› /status " not in initial_menu and "› /status\n" not in initial_menu,
            "Default / menu should not rank /status first before usage")
    s.send(ESC)
    s.send("\x7f")
    s.wait("alpha", absent="Commands")

    s.draft("/thinking h")
    s.wait("/thinking arguments")
    s.send("\t")
    s.wait("› /thinking high")
    s.check(not f.mock.requests, "Tab argument completion submitted a model request")
    s.send("\r")
    s.wait("alpha (high)")

    s.draft("first ")
    s.draft("second")
    s.wait("› first second")
    s.send("\x1f")
    s.wait("› first", absent="second")
    s.send(ESC + "Z")
    s.wait("› first second")
    s.send("\x03")
    s.wait("alpha", absent="first second")

    for _ in range(2):
        s.command("/status", "User config:")
    s.send("/")
    s.wait("Commands")
    ranked_menu = s.screen.text()
    s.check(any(line.strip().startswith("› /status") and not line.strip().startswith("› /statusline")
                for line in ranked_menu.splitlines()),
            "Expected /status promoted to top of / menu after 2 uses")
    s.send(ESC)
    s.send("\x7f")
    s.wait("alpha", absent="Commands")
    s.exit()

    usage_file = f.home / "state" / "command-usage.json"
    if not usage_file.is_file():
        raise AssertionError("Expected persisted command-usage.json in $TIECHUI_HOME/state/")
    if (usage_file.stat().st_mode & 0o777) != 0o600:
        raise AssertionError("Expected 0600 permissions on command-usage.json")
    doctor = f.cli("doctor", "--profile", str(f.home))
    doctor_out = doctor.stdout.decode("utf-8", "replace")
    if "Doctor: OK" not in doctor_out:
        raise AssertionError("chui doctor did not report Doctor: OK:\n" + doctor_out)


def unbracketed_paste_steer(f):
    (f.cwd / "note.txt").write_text("hello\n", encoding="utf-8")
    s = f.start()
    s.send("first line\rsecond line")
    s.wait("› first line")
    s.wait("  second line")
    s.pump(0.15)
    s.check(not f.mock.requests, "Unbracketed fast two-line input prematurely submitted a turn")
    s.send("\x1f")
    s.wait("alpha", absent="first line")
    s.send(ESC + "Z")
    s.wait("› first line")
    s.wait("  second line")
    s.send("\x03")
    s.wait("alpha", absent="first line")

    s.command("start slow turn", "STEP_ONE_HOLD")
    s.draft("redirect steer")
    s.send("\r")
    s.wait("Messages to be submitted after next tool call")
    f.mock.replies[0].release.set()
    s.wait("STEER_ACK_HOLD", absent="Messages to be submitted after next tool call")
    s.send(ESC)
    s.wait("Message received. Ignored one interrupt.")
    s.pump(0.1)
    s.check("Conversation interrupted" not in s.screen.text(),
            "First interrupt after steer confirmation should be ignored")
    s.send(ESC)
    s.wait("Conversation interrupted")

    s.command("rewind target", "READY_TO_REWIND")
    requests_before_rewind = len(f.mock.requests)
    s.command("/rewind", "Pick a prompt to go back to")
    s.send("\r")
    s.wait("Restore conversation")
    s.send("\rSTALE_TYPEAHEAD\r")
    s.wait("prompt returned unsent")
    s.wait("› rewind target")
    s.pump(0.15)
    s.check("STALE_TYPEAHEAD" not in s.screen.text(),
            "Queued typeahead leaked into composer after rewind")
    s.check(len(f.mock.requests) == requests_before_rewind,
            "Queued typeahead Enter submitted the rewound prompt")
    s.send("\x03")
    s.wait("\n›\n")
    s.exit()


def exit_restore(f):
    probe = b"\x1b[?u\x1b[?1007$p\x1b[c"

    def check_common(session, label):
        session.check(probe in session.raw, "Missing combined startup probe (%s)" % label)
        session.check(session.raw.count(b"\x1b[?u") == 1,
                      "Expected a single Kitty keyboard probe (%s)" % label)
        session.check(session.raw.count(b"\x1b[?1007$p") == 1,
                      "Expected a single DECRQM ?1007 probe (%s)" % label)
        session.check("keyboard" in session.screen.queries,
                      "Keyboard enhancement query was not observed (%s)" % label)
        session.check(re.search(rb"\x1b\[[0-9]* ?q", session.raw) is None,
                      "Unexpected DECSCUSR cursor shape sequence (%s)" % label)

    s = f.start(alt_scroll_initial=True)
    s.wait("›")
    before_exit = len(s.raw)
    s.check(b"\x1b[?1007l" in s.raw[:before_exit], "Missing ?1007l disable before exit")
    s.exit()
    s.pump(0.05)
    check_common(s, "enabled")
    last_disable = s.raw.rfind(b"\x1b[?1007l")
    last_enable = s.raw.rfind(b"\x1b[?1007h")
    s.check(last_disable != -1 and last_enable > last_disable and b"\x1b[?1007h" in s.raw[before_exit:],
            "Exit did not restore ?1007h after last ?1007l")

    for initial, label in [(False, "disabled"), (None, "unknown")]:
        s2 = f.start(alt_scroll_initial=initial)
        s2.wait("›")
        s2.exit()
        s2.pump(0.05)
        check_common(s2, label)
        s2.check(b"\x1b[?1007l" not in s2.raw,
                 "Unexpected ?1007l emitted when initial ?1007 was %s" % label)
        s2.check(b"\x1b[?1007h" not in s2.raw,
                 "Unexpected ?1007h emitted when initial ?1007 was %s" % label)


def ux_polish(f):
    os.chmod(f.home, 0o700)
    s = f.start()
    s.wait("›")

    s.send(ESC)
    s.pump(0.15)
    s.check("esc again to rewind" not in s.screen.text(),
            "Empty session showed rewind hint on Esc")

    s.draft("/think")
    s.wait("No matching commands")
    s.check("/thinking" not in s.screen.text(),
            "Non-reasoning model listed /thinking in / menu")
    s.send("\x03")
    s.wait("alpha", absent="No matching commands")

    s.draft("/retry")
    s.wait("No matching commands")
    s.check("/retry " not in s.screen.text() and "Retry the failed request" not in s.screen.text(),
            "Healthy session listed /retry in / menu")
    s.send("\x03")
    s.wait("alpha", absent="No matching commands")

    s.draft("CTRL_C_RECOVER")
    s.wait("CTRL_C_RECOVER")
    s.send("\x03")
    s.wait("alpha", absent="CTRL_C_RECOVER")
    s.send("\x1f")
    s.wait("CTRL_C_RECOVER")
    s.send("\x03")
    s.wait("alpha", absent="CTRL_C_RECOVER")

    s.draft("!echo shell_recover")
    s.wait("echo shell_recover")
    s.send(ESC)
    s.wait("alpha", absent="echo shell_recover")
    s.send("\x1f")
    s.wait("echo shell_recover")
    s.send("\x03")
    s.wait("alpha", absent="echo shell_recover")

    s.draft("DOUBLE_ESC_RECOVER")
    s.wait("DOUBLE_ESC_RECOVER")
    s.send(ESC)
    s.wait("esc again to clear input")
    s.send(ESC)
    s.wait("alpha", absent="DOUBLE_ESC_RECOVER")
    s.send("\x1f")
    s.wait("DOUBLE_ESC_RECOVER")
    s.send("\x03")
    s.wait("alpha", absent="DOUBLE_ESC_RECOVER")

    before_hash = hashlib.sha256(f.config.read_bytes()).hexdigest()
    s.command("/permissions", "Permissions")
    s.check("workspace edits" in s.screen.text(),
            "auto permission description omitted workspace edits")
    s.send("3")
    s.wait("Enable yolo mode?")
    s.check(hashlib.sha256(f.config.read_bytes()).hexdigest() == before_hash,
            "Selecting yolo wrote config.toml before confirmation")
    s.send(ESC)
    s.wait("alpha", absent="Enable yolo mode?")
    s.check(hashlib.sha256(f.config.read_bytes()).hexdigest() == before_hash,
            "Cancelling yolo confirmation modified config.toml")

    s.command("/permissions", "Permissions")
    s.send("3")
    s.wait("Enable yolo mode?")
    s.send("1")
    s.wait("⏵⏵ yolo")
    s.wait_until(lambda: 'mode = "yolo"' in f.config.read_text(encoding="utf-8"),
                 'config.toml permissions.mode = "yolo"')
    s.exit()


def project_agent_confirm(f):
    os.chmod(f.home, 0o700)
    agents = f.cwd / ".agents" / "agents"
    agents.mkdir(parents=True)
    (agents / "reviewer.md").write_text(
        "---\nname: reviewer\ndescription: Review repo changes\n---\nReview the workspace.\n",
        encoding="utf-8",
    )
    f.cli("trust", "--cwd", str(f.cwd), "deny")
    s = f.start("--yolo")
    s.wait("⏵⏵ yolo")
    s.command("run project reviewer", "Project agents")
    s.wait("1. Run")
    s.wait("2. Cancel")
    screen = s.screen.text()
    s.check("Other" not in screen, "Project agent confirmation showed Other choice")
    s.check("add note" not in screen, "Project agent confirmation showed add note hint")
    s.send("3")
    s.pump(0.15)
    s.check("Project agents" in s.screen.text(), "Digit 3 dismissed fixed-option confirmation")
    s.send("2")
    s.wait("AGENT_CANCELLED")
    s.exit()


def composer_mouse_selection(f):
    s = f.start()
    s.wait("›")
    s.draft("hello world!")
    s.wait("› hello world!")
    s.pump(0.1)

    def find_composer_token(token):
        row, line = next(
            (r, "".join(cells))
            for r, cells in enumerate(s.screen.cells)
            if "›" in "".join(cells) and token in "".join(cells)
        )
        return row, line.index(token)

    def drag_select(token):
        row, col = find_composer_token(token)
        start = len(s.raw)
        s.send(f"\x1b[<0;{col + 1};{row + 1}M")
        s.pump(0.08)
        s.send(f"\x1b[<32;{col + 1 + len(token)};{row + 1}M")
        s.pump(0.08)
        s.send(f"\x1b[<0;{col + 1 + len(token)};{row + 1}m")
        s.pump(0.12)
        return start

    # 1. Mouse-drag "world" and press Backspace once -> deletes all 5 chars in one shot.
    start = drag_select("world")
    s.check(copied_texts(s, start) == ["world"], "Composer drag did not copy selected text")
    s.send("\x7f")
    s.wait("› hello !", absent="› hello world!")

    # 2. Single Ctrl+- restores "world".
    s.send("\x1f")
    s.wait("› hello world!")

    # 3. Mouse-drag "hello" and press Delete once -> deletes all 5 chars in one shot.
    start = drag_select("hello")
    s.check(copied_texts(s, start) == ["hello"], "Composer drag did not copy 'hello'")
    s.send("\x1b[3~")
    s.wait("›  world!", absent="› hello world!")

    # 4. Undo, drag "world", and type replacement text.
    s.send("\x1f")
    s.wait("› hello world!")
    drag_select("world")
    s.send("tiechui")
    s.wait("› hello tiechui!")

    # 5. Clear draft and verify /model slash menu shows the active model name.
    s.send("\x03")
    s.wait("›", absent="tiechui")
    s.draft("/mod")
    s.wait("alpha · Switch the model")
    s.send("\x03")
    s.exit()


CASES = {
    "composer-mouse-selection": (composer_mouse_selection, lambda: []),
    "fullscreen": (fullscreen, lambda: [Reply("\n".join("FULL_ROW_%02d" % n for n in range(70)) + "\nFULL_HOLD", hold=True, tail=" FULL_DONE")]),
    "inline": (inline, lambda: [Reply("INLINE_DONE")]),
    "composer-resources": (composer_resources, lambda: [Reply("RESOURCES_DONE")]),
    "diagnostics-disabled": (diagnostics_disabled, lambda: []),
    "subagents": (subagents, lambda: [
        Reply(tools=[("subagent", {"tasks": [{"task": "edit a file"}, {"task": "inspect"}], "background": False})]),
        Reply(tools=[("write", {"path": "child.txt", "content": "child edit"})]),
        Reply("FINISHED_RESULT"),
        Reply("EDITED_WAIT", hold=True),
        Reply("PARENT_DONE"),
        Reply(tools=[("subagent", {"task": "slow foreground task", "background": False})]),
        Reply("BG_PROMOTED_CHILD_OUT", hold=True),
        Reply("PROMOTED_TURN_RELEASED"),
        Reply("BG_CONTINUATION_SUMMARY"),
    ]),
    "shells": (shells, lambda: [
        Reply(tools=[("bash", {"command": "sh run.sh"})]),
        Reply("SHELL_TURN_RELEASED"),
        Reply("SHELL_CONT_SUMMARY"),
    ]),
    "range-compaction": (range_compaction, lambda: [Reply("OLD_RANGE_EVIDENCE " * 600 + "REPORT_END"), Reply(tools=[("context_status", {})]), Reply(tools=[("compact_history", lambda request: {"ranges": [{"candidate_id": first_candidate(request), "summary": RANGE_SUMMARY}]})]), Reply(tools=[("context_status", {})]), Reply("RANGE_COMPACTED"), Reply("RANGE_RELOADED")]),
    "compaction": (compaction, lambda: [Reply("FIRST_COMPACTION_TURN"), Reply("SECOND_COMPACTION_TURN", usage=9500), Reply("AUTO_CHECKPOINT", hold=True), Reply("AFTER_AUTO_COMPACTION"), Reply("MANUAL_CHECKPOINT", hold=True), Reply("COMPACTION_RESUMED")]),
    "btw": (btw, lambda: [Reply("MAIN_RUNNING", hold=True, tail=" MAIN_DONE"), Reply("SIDE_PARTIAL", hold=True, tail=" SIDE_DONE"), Reply("NEXT_MAIN_DONE")]),
    "btw_tools": (btw_tools, lambda: [Reply("MAIN_RUNNING", hold=True, tail=" MAIN_DONE"), Reply(tools=[("write", {"path": "side.txt", "content": "SIDE_FILE"}), ("read", {"path": "side.txt"})]), Reply("SIDE_TOOLS_DONE")]),
    "btw_ask": (btw_ask, lambda: [Reply("MAIN_WAITING", hold=True, tools=[("request_user_input", {"questions": [{"id": "path", "header": "Path", "question": "Choose a path", "options": [{"label": "First", "description": "Use the first path"}, {"label": "Second", "description": "Use the second path"}]}]})]), Reply("SIDE_ANSWER"), Reply("MAIN_RESUMED")]),
    "goal": (goal, lambda: [Reply(tools=[("get_goal", {})]), Reply("GOAL_FIRST"), Reply(tools=[("get_goal", {})]), Reply("GOAL_SECOND"), Reply(tools=[("update_goal", {"status": "complete"})]), Reply("GOAL_FINISHED")]),
    "goal-pause": (goal_pause, lambda: [Reply(tools=[("get_goal", {})]), Reply("GOAL_FIRST"), Reply("GOAL_CONTINUING", hold=True)]),
    "scheduled": (scheduled, lambda: [Reply("LOOP_RAN"), Reply(tools=[("cron_create", {"cron": "7 9 * * *", "prompt": "DURABLE_PROMPT", "durable": True})]), Reply("DURABLE_DONE")]),
    "rewind": (rewind, lambda: [
        Reply(tools=[("read", {"path": "@rewind.txt"})]),
        Reply(tools=[("write", {"path": "@rewind.txt", "content": "changed\n"})]),
        Reply("REWIND_EDIT_DONE"),
    ]),
    "context": (context, lambda: [Reply("CONTEXT_DONE", usage=1000)]),
    "ask-cancelled": (ask_cancelled, lambda: [Reply(tools=[("request_user_input", {"questions": [
        {"id": "notes", "header": "Details", "question": "What should we consider?"}
    ]})])]),
    "ask-killed": (ask_killed, lambda: [Reply(tools=[("request_user_input", {"questions": [
        {"id": "notes", "header": "Details", "question": "What should we consider?"}
    ]})]), Reply("ASK_CRASH_RECOVERED")]),
    "ask": (ask, lambda: [Reply(tools=[("request_user_input", {"questions": [
        {"id": "plan", "header": "Plan", "question": "Which implementation?", "options": [
            {"label": "Small change (Recommended)", "description": "Keep the existing interface."},
            {"label": "Redesign", "description": "Replace the interface."}]},
        {"id": "notes", "header": "Details", "question": "What else should we consider?"}
    ]})]), Reply("ASK_DONE")]),
    "retry-manual": (retry_manual, lambda: [Reply(status=500), Reply("MANUAL_RECOVERED")]),
    "startup": (startup, lambda: []),
    "consent": (consent, lambda: []),
    "setup": (setup, lambda: [Reply("OK")]),
    "streaming": (streaming, lambda: [Reply("STREAM_PART\n", hold=True, tail="STREAM_DONE")]),
    "tools": (tools, lambda: [Reply(tools=[("read", {"path": "one.txt"}), ("read", {"path": "two.txt"})]),
                               Reply(tools=[("bash", {"command": "printf tool-output"})]), Reply("TOOLS_DONE")]),
    "interrupt": (interrupt, lambda: [Reply("INTERRUPT_PART\n", hold=True)]),
    "retry-interrupt": (retry_interrupt, lambda: [Reply(status=503), Reply("RETRY_RESUMED")]),
    "queue": (queue, lambda: [Reply("QUEUE_HOLD\n", hold=True), Reply("STEER_DONE"), Reply("FOLLOW_ONE"), Reply("QUEUE_LAST")]),
    "queue_hold": (queue_hold, lambda: [
        Reply("HOLD_BEFORE_FAIL\n", tools=[("read", {"path": "note.txt"})], hold=True),
        Reply(status=500),
        Reply("RESUMED_NEXT"),
    ]),
    "paste": (paste, lambda: [Reply("PASTE_DONE")]),
    "cjk": (cjk, lambda: [Reply("中文回答完成")]),
    "resize": (resize, lambda: []),
    "viewport-reflow": (viewport_reflow, lambda: [Reply("STREAM_HEAD " + "中文 word " * 12 + "\n", hold=True, tail="STREAM_END")]),
    "selection-copy": (selection_copy, lambda: [Reply("COPY_ON_RELEASE"), Reply("COPY_ON_RELEASE")]),
    "selection-code": (selection_code, lambda: [Reply("CODE_INTRO\n\n```rust\nlet first = 1;\nlet second = 2;\n```\n\nCODE_OUTRO")]),
    "selection-copy-config": (selection_copy_config, lambda: [Reply("COPY_CONFIG_TEXT"), Reply("COPY_NEW_TEXT")]),
    "selection-scroll": (selection_scroll, lambda: [Reply("\n".join("SCROLL_ROW_%02d_END" % n for n in range(60)))]),
    "wheel-progress": (wheel_progress, lambda: [
        Reply("\n".join("BURST_ROW_%02d" % n for n in range(90))),
        Reply(tools=[
            ("bash", {"command": "sh progress.sh"}),
            ("read", {"path": "cha_progress.log"}),
        ]),
        Reply("PROGRESS_DONE"),
    ]),
    "slash-mru-args": (slash_mru_args, lambda: []),
    "unbracketed-paste-steer": (unbracketed_paste_steer, lambda: [
        Reply("STEP_ONE_HOLD\n", hold=True, tools=[("read", {"path": "note.txt"})]),
        Reply("STEER_ACK_HOLD\n", hold=True),
        Reply("READY_TO_REWIND"),
    ]),
    "exit-restore": (exit_restore, lambda: []),
    "ctrl-enter-send": (ctrl_enter_send, lambda: [
        Reply("IDLE_MAIN_DONE"),
        Reply("SIDE_HOLD", hold=True, tail=" IDLE_SIDE_DONE"),
        Reply("HOLD_ONE\n", hold=True),
        Reply("HOLD_TWO\n", hold=True),
        Reply(tools=[("bash", {"command": "sleep 10"})]),
        Reply(tools=[("read", {"path": "sample.txt"})]),
        Reply("M1_AFTER_TOOL_HOLD", hold=True, tail=" M1_COMPLETE"),
        Reply("M2_COMPLETE"),
    ]),
    "theme": (theme, lambda: [Reply("```rs\nlet value = 42;\n```\n\nTHEME_HISTORY")]),
    "resume": (resume, lambda: [
        Reply("\n".join("ALPHA_TURN1_LINE_%02d" % n for n in range(30))),
        Reply("BETA_HISTORY"),
        Reply("OTHER_HISTORY"),
        Reply("ALPHA_HISTORY"),
        Reply("RESUMED_DONE"),
    ]),
    "model": (model, lambda: [Reply("BETA_DONE"), Reply("ALPHA_DONE")]),
    "approval": (approval, lambda: [
        Reply(tools=[("bash", {"command": "printf approved > allowed.txt"})]),
        Reply(tools=[("bash", {"command": "printf DENIED_SIDE_EFFECT > denied.txt"})]),
        Reply("APPROVAL_DONE"),
        Reply(tools=[
            ("write", {"path": ".env", "content": "SECRET=yolo\n"}),
            ("bash", {"command": "printf yolo-bash > yolo-bash.txt"}),
            ("write", {"path": "blocked.secret", "content": "nope\n"}),
        ]),
        Reply("YOLO_DONE"),
    ]),
    "statusline": (statusline, lambda: [Reply("USAGE_DONE", usage=1000)]),
    "ux-polish": (ux_polish, lambda: []),
    "project-agent-confirm": (project_agent_confirm, lambda: [
        Reply(tools=[("subagent", {"task": "check repo", "agent": "reviewer", "agentScope": "project"})]),
        Reply("AGENT_CANCELLED"),
    ]),
}


def format_case_failure(name, fixture, error):
    lines = ["FAIL %s %s" % (name, error)]
    if fixture.sessions and "--- screen ---" not in str(error):
        lines.append("--- screen ---\n" + fixture.sessions[-1].screen.text())
    if isinstance(error, subprocess.CalledProcessError):
        lines.append("Child stderr: " + error.stderr.decode("utf-8", "replace"))
    return lines


def run_case(name, background, output, cancelled):
    if cancelled.is_set():
        return False
    case, replies = CASES[name]
    fixture = Fixture(name, replies(), background)
    with ACTIVE_LOCK:
        ACTIVE_FIXTURES.add(fixture)
    passed = False
    keep_artifacts = False
    try:
        if cancelled.is_set():
            return False
        case(fixture)
        last = fixture.sessions[-1]
        last.check(not fixture.mock.errors, repr(fixture.mock.errors))
        last.check(len(fixture.mock.requests) == len(fixture.mock.replies), "Script not fully consumed")
        passed = True
    except Exception as error:
        if not cancelled.is_set():
            keep_artifacts = True
            output.extend(format_case_failure(name, fixture, error))
    finally:
        with ACTIVE_LOCK:
            ACTIVE_FIXTURES.discard(fixture)
        keep = keep_artifacts and not cancelled.is_set()
        fixture.close(keep)
        if keep:
            output.append("Kept failure artifacts: %s" % fixture.root)
    return passed


def run_case_with_retries(name, background, retries, cancelled):
    logs = []
    for attempt in range(retries + 1):
        if cancelled.is_set():
            return name, None, logs
        if run_case(name, background, logs, cancelled):
            return name, attempt, logs
    return name, None, logs


def report_result(name, attempt, logs, failures, flaky):
    if logs:
        print("\n".join(logs), flush=True)
    if attempt is None:
        failures.append(name)
    elif attempt:
        flaky.append(name)
        print("FLAKY", name, flush=True)
    else:
        print("PASS", name, flush=True)


def run_selected(selected, background, retries, jobs):
    failures, flaky = [], []
    cancelled = threading.Event()
    workers = min(jobs, len(selected))
    if workers <= 1:
        for name in selected:
            case_name, attempt, logs = run_case_with_retries(name, background, retries, cancelled)
            report_result(case_name, attempt, logs, failures, flaky)
        return failures, flaky
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=workers)
    try:
        futures = [
            executor.submit(run_case_with_retries, name, background, retries, cancelled)
            for name in selected
        ]
        for future in concurrent.futures.as_completed(futures):
            case_name, attempt, logs = future.result()
            report_result(case_name, attempt, logs, failures, flaky)
    except KeyboardInterrupt:
        cancelled.set()
        abort_active_fixtures()
        executor.shutdown(wait=False, cancel_futures=True)
        raise
    finally:
        executor.shutdown(wait=True)
    order = {name: i for i, name in enumerate(selected)}
    failures.sort(key=order.__getitem__)
    flaky.sort(key=order.__getitem__)
    return failures, flaky


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*", help="case names (default: all)")
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--background", choices=["dark", "light"], default="dark")
    parser.add_argument("--retries", type=int, default=0, help="reruns of a failed case (default: 0)")
    parser.add_argument("-j", "--jobs", type=int, default=default_jobs(),
                        help="concurrent case workers (default: min(4, cpu_count))")
    args = parser.parse_args(argv)
    if args.retries < 0:
        parser.error("--retries must be non-negative")
    if args.jobs < 1:
        parser.error("--jobs must be at least 1")
    if not args.list:
        for name in args.cases:
            if name not in CASES:
                parser.error("Unknown case: " + name)
    return args


def main(argv=None):
    args = parse_args(argv)
    if args.list:
        print("\n".join(CASES))
        return 0
    selected = args.cases or list(CASES)
    try:
        failures, flaky = run_selected(selected, args.background, args.retries, args.jobs)
    except KeyboardInterrupt:
        return 130
    if flaky:
        print("SUMMARY: %d/%d flaky: %s" % (len(flaky), len(selected), ", ".join(flaky)), flush=True)
    if failures:
        print("SUMMARY: %d/%d failed: %s" % (len(failures), len(selected), ", ".join(failures)), flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
