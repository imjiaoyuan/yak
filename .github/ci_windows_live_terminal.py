"""Native Windows console regression for the live composer and task phases.

Run with python .github/ci_windows_live_terminal.py target/release/yak.exe.
The child uses an isolated cwd, local mock model and hidden console; read the
actual console buffer rather than inferring screen position from ANSI output.
The suite drives Ready, Thinking, Running, Waiting, Interrupted and Error, and
keeps a draft alive while a supplement joins the running task.
"""

import ctypes
from ctypes import wintypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


if os.name != "nt":
    print("Native Windows console test skipped on this platform")
    sys.exit(0)

requests = []
arrived = [threading.Event() for _ in range(7)]
release = [threading.Event() for _ in range(7)]
first_reasoning = threading.Event()
first_stream = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        index = len(requests)
        requests.append(body)
        assert index < 7, index
        if index == 4:
            arrived[index].set()
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"error": {"message": "native mock failure"}}).encode())
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def chunk(delta, stop=None):
            data = {"choices": [{"index": 0, "delta": delta, "finish_reason": stop}]}
            self.wfile.write(b"data: " + json.dumps(data).encode() + b"\n\n")
            self.wfile.flush()

        if index == 0:
            arrived[index].set()
            assert first_reasoning.wait(20)
        chunk({"reasoning_content": f"working {index + 1}"})
        arrived[index].set()
        if index == 0:
            assert first_stream.wait(20)
            for line in range(35):
                chunk({"content": f"native stream line {line}\n"})
                time.sleep(0.025)
        if index == 1:
            command = (
                "1..40 | ForEach-Object { Write-Output ('native log '+$_) }; "
                "Start-Sleep -Seconds 3; Write-Output 'tool finished'"
            )
            chunk({"tool_calls": [{"index": 0, "id": "live-tool", "type": "function",
                "function": {"name": "bash", "arguments": json.dumps({"command": command})}}]})
            chunk({}, "tool_calls")
        elif index in (0, 2, 3):
            assert release[index].wait(30), index
            try:
                chunk({"content": f"model round {index + 1} finished"}, "stop")
            except (BrokenPipeError, ConnectionResetError):
                if index == 3:
                    return
                raise
        else:
            chunk({"content": f"post-task answer {index}"}, "stop")
        try:
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            if index != 3:
                raise


class Coord(ctypes.Structure):
    _fields_ = [("x", ctypes.c_short), ("y", ctypes.c_short)]


class Rect(ctypes.Structure):
    _fields_ = [
        ("left", ctypes.c_short), ("top", ctypes.c_short),
        ("right", ctypes.c_short), ("bottom", ctypes.c_short),
    ]


class Info(ctypes.Structure):
    _fields_ = [
        ("size", Coord), ("cursor", Coord), ("attrs", wintypes.WORD),
        ("window", Rect), ("max_size", Coord),
    ]


class Key(ctypes.Structure):
    _fields_ = [
        ("down", wintypes.BOOL), ("repeat", wintypes.WORD), ("vk", wintypes.WORD),
        ("scan", wintypes.WORD), ("char", wintypes.WCHAR), ("state", wintypes.DWORD),
    ]


class Event(ctypes.Union):
    _fields_ = [("key", Key), ("raw", ctypes.c_byte * 16)]


class Input(ctypes.Structure):
    _fields_ = [("typ", wintypes.WORD), ("event", Event)]


kernel = ctypes.WinDLL("kernel32", use_last_error=True)
kernel.AttachConsole.argtypes = [wintypes.DWORD]
kernel.AttachConsole.restype = wintypes.BOOL
kernel.CreateFileW.argtypes = [
    wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
    wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
]
kernel.CreateFileW.restype = wintypes.HANDLE
kernel.GetConsoleScreenBufferInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(Info)]
kernel.GetConsoleScreenBufferInfo.restype = wintypes.BOOL
kernel.ReadConsoleOutputCharacterW.argtypes = [
    wintypes.HANDLE, wintypes.LPWSTR, wintypes.DWORD, Coord,
    ctypes.POINTER(wintypes.DWORD),
]
kernel.ReadConsoleOutputCharacterW.restype = wintypes.BOOL
kernel.WriteConsoleInputW.argtypes = [
    wintypes.HANDLE, ctypes.POINTER(Input), wintypes.DWORD,
    ctypes.POINTER(wintypes.DWORD),
]
kernel.WriteConsoleInputW.restype = wintypes.BOOL
kernel.SetConsoleWindowInfo.argtypes = [
    wintypes.HANDLE, wintypes.BOOL, ctypes.POINTER(Rect),
]
kernel.SetConsoleWindowInfo.restype = wintypes.BOOL
kernel.CloseHandle.argtypes = [wintypes.HANDLE]
kernel.CloseHandle.restype = wintypes.BOOL


