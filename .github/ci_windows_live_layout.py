#!/usr/bin/env python3
"""Native Windows console layout regression for the inline live footer.

Run with python .github/ci_windows_live_layout.py target/release/yak.exe

Covers the natural continuous layout:
  * blank/short sessions keep the composer right after content, blank below
  * streaming lines push the status bar/input down one row at a time
  * the composer reaches the bottom only after content fills the window
  * long wrapped/partial stream chunks continue the same line
  * vertical and horizontal resizes keep exactly one footer, no gap/offset
  * background streaming honours a user-scrolled viewport and flushes later
  * multi-line idle input renders on consecutive rows
"""

from __future__ import annotations

import ctypes
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

if os.name != "nt":
    print("Native Windows console layout test skipped on this platform")
    sys.exit(0)

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / ".github"))
import ci_windows_live_terminal as wt  # noqa: E402

GROW_LINES = 16
grow_proceed = threading.Event()
grow_finish = threading.Event()
resize_started = threading.Event()
resize_continue = threading.Event()
slow_started = threading.Event()
slow_proceed = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = ""
        for message in reversed(body.get("messages", [])):
            if message.get("role") == "user":
                prompt = message.get("content") or ""
                if isinstance(prompt, list):
                    prompt = " ".join(
                        part.get("text", "") for part in prompt if isinstance(part, dict)
                    )
                break
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def send(delta, stop=None):
            data = {"choices": [{"index": 0, "delta": delta, "finish_reason": stop}]}
            self.wfile.write(b"data: " + json.dumps(data).encode() + b"\n\n")
            self.wfile.flush()

        try:
            if "grow task" in prompt:
                for n in range(GROW_LINES):
                    if n > 0:
                        grow_proceed.wait(30)
                        grow_proceed.clear()
                    send({"content": f"grow line {n}\n"})
                grow_finish.wait(30)
                send({}, "stop")
            elif "partial task" in prompt:
                for chunk in ("alpha ", "beta ", "gamma\n"):
                    send({"content": chunk})
                    time.sleep(0.04)
                send({}, "stop")
            elif "resize task" in prompt:
                for n in range(3):
                    send({"content": f"resize line {n}\n"})
                resize_started.set()
                resize_continue.wait(20)
                for n in range(3, 9):
                    send({"content": f"resize line {n}\n"})
                send({}, "stop")
            elif "scroll task" in prompt:
                for n in range(3):
                    send({"content": f"scroll line {n}\n"})
                slow_started.set()
                slow_proceed.wait(20)
                for n in range(3, 30):
                    send({"content": f"scroll line {n}\n"})
                    time.sleep(0.03)
                send({}, "stop")
            elif "short task" in prompt:
                send({"content": "short answer\n"})
                send({}, "stop")
            else:
                send({"content": "ok\n"})
                send({}, "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except Exception:
            pass


def find_footer(rows):
    words = ("Ready", "Thinking", "Running", "Waiting", "Interrupted", "Error")
    for i in range(len(rows) - 2, -1, -1):
        if "Thinking:" in rows[i] and any(w in rows[i] for w in words):
            if rows[i + 1].startswith(">"):
                return i, i + 1
    return None


def status_rows(rows):
    words = ("Ready", "Thinking", "Running", "Waiting", "Interrupted", "Error")
    return [
        i
        for i, row in enumerate(rows)
        if "Thinking:" in row and any(f"\u25cf {w}" in row for w in words)
    ]


def footer_info(rows):
    foot = find_footer(rows)
    if foot is None:
        return None
    trailing_blank = all(not row.strip() for row in rows[foot[1] + 1 :])
    return foot, trailing_blank


def set_window_rows(console, height):
    info = console.info()
    top = info.window.top
    rect = wt.Rect(info.window.left, top, info.window.right, top + height - 1)
    wt.wincheck(wt.kernel.SetConsoleWindowInfo(console.output, True, ctypes.byref(rect)))


def set_window_cols(console, width):
    info = console.info()
    rect = wt.Rect(info.window.left, info.window.top, info.window.left + width - 1, info.window.bottom)
    wt.wincheck(wt.kernel.SetConsoleWindowInfo(console.output, True, ctypes.byref(rect)))


def check_footer_once(rows, description):
    foot = find_footer(rows)
    assert foot is not None, (description, rows)
    assert len(status_rows(rows)) == 1, (description, status_rows(rows), rows)
    assert rows[foot[1]].startswith(">"), (description, rows[foot[1]], rows)
    return foot


def main(binary: str) -> int:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-layout-", ignore_cleanup_errors=True) as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            (user / "config.json").write_text(
                json.dumps(
                    {
                        "providers": {
                            "mock": {
                                "kind": "openai-compat",
                                "api_key": "test",
                                "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                                "models": ["m"],
                            }
                        },
                        "models": {
                            "default": "mock/m",
                            "options": {"mock/m": {"thinking_levels": '["low","high"]'}},
                        },
                    }
                ),
                encoding="utf-8",
            )
            env = {**os.environ, "YAK_USER_PATH": str(user), "TERM": "xterm-256color"}
            env.pop("NO_COLOR", None)
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = 0
            proc = subprocess.Popen(
                [binary, "--approval", "allow"],
                cwd=work,
                env=env,
                creationflags=subprocess.CREATE_NEW_CONSOLE,
                startupinfo=startup,
            )
            console = None
            try:
                console = wt.Console(proc)
                console.check(lambda r: find_footer(r) is not None, "startup footer")
                set_window_rows(console, 20)
                time.sleep(0.35)

                # 1. Blank/short startup: composer follows the banner, blank
                #    rows remain below it instead of being pinned to the bottom.
                rows = console.screen()
                foot = check_footer_once(rows, "startup layout")
                assert foot[1] < len(rows) - 1, ("startup footer pinned to bottom", rows)
                assert all(not row.strip() for row in rows[foot[1] + 1 :]), rows
                assert foot[1] <= 10, ("composer should follow the banner", foot, rows)

                # 2. Short conversation: the next prompt follows the answer,
                #    still with blank space below it.
                console.write("short task\r")
                console.check(
                    lambda r: any("short answer" in x for x in r)
                    and find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]],
                    "short task done",
                )
                time.sleep(0.15)
                rows = console.screen()
                foot = check_footer_once(rows, "short task layout")
                answer_row = next(i for i, row in enumerate(rows) if "short answer" in row)
                assert foot[0] > answer_row, (answer_row, foot, rows)
                assert foot[1] < len(rows) - 1, ("short footer pinned", foot, rows)
                assert all(not row.strip() for row in rows[foot[1] + 1 :]), rows

                # 3. Streaming transition: each new line pushes the footer down
                #    by exactly one row until the bottom, then the terminal
                #    scrolls normally with the footer at the bottom.
                console.write("grow task\r")
                console.check(lambda r: any("grow line 0" in x for x in r), "first stream line")
                previous = None
                reached_bottom = False
                for n in range(GROW_LINES):
                    if n > 0:
                        grow_proceed.set()
                    console.check(
                        lambda r, n=n: any(f"grow line {n}" in x for x in r)
                        and find_footer(r) is not None
                        and "Running" in r[find_footer(r)[0]],
                        f"grow line {n}",
                    )
                    time.sleep(0.12)
                    rows = console.screen()
                    foot = check_footer_once(rows, f"grow line {n} layout")
                    assert rows[foot[0] - 1].strip().endswith(f"grow line {n}"), (
                        n,
                        rows[foot[0] - 1],
                        rows,
                    )
                    if previous is not None:
                        assert foot[1] >= previous, ("footer moved up", previous, foot, rows)
                        if not reached_bottom and foot[1] < len(rows) - 1:
                            assert foot[1] == previous + 1, (
                                "footer should advance one row per new line",
                                previous,
                                foot,
                                rows,
                            )
                    if foot[1] < len(rows) - 1:
                        assert all(not row.strip() for row in rows[foot[1] + 1 :]), rows
                    else:
                        reached_bottom = True
                    previous = foot[1]
                assert reached_bottom, ("content never pushed the footer to the bottom", previous)
                grow_finish.set()
                console.check(
                    lambda r: find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]],
                    "grow task done",
                )
                time.sleep(0.15)
                rows = console.screen()
                check_footer_once(rows, "grow task idle layout")

                # 4. Partial stream chunks continue the same line without gaps,
                #    duplicates or an extra blank row before the footer.
                console.write("partial task\r")
                console.check(
                    lambda r: any(row.strip() == "alpha beta gamma" for row in r)
                    and find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]],
                    "partial stream line",
                )
                rows = console.screen()
                foot = check_footer_once(rows, "partial layout")
                text_row = next(i for i, row in enumerate(rows) if row.strip() == "alpha beta gamma")
                assert foot[0] > text_row, (text_row, foot, rows)

                # 5. Resize an idle/filled window: expanding leaves the footer
                #    right after content with blank rows below; shrinking keeps
                #    the footer visible and unique.
                set_window_rows(console, 30)
                time.sleep(0.35)
                rows = console.screen()
                foot = check_footer_once(rows, "expand layout")
                assert foot[1] < len(rows) - 1, ("expanded footer pinned", foot, len(rows))
                assert all(not row.strip() for row in rows[foot[1] + 1 :]), rows
                set_window_rows(console, 12)
                time.sleep(0.35)
                rows = console.screen()
                foot = check_footer_once(rows, "shrink layout")
                assert foot[1] == len(rows) - 1, ("shrunk footer not at bottom", foot, len(rows))
                set_window_rows(console, 20)
                time.sleep(0.35)
                rows = console.screen()
                check_footer_once(rows, "restore height layout")

                # 6. Resize while a task is live, including a horizontal
                #    narrow/restore: one footer, no gap, no duplicated status.
                console.write("resize task\r")
                assert resize_started.wait(15)
                console.check(lambda r: any("resize line 2" in x for x in r), "resize stream ready")
                time.sleep(0.15)
                rows = console.screen()
                foot = check_footer_once(rows, "live before resize")
                assert rows[foot[0] - 1].strip().endswith("resize line 2"), rows
                set_window_rows(console, 28)
                time.sleep(0.35)
                rows = console.screen()
                foot = check_footer_once(rows, "live expanded")
                assert rows[foot[0] - 1].strip().endswith("resize line 2"), rows
                assert foot[1] < len(rows) - 1, ("live expanded pinned", foot, len(rows))
                set_window_cols(console, 60)
                time.sleep(0.35)
                rows = console.screen()
                foot = check_footer_once(rows, "live narrowed")
                assert len(rows[0]) <= 60, rows
                set_window_cols(console, 120)
                time.sleep(0.2)
                set_window_rows(console, 14)
                time.sleep(0.35)
                rows = console.screen()
                foot = check_footer_once(rows, "live shrunk")
                assert "Running" in rows[foot[0]], rows
                resize_continue.set()
                console.check(
                    lambda r: any("resize line 8" in x for x in r)
                    and find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]],
                    "resize task done",
                )
                time.sleep(0.15)
                rows = console.screen()
                check_footer_once(rows, "resize done layout")
                set_window_rows(console, 20)
                time.sleep(0.3)
                check_footer_once(console.screen(), "post resize layout")

                # 7. Manual scrollback: scrolling up while a task streams keeps
                #    the viewport where the user put it; returning to the bottom
                #    flushes the deferred output in order.
                console.write("scroll task\r")
                assert slow_started.wait(15)
                console.check(lambda r: any("scroll line 2" in x for x in r), "scroll lines ready")
                time.sleep(0.12)
                info = console.info()
                view_top = info.window.top
                height = info.window.bottom - info.window.top
                scroll_top = max(0, view_top - 5)
                window = info.window
                scrolled = wt.Rect(window.left, scroll_top, window.right, scroll_top + height)
                wt.wincheck(wt.kernel.SetConsoleWindowInfo(console.output, True, ctypes.byref(scrolled)))
                time.sleep(0.15)
                scrolled_top = console.info().window.top
                slow_proceed.set()
                time.sleep(0.6)
                during = console.info()
                assert during.window.top == scrolled_top, (
                    "background output yanked the scrolled viewport",
                    scrolled_top,
                    during.window.top,
                )
                # While scrolled up the footer may be below the viewport; the
                # important invariant is that the viewport stayed where the
                # user put it (checked above).
                # return to the live bottom: deferred output + footer redraw
                original = wt.Rect(window.left, view_top, window.right, view_top + height)
                wt.wincheck(wt.kernel.SetConsoleWindowInfo(console.output, True, ctypes.byref(original)))
                console.check(
                    lambda r: any("scroll line 29" in x for x in r)
                    and find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]],
                    "deferred stream flushed after scroll back",
                )
                rows = console.screen()
                check_footer_once(rows, "post scroll layout")

                # 8. Multi-line idle input renders on consecutive rows and is
                #    cleared without leaving a stale status/input region.
                console.write("line one\nline two")
                console.check(
                    lambda r: any("line one" in x for x in r)
                    and any("line two" in x for x in r),
                    "multiline input",
                )
                console.write("\x03")
                time.sleep(0.25)
                rows = console.screen()
                check_footer_once(rows, "after multiline clear")

                console.write("/exit\r")
                assert proc.wait(timeout=10) == 0
                print("Native console inline layout passed", flush=True)
            finally:
                grow_proceed.set()
                grow_finish.set()
                resize_continue.set()
                slow_proceed.set()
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
    raise SystemExit(main(str(Path(sys.argv[1]).resolve())))
