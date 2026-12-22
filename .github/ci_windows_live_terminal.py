"""Native Windows console regression for the fixed live input footer.

Run with python .github/ci_windows_live_terminal.py target/release/yak.exe.
Pass --late-setting to test cancelling the picker and changing effort after
the final request has already started.
The child uses an isolated cwd, local mock model and hidden console; read the
actual console buffer rather than inferring screen position from ANSI output.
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
        elif index <= 4:
            assert release[index].wait(30), index
            try:
                chunk({"content": f"model round {index + 1} finished"}, "stop")
            except (BrokenPipeError, ConnectionResetError):
                if index == 3:
                    return
                raise
        else:
            # Two ordinary tasks after the terminal error: each follows an idle
            # /th completion and selection and proves the effort rides the
            # request and is saved for the next conversation.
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




def find_footer(rows):
    """Return (status_index, input_index) for the current status + composer.
    Works for both the live task footer and the idle prompt, wherever the
    content currently ends (not anchored to the window bottom)."""
    status_words = ("Ready", "Thinking", "Running", "Waiting", "Interrupted", "Error")
    for i in range(len(rows) - 2, -1, -1):
        if "Thinking:" in rows[i] and any(w in rows[i] for w in status_words):
            if rows[i + 1].startswith(">"):
                return i, i + 1
    return None


def status_has(rows, needle):
    foot = find_footer(rows)
    return foot is not None and needle in rows[foot[0]]


def composer_has(rows, needle):
    foot = find_footer(rows)
    return foot is not None and needle in rows[foot[1]]


def main(binary, late_setting=False):
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-native-console-") as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            config = user / "config.json"
            config.write_text(json.dumps({
                "providers": {"mock": {"kind": "openai-compat", "api_key": "test",
                    "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                    "models": ["test-model"]}},
                "models": {"default": "mock/test-model",
                    "options": {"mock/test-model": {"thinking_levels": '["low","high"]'}}},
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
                console.check(lambda rows: any("mock/test-model" in x for x in rows)
                              and status_has(rows, "Ready")
                              and status_has(rows, "Thinking: Default"),
                              "startup Ready")
                console.shorten()
                time.sleep(0.25)
                console.write("/thinking high\r")
                console.check(lambda rows: any("thinking" in x and "high" in x for x in rows),
                              "set initial effort")
                console.write("native console task\r")
                assert arrived[0].wait(15)
                console.check(lambda r: composer_has(r, ">") and status_has(r, "Waiting")
                              and status_has(r, "Thinking: High"), "waiting before first token")
                first_reasoning.set()
                console.check(lambda r: status_has(r, "Thinking")
                              and status_has(r, "Thinking: High"), "reasoning status")
                first_stream.set()
                console.check(lambda r: status_has(r, "Running") and composer_has(r, ">"),
                              "streaming status")
                # Re-opening /thinking must work even if an earlier picker
                # was left open. Typing a new command returns to the editor.
                console.write("/th\t\r")
                console.check(lambda r: composer_has(r, "[High]"), "first live picker")
                console.write("/th\t")
                console.check(lambda r: composer_has(r, "/thinking")
                              and not composer_has(r, "Thinking:"),
                              "repeat Tab completion while previous picker is open")
                console.write("\r")
                console.check(lambda r: composer_has(r, "[High]")
                              and not composer_has(r, "/thinking"),
                              "reopened live picker")
                console.arrow(0x26)
                console.check(lambda r: composer_has(r, "[Low]"), "select low")
                console.write("\r")
                rows = console.check(lambda r: status_has(r, "High \u2192 Low")
                                     and composer_has(r, ">"),
                                     "live effort selection")
                console.write("/th\t\r")
                console.check(lambda r: composer_has(r, "[Low]"), "picker after confirmed selection")
                console.write("\x1b")
                console.check(lambda r: composer_has(r, ">")
                              and not composer_has(r, "Thinking:"), "cancel repeated picker")
                assert sum("\u25cf " in x and "Thinking:" in x for x in rows) == 1, rows
                assert all("Enter: supplement" not in x and "arrows select" not in x for x in rows), rows
                console.check(lambda r: any("native stream line 34" in x for x in r)
                              and status_has(r, "High \u2192 Low")
                              and composer_has(r, ">"),
                              "footer after 35 streamed rows")
                console.write("supplement for next round\r")
                console.check(lambda r: composer_has(r, "1 pending"), "supplement")
                release[0].set()
                assert arrived[1].wait(15)
                assert requests[0]["reasoning_effort"] == "high"
                assert requests[1]["reasoning_effort"] == "low"
                console.check(lambda r: status_has(r, "Running") and composer_has(r, ">"),
                              "tool status above composer")
                console.write("/th\t\r")
                console.check(lambda r: composer_has(r, "[Low]")
                              and composer_has(r, ">"), "live picker")
                console.arrow(0x28)
                console.check(lambda r: composer_has(r, "[High]"), "arrow select high")
                if late_setting:
                    console.write("\x1b")
                    console.check(lambda r: composer_has(r, ">")
                                  and not composer_has(r, "Thinking:"), "cancel picker")
                else:
                    console.write("\r")
                    console.check(lambda r: status_has(r, "Low \u2192 High"),
                                  "new selection pending")
                console.write("draft during tool")
                console.check(lambda r: composer_has(r, "draft during tool"),
                              "draft during tool")
                assert arrived[2].wait(20), "no third model request"
                expected = "low" if late_setting else "high"
                assert requests[2]["reasoning_effort"] == expected, requests[2]
                console.check(lambda r: composer_has(r, "draft during tool")
                              and status_has(r, f"Thinking: {expected.title()}"),
                              "draft after tool")
                if late_setting:
                    console.write("\x15/thinking high\r")
                    console.check(lambda r: status_has(r, "Low \u2192 High"),
                                  "selection after final request")
                    console.write("draft during tool")
                release[2].set()
                console.check(lambda r: any(x == "> draft during tool" and i > 0
                              and "Ready" in r[i-1] and "Thinking: High" in r[i-1]
                              for i, x in enumerate(r))
                              and any("model round 3 finished" in x for x in r),
                              "draft after completion and Ready")
                assert len(requests) == 3
                assert json.loads(config.read_text(encoding="utf-8"))["models"]["thinking"] == "high"
                console.write("\x15/th\t")
                console.check(lambda r: any(x == "> /thinking" for x in r), "idle completion after task")
                console.write("\r")
                console.check(lambda r: any("thinking:" in x for x in r), "idle picker after task")
                console.write("\x1b")
                time.sleep(0.25)
                console.write("interrupt test\r")
                assert arrived[3].wait(15)
                console.check(lambda r: status_has(r, "Thinking"),
                              "thinking before interrupt")
                console.write("\x03")
                console.check(lambda r: any("Interrupted" in x and "Thinking: High" in x for x in r),
                              "interrupted status")
                release[3].set()
                console.check(lambda r: any(x.startswith(">") and i > 0
                              and "Interrupted" in r[i-1] for i, x in enumerate(r)),
                              "interrupted idle prompt")
                console.write("error test\r")
                assert arrived[4].wait(15)
                console.check(lambda r: any(x.startswith(">") and i > 0
                              and "Error" in r[i-1] and "Thinking: High" in r[i-1]
                              for i, x in enumerate(r)), "terminal error status")

                # Consecutive idle conversations: /th must complete, open the
                # picker, and apply the selection every time, not just once.
                def tail_line(rows):
                    return next((row for row in reversed(rows) if row.strip()), "")

                console.write("/th\t")
                console.check(lambda r: tail_line(r) == "> /thinking",
                              "idle completion after error")
                console.write("\r")
                console.check(lambda r: any("thinking:" in x for x in r),
                              "idle picker after error")
                console.write("\x1b[B")
                time.sleep(0.15)
                console.write("\x1b[B")
                time.sleep(0.15)
                console.write("\r")
                console.check(lambda r: any("thinking \u2192 low" in x for x in r),
                              "idle picker selects low after error")
                assert json.loads(config.read_text(encoding="utf-8"))["models"]["thinking"] == "low"
                console.write("post error one\r")
                assert arrived[5].wait(15)
                console.check(lambda r: any("post-task answer 5" in x for x in r)
                              and any("Ready" in x and "Thinking: Low" in x for x in r),
                              "first idle-selected task")
                assert requests[5]["reasoning_effort"] == "low"
                console.write("/th\t")
                console.check(lambda r: tail_line(r) == "> /thinking",
                              "second consecutive idle completion")
                console.write("\r")
                console.check(lambda r: any("thinking:" in x for x in r),
                              "second consecutive idle picker")
                console.write("\x1b[B")
                time.sleep(0.15)
                console.write("\x1b[B")
                time.sleep(0.15)
                console.write("\r")
                console.check(lambda r: any("thinking \u2192 high" in x for x in r),
                              "second consecutive idle selection")
                assert json.loads(config.read_text(encoding="utf-8"))["models"]["thinking"] == "high"
                console.write("post error two\r")
                assert arrived[6].wait(15)
                console.check(lambda r: any("post-task answer 6" in x for x in r)
                              and any("Ready" in x and "Thinking: High" in x for x in r),
                              "second idle-selected task")
                assert requests[6]["reasoning_effort"] == "high"
                assert len(requests) == 7
                console.write("/exit\r")
                assert proc.wait(timeout=10) == 0
                print("Native console live footer and thinking steering passed", flush=True)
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


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve()), "--late-setting" in sys.argv[2:])