def wincheck(ok):
    if not ok:
        raise ctypes.WinError(ctypes.get_last_error())


def open_console(name):
    handle = kernel.CreateFileW(name, 0xC0000000, 3, None, 3, 0, None)
    if handle in (0, ctypes.c_void_p(-1).value):
        raise ctypes.WinError(ctypes.get_last_error())
    return handle


class Console:
    def __init__(self, proc):
        kernel.FreeConsole()
        deadline = time.monotonic() + 10
        while not kernel.AttachConsole(proc.pid):
            if proc.poll() is not None:
                raise RuntimeError(f"yak exited {proc.returncode} before attach")
            if time.monotonic() > deadline:
                raise ctypes.WinError(ctypes.get_last_error())
            time.sleep(0.15)
        self.output = open_console("CONOUT$")
        self.input = open_console("CONIN$")

    def close(self):
        kernel.CloseHandle(self.output)
        kernel.CloseHandle(self.input)
        kernel.FreeConsole()

    def info(self):
        info = Info()
        wincheck(kernel.GetConsoleScreenBufferInfo(self.output, ctypes.byref(info)))
        return info

    def screen(self):
        info = self.info()
        width = info.window.right - info.window.left + 1
        rows = []
        for y in range(info.window.top, info.window.bottom + 1):
            buffer = ctypes.create_unicode_buffer(width + 1)
            read = wintypes.DWORD()
            wincheck(kernel.ReadConsoleOutputCharacterW(
                self.output, buffer, width, Coord(info.window.left, y), ctypes.byref(read)
            ))
            rows.append(buffer.value.rstrip())
        return rows

    def check(self, predicate, description, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            rows = self.screen()
            if predicate(rows):
                return rows
            time.sleep(0.05)
        raise AssertionError((description, rows))

    def shorten(self):
        info = self.info()
        rect = Rect(info.window.left, info.window.top, info.window.right,
                    min(info.window.top + 13, info.window.bottom))
        wincheck(kernel.SetConsoleWindowInfo(self.output, True, ctypes.byref(rect)))

    def write(self, text):
        records = (Input * len(text))()
        keys = {"\r": 13, "\t": 9, "\x1b": 27, "\x03": 67}
        for i, ch in enumerate(text):
            vk = ord(ch.upper()) if ch.isascii() and ch.isalpha() else keys.get(ch, 0)
            records[i].typ = 1
            records[i].event.key = Key(1, 1, vk, 0, ch, 0)
        count = wintypes.DWORD()
        wincheck(kernel.WriteConsoleInputW(self.input, records, len(records), ctypes.byref(count)))
        assert count.value == len(records)

    def arrow(self, vk):
        record = Input()
        record.typ = 1
        record.event.key = Key(1, 1, vk, 0, "\0", 0x100)
        count = wintypes.DWORD()
        wincheck(kernel.WriteConsoleInputW(self.input, ctypes.byref(record), 1, ctypes.byref(count)))




STATUS_WORDS = (
    "Ready",
    "Thinking",
    "Running",
    "Waiting",
    "Compacting",
    "Interrupted",
    "Error",
)


def is_status_row(row):
    text = row.strip()
    return text.startswith("\u25cf ") and text[2:] in STATUS_WORDS


def find_footer(rows):
    """Return (status_index, input_index) for the current status + composer.
    Works for both the live task footer and the idle prompt, wherever the
    content currently ends (not anchored to the window bottom)."""
    for i in range(len(rows) - 2, -1, -1):
        if is_status_row(rows[i]):
            if rows[i + 1].startswith(">"):
                return i, i + 1
    return None


def status_has(rows, needle):
    foot = find_footer(rows)
    return foot is not None and needle in rows[foot[0]]


def composer_has(rows, needle):
    foot = find_footer(rows)
    return foot is not None and needle in rows[foot[1]]


compact_requests = []
compact_summaries = 0


def _message_text(content):
    if isinstance(content, list):
        return " ".join(
            part.get("text", "") for part in content if isinstance(part, dict)
        )
    return content or ""


class CompactHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, *args):
        pass

    def _sse(self, write):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        try:
            write(lambda delta, stop=None: self.wfile.write(
                b"data: " + json.dumps(
                    {"choices": [{"index": 0, "delta": delta, "finish_reason": stop}]}
                ).encode("utf-8") + b"\n\n"
            ) or self.wfile.flush())
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

    def do_POST(self):
        global compact_summaries
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = body.get("messages", [])
        if any(
            message.get("role") == "system"
            and "context summarization assistant" in _message_text(message.get("content"))
            for message in messages
        ):
            compact_summaries += 1

            def summary_write(chunk):
                time.sleep(1.4)
                chunk({"content": "summary of earlier console rounds\n"})
                chunk({}, "stop")

            self._sse(summary_write)
            return
        compact_requests.append(body)
        round_number = len(compact_requests)

        def main_write(chunk):
            if round_number <= 8:
                command = (
                    "1..60 | ForEach-Object { Write-Output "
                    f"'compact-round-{round_number} 自动压缩期间持续输出唯一行 "
                    f"{round_number}-' + $_ }}"
                )
                chunk({"content": f"round {round_number}\n"})
                chunk({"tool_calls": [{
                    "index": 0,
                    "id": f"compact-{round_number}",
                    "type": "function",
                    "function": {"name": "bash", "arguments": json.dumps({"command": command})},
                }]})
                chunk({}, "tool_calls")
            else:
                chunk({"content": "COMPACT-OK\n"})
                chunk({}, "stop")

        self._sse(main_write)


def run_compaction_probe(binary):
    server = ThreadingHTTPServer(("127.0.0.1", 0), CompactHandler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    proc = None
    console = None
    try:
        with tempfile.TemporaryDirectory(prefix="yak-native-compact-") as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            (user / "config.json").write_text(json.dumps({
                "providers": {"mock": {"kind": "openai-compat", "api_key": "test",
                    "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                    "models": ["m"]}},
                "models": {"default": "mock/m",
                    "options": {"mock/m": {"context_window": 7000}}},
            }), encoding="utf-8")
            env = {**os.environ, "YAK_USER_PATH": str(user), "TERM": "xterm-256color"}
            env.pop("NO_COLOR", None)
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = 0
            proc = subprocess.Popen([binary, "--approval", "allow"], cwd=work, env=env,
                                    creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=startup)
            console = Console(proc)
            console.check(lambda r: status_has(r, "Ready") and composer_has(r, ">"),
                          "compaction startup")
            console.write("compact stream probe\r")
            deadline = time.monotonic() + 120
            draft_sent = False
            seen = set()
            rows = []
            while time.monotonic() < deadline:
                rows = console.screen()
                foot = find_footer(rows)
                if foot:
                    seen.add(rows[foot[0]].strip()[2:])
                    if rows[foot[0]].strip() == "\u25cf Compacting" and not draft_sent:
                        console.write("compress draft")
                        draft_sent = True
                if any("COMPACT-OK" in row for row in rows) and status_has(rows, "Ready"):
                    break
                time.sleep(0.03)
            else:
                raise AssertionError(("compaction did not finish", seen, rows[-12:]))
            assert "Compacting" in seen, f"Compacting never appeared: {seen}"
            assert draft_sent, f"Compacting was never stable enough for a draft: {seen}"
            assert any("compress draft" in row for row in rows), (
                "compaction lost the live draft", rows[-12:]
            )
            assert compact_summaries >= 1, compact_summaries
            assert len(compact_requests) >= 2, len(compact_requests)
            console.write("\x15")
            console.check(lambda r: status_has(r, "Ready") and composer_has(r, ">")
                          and not composer_has(r, "compress draft"), "clear compaction draft")
            console.write("/exit\r")
            assert proc.wait(timeout=10) == 0
            print("Native console compacting phase passed", flush=True)
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=10)
        if console:
            console.close()
        server.shutdown()
        server.server_close()


def main(binary):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-native-console-") as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            (user / "config.json").write_text(json.dumps({
                "providers": {"mock": {"kind": "openai-compat", "api_key": "test",
                    "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                    "models": ["test-model"]}},
                "models": {"default": "mock/test-model"},
            }), encoding="utf-8")
            env = {**os.environ, "YAK_USER_PATH": str(user), "TERM": "xterm-256color"}
            env.pop("NO_COLOR", None)
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = 0
            proc = subprocess.Popen([binary, "--approval", "allow"], cwd=work, env=env,
                                    creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=startup)
            console = None
            try:
                console = Console(proc)
                rows = console.check(lambda r: any("mock/test-model" in x for x in r)
                                     and status_has(r, "Ready") and composer_has(r, ">"),
                                     "startup Ready")
                assert sum(is_status_row(x) for x in rows) == 1, rows
                assert all("Enter: supplement" not in x and "arrows select" not in x for x in rows), rows
                console.shorten()
                time.sleep(0.25)

                # A supplement joins the running task while a separate draft
                # stays in the composer until the idle prompt returns.
                console.write("native console task\r")
                assert arrived[0].wait(15), "first request never arrived"
                console.check(lambda r: status_has(r, "Waiting") and composer_has(r, ">"),
                              "waiting before first token")
                first_reasoning.set()
                console.check(lambda r: status_has(r, "Thinking") and composer_has(r, ">"),
                              "reasoning status")
                first_stream.set()
                console.check(lambda r: status_has(r, "Running") and composer_has(r, ">"),
                              "streaming status")
                console.check(lambda r: any("native stream line 34" in x for x in r)
                              and status_has(r, "Running") and composer_has(r, ">"),
                              "footer after 35 streamed rows")
                console.write("supplement for next round\r")
                console.check(lambda r: composer_has(r, "1 pending"), "supplement queued")
                console.write("draft after task")
                rows = console.check(lambda r: composer_has(r, "draft after task")
                                     and status_has(r, "Running"), "draft during task")
                assert sum(is_status_row(x) for x in rows) == 1, rows
                assert all("Enter: supplement" not in x and "arrows select" not in x for x in rows), rows
                release[0].set()
                assert arrived[1].wait(15), "supplemented request never arrived"
                assert "supplement for next round" in json.dumps(requests[1]), requests[1]
                console.check(lambda r: status_has(r, "Running")
                              and composer_has(r, "draft after task"),
                              "tool status and draft")
                assert arrived[2].wait(20), "no request after tool"
                console.check(lambda r: status_has(r, "Thinking")
                              and composer_has(r, "draft after task"),
                              "draft while provider waits")
                release[2].set()
                rows = console.check(lambda r: any("model round 3 finished" in x for x in r)
                                     and status_has(r, "Ready")
                                     and composer_has(r, "draft after task"),
                                     "draft restored at Ready")
                assert sum(is_status_row(x) for x in rows) == 1, rows
                assert all("Enter: supplement" not in x and "arrows select" not in x for x in rows), rows
                assert len(requests) == 3, len(requests)

                # Ctrl-U clears only the idle draft; the next task can interrupt
                # and the status stays Interrupted at the idle prompt.
                console.write("\x15")
                console.check(lambda r: composer_has(r, ">")
                              and not composer_has(r, "draft after task"), "clear draft")
                console.write("interrupt test\r")
                assert arrived[3].wait(15), "interrupt task never started"
                console.check(lambda r: (status_has(r, "Thinking") or status_has(r, "Running")
                                         or status_has(r, "Waiting")) and composer_has(r, ">"),
                              "running task before interrupt")
                console.write("\x03")
                console.check(lambda r: status_has(r, "Interrupted"), "interrupted status")
                release[3].set()
                console.check(lambda r: status_has(r, "Interrupted") and composer_has(r, ">"),
                              "interrupted idle prompt")

                # A provider refusal is Error, then a new task returns to Ready.
                console.write("error test\r")
                assert arrived[4].wait(15), "error probe never arrived"
                console.check(lambda r: status_has(r, "Error") and composer_has(r, ">"),
                              "terminal error status")
                console.write("recovery task\r")
                assert arrived[5].wait(15), "recovery task never started"
                console.check(lambda r: any("post-task answer 5" in x for x in r)
                              and status_has(r, "Ready") and composer_has(r, ">"),
                              "recovery to Ready")
                assert len(requests) == 6, len(requests)
                console.write("/exit\r")
                assert proc.wait(timeout=10) == 0
                print("Native console live footer and task phases passed", flush=True)
            finally:
                first_reasoning.set()
                first_stream.set()
                for gate in release:
                    gate.set()
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
                if console:
                    console.close()
    finally:
        server.shutdown()
        server.server_close()
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    target = str(Path(sys.argv[1]).resolve())
    code = main(target)
    if code:
        raise SystemExit(code)
    raise SystemExit(run_compaction_probe(target))
