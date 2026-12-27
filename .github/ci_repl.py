"""Interactive REPL smoke over a real pty (unix only; prints a skip on
Windows): an SSE mock answers the agent REPL while the script drives real
keystrokes and checks the wire, the history file and the drawn screen —
multiline keys, kitty CSI-u encoded keys, tab completion and the ctrl+g
editor round-trip. Exit code is nonzero on any assertion failure."""

import sys

if sys.platform == "win32":
    print("repl smoke: skipped (Windows)")
    sys.exit(0)

import fcntl
import http.server
import json
import os
import pty
import re
import shutil
import struct
import subprocess
import tempfile
import termios
import threading
import time

PORT = 8199
seen = {}
live_release = threading.Event()


def write_thread(user_dir, thread_id, cwd, prompt):
    """One stored turn, shaped like the agent writes it: the resume list
    reads the last line's cwd and prompt."""
    turn = {
        "id": thread_id,
        "ts": "2026-09-11T10:00:00+00:00",
        "mode": "agent",
        "model": "mock/m-a",
        "cwd": cwd,
        "prompt": prompt,
        "response": "ok from mock",
        "options": [],
        "messages": [
            {"role": "user", "text": prompt, "attachments": []},
            {"role": "assistant", "text": "ok from mock", "tool_calls": []},
        ],
    }
    path = os.path.join(user_dir, "threads", thread_id + ".jsonl")
    with open(path, "w") as f:
        f.write(json.dumps(turn) + "\n")


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path == "/v1/models", self.path
        body = json.dumps({"data": [{"id": "new-flash"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        seen["last_model"] = body.get("model")
        seen["last_auth"] = self.headers.get("Authorization")
        seen["last_effort"] = body.get("reasoning_effort")
        msgs = body.get("messages", [])
        if msgs:
            # the agent appends a volatile `<context>…</context>` budget note
            # as the final turn; the real prompt is the message before it
            last = msgs[-1]
            if isinstance(last.get("content"), str) and last["content"].startswith("<context>"):
                last = msgs[-2] if len(msgs) > 1 else last
            seen.setdefault("prompts", []).append(last.get("content", ""))
            # the full wire history of the latest request, so a lane can
            # assert what a rebuild kept and dropped
            seen["last_msgs"] = msgs
            # the assembled system prompt, so a lane can assert a
            # commands-dir `system:` really shipped (and did not replace the
            # agent's own guidance)
            for m in msgs:
                if m.get("role") == "system":
                    c = m.get("content")
                    seen["system"] = c if isinstance(c, str) else json.dumps(c)
                    break
        if body.get("model") == "m-ckpt":
            # checkpoint lane: every round writes hello.txt, its content
            # naming the round, so /tree's restore has real bytes to undo.
            # the answer turn is recognized by the conversation ending on
            # this round's tool result (earlier rounds' tool messages stay
            # in the history, so "any tool message" would misfire); the
            # volatile <context> note rides last and is skipped first
            hist = list(msgs)
            if hist and hist[-1].get("role") == "user" \
                    and isinstance(hist[-1].get("content"), str) \
                    and hist[-1]["content"].startswith("<context>"):
                hist = hist[:-1]
            if hist and hist[-1].get("role") == "tool":
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "checkpoint round done"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                prompt = ""
                for m in reversed(hist):
                    c = m.get("content")
                    if m.get("role") == "user" and isinstance(c, str) \
                            and not c.startswith("<context>"):
                        prompt = c
                        break
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_ckpt", "type": "function",
                         "function": {"name": "write",
                                      "arguments": json.dumps({
                                          "path": "hello.txt",
                                          "content": f"written during: {prompt}\n"})}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for chunk in chunks:
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if (seen.get("prompts") or [None])[-1] == "live composer probe":
            chunk = {"choices": [{"index": 0, "delta": {"content": "live output above composer\n"}}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.flush()
            assert live_release.wait(15), "live composer smoke did not submit input"
            chunk = {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        else:
            chunk = {"choices": [{"index": 0, "delta": {"content": "ok from mock"}}]}
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")

    def log_message(self, *a):
        pass


OUT = bytearray()
OUT_lock = threading.Lock()
OUT_DONE = threading.Event()


def drain_reader(fd):
    """Read the pty master forever. The REPL redraws on every keystroke and
    macOS's small tty queues block a child whose reader (this script) falls
    behind — a background drain keeps the smoke's own reads from ever
    starving the child's writes."""
    while True:
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        with OUT_lock:
            OUT.extend(data)
    OUT_DONE.set()


def out_bytes():
    with OUT_lock:
        return bytes(OUT)


def read_until(fd, pattern, timeout=15.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if re.search(pattern, out_bytes()):
            return out_bytes()
        if OUT_DONE.is_set():
            break
        time.sleep(0.05)
    raise AssertionError(f"pattern {pattern!r} not seen; tail: {out_bytes()[-400:]!r}")


def send(fd, data):
    os.write(fd, data)


def read_until_after(fd, first, second, timeout=30.0):
    """Wait for `second` only past the first match of `first`. Typing a
    whole line echoes the prompt glyph before the answer marker, so a bare
    `read_until(glyph)` after `read_until(marker)` matches the echo, not
    the round's prompt — anchoring on the marker restores the barrier."""
    rx = re.compile(rb"%b.*%b" % (first, second), re.DOTALL)
    deadline = time.time() + timeout
    while time.time() < deadline:
        if rx.search(out_bytes()):
            return out_bytes()
        if OUT_DONE.is_set():
            break
        time.sleep(0.05)
    raise AssertionError(
        f"pattern {second!r} not seen after {first!r}; "
        f"tail: {out_bytes()[-400:]!r}")


def hand_edited_provider_lane(binary, work, env):
    """A provider block hand-edited on disk is picked up without a restart:
    /model re-reads config for its catalog and credentials, so the next task
    sends the new key."""
    with tempfile.TemporaryDirectory() as user:
        config_path = os.path.join(user, "config.json")
        with open(config_path, "w") as f:
            json.dump({
                "providers": {"mock": {
                    "kind": "openai-compat",
                    "base_url": f"http://127.0.0.1:{PORT}/v1",
                    "api_key": "old-key", "models": ["old-flash"],
                }},
                "models": {"default": "mock/old-flash"},
            }, f)
        seen.clear()
        OUT.clear()
        OUT_DONE.clear()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary], dict(env, YAK_USER_PATH=user))
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()
        try:
            read_until(fd, rb">")
            OUT.clear()
            send(fd, b"verify old key\r")
            read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
            assert seen["last_model"] == "old-flash", seen["last_model"]
            assert seen["last_auth"] == "Bearer old-key", seen["last_auth"]

            with open(config_path, "w") as f:
                json.dump({
                    "providers": {"mock": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "new-key", "models": ["new-flash"],
                    }},
                    "models": {"default": "mock/old-flash"},
                }, f)

            OUT.clear()
            send(fd, b"/model\r")
            read_until(fd, rb"models:")
            send(fd, b"new-flash\r")
            read_until(fd, rb"thinking:")
            send(fd, b"\r")
            read_until_after(fd, rb"model \xe2\x86\x92 mock/new-flash",
                             rb"\x1b\[1m>\x1b\[0m ")
            OUT.clear()
            send(fd, b"verify new key\r")
            read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
            assert seen["last_model"] == "new-flash", seen["last_model"]
            assert seen["last_auth"] == "Bearer new-key", seen["last_auth"]
        finally:
            send(fd, b"/exit\r")
            deadline = time.time() + 5
            while time.time() < deadline:
                child, status = os.waitpid(pid, os.WNOHANG)
                if child:
                    assert os.waitstatus_to_exitcode(status) == 0, status
                    break
                time.sleep(0.05)
            else:
                os.kill(pid, 9)
                os.waitpid(pid, 0)
            OUT_DONE.wait(2)
            os.close(fd)

def model_default_lane(binary, env):
    """/model saves the global default; only the extension writes directory pins."""
    for enabled in (False, True):
        with tempfile.TemporaryDirectory(prefix="yak-model-default-") as root:
            user = os.path.join(root, "user")
            work = os.path.realpath(os.path.join(root, "project"))
            other = os.path.join(root, "other")
            for path in (user, work, other):
                os.mkdir(path)
            config_path = os.path.join(user, "config.json")
            with open(config_path, "w") as f:
                json.dump({
                    "providers": {"mock": {
                        "kind": "openai-compat", "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "local-key", "models": ["m-a", "new-flash"],
                    }},
                    "models": {"default": "mock/m-a"},
                }, f)
            pins_path = os.path.join(user, "extensions", "model_pin", "pins.json")
            os.makedirs(os.path.dirname(pins_path))
            with open(pins_path, "w") as f:
                json.dump({work: "mock/m-a"}, f)
            with open(pins_path, "rb") as f:
                original_pins = f.read()
            if enabled:
                extensions = os.path.join(user, "extensions")
                source = os.path.join(os.path.dirname(__file__), "..", "extensions", "model_pin.py")
                target = os.path.join(extensions, "model_pin.py")
                shutil.copy2(source, target)
            child_env = dict(env, YAK_USER_PATH=user)
            child_env.pop("YAK_MODEL", None)
            OUT.clear()
            OUT_DONE.clear()
            pid, fd = pty.fork()
            if pid == 0:
                os.chdir(work)
                os.execve(binary, [binary], child_env)
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()
            try:
                read_until(fd, rb">")
                send(fd, b"/model\r")
                read_until(fd, rb"models:")
                send(fd, b"new-flash\r")
                read_until(fd, rb"thinking:")
                send(fd, b"\r")
                read_until_after(fd, rb"model \xe2\x86\x92 mock/new-flash", rb"\x1b\[1m>\x1b\[0m ")
                with open(config_path) as f:
                    assert json.load(f)["models"]["default"] == "mock/new-flash"
                with open(pins_path, "rb") as f:
                    assert f.read() == original_pins, "/model must not write directory pins"
                assert b"pinned for" not in out_bytes(), "the core must not claim to pin the directory"
                OUT.clear()
                send(fd, b"remember this model\r")
                read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
                assert seen["last_model"] == "new-flash", "the current session must switch too"
                if enabled:
                    expected_pin = {"model": "mock/new-flash", "thinking": None}
                    deadline = time.monotonic() + 3
                    while time.monotonic() < deadline:
                        try:
                            with open(pins_path) as f:
                                if json.load(f).get(work) == expected_pin:
                                    break
                        except json.JSONDecodeError:
                            pass  # the extension may be finishing its write
                        time.sleep(0.05)
                    else:
                        with open(pins_path) as f:
                            got = json.load(f).get(work)
                        raise AssertionError(
                            f"the extension did not remember model and thinking: {got!r}")
                else:
                    with open(pins_path, "rb") as f:
                        assert f.read() == original_pins, "without the extension, tasks must not write pins"
            finally:
                send(fd, b"/exit\r")
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    child, status = os.waitpid(pid, os.WNOHANG)
                    if child:
                        assert os.waitstatus_to_exitcode(status) == 0, status
                        break
                    time.sleep(0.05)
                else:
                    os.kill(pid, 9)
                    os.waitpid(pid, 0)
                OUT_DONE.wait(2)
                os.close(fd)
            for directory, expected in [(other, "new-flash"), (work, "new-flash" if enabled else "m-a")]:
                run = subprocess.run([binary, "--no-session", "verify startup model"],
                                     cwd=directory, env=child_env, stdin=subprocess.DEVNULL,
                                     capture_output=True, text=True, timeout=15)
                assert run.returncode == 0, run.stderr
                assert seen["last_model"] == expected, (enabled, directory, expected, seen["last_model"])


def thinking_command_lane(binary, env):
    """The thinking plugin's /thinking command rides the host action plane:
    a level sets the session and saves the default, bare opens the picker,
    and off clears the saved default."""
    with tempfile.TemporaryDirectory(prefix="yak-thinking-lane-") as root:
        user = os.path.join(root, "user")
        work = os.path.join(root, "work")
        os.makedirs(os.path.join(user, "extensions"))
        os.makedirs(work)
        config_path = os.path.join(user, "config.json")
        with open(config_path, "w") as f:
            json.dump({
                "providers": {"mock": {
                    "kind": "openai-compat",
                    "base_url": f"http://127.0.0.1:{PORT}/v1",
                    "api_key": "local-key", "models": ["m-a"],
                }},
                "models": {"default": "mock/m-a", "thinking": "low"},
            }, f)
        source = os.path.join(os.path.dirname(__file__), "..", "extensions", "thinking.py")
        target = os.path.join(user, "extensions", "thinking.py")
        shutil.copy2(source, target)
        os.chmod(target, 0o755)
        child_env = dict(env, YAK_USER_PATH=user)
        seen.clear()
        OUT.clear()
        OUT_DONE.clear()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary], child_env)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()
        try:
            read_until(fd, rb">")
            OUT.clear()
            send(fd, b"/thinking high\r")
            read_until(fd, rb"thinking \xe2\x86\x92 high")
            read_until_after(fd, rb"thinking \xe2\x86\x92 high", rb"\x1b\[1m>\x1b\[0m ")
            with open(config_path) as f:
                assert json.load(f)["models"]["thinking"] == "high"
            OUT.clear()
            send(fd, b"verify high\r")
            read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
            assert seen["last_effort"] == "high", seen["last_effort"]

            OUT.clear()
            send(fd, b"/thinking off\r")
            read_until(fd, rb"thinking \xe2\x86\x92 model default")
            read_until_after(fd, rb"thinking \xe2\x86\x92 model default", rb"\x1b\[1m>\x1b\[0m ")
            with open(config_path) as f:
                assert "thinking" not in json.load(f)["models"]
            OUT.clear()
            send(fd, b"verify off\r")
            read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
            assert seen["last_effort"] is None, seen["last_effort"]
        finally:
            send(fd, b"/exit\r")
            deadline = time.time() + 5
            while time.time() < deadline:
                child, status = os.waitpid(pid, os.WNOHANG)
                if child:
                    assert os.waitstatus_to_exitcode(status) == 0, status
                    break
                time.sleep(0.05)
            else:
                os.kill(pid, 9)
                os.waitpid(pid, 0)
            OUT_DONE.wait(2)
            os.close(fd)


def live_composer_lane(binary, env):
    """Enter during a streaming response appends ordered supplements to the
    current task; the idle prompt appears only after they have been delivered."""
    with tempfile.TemporaryDirectory(prefix="yak-live-composer-") as root:
        user, work = os.path.join(root, "user"), os.path.join(root, "work")
        os.makedirs(user)
        os.makedirs(work)
        with open(os.path.join(user, "config.json"), "w") as f:
            json.dump({
                "providers": {"mock": {
                    "kind": "openai-compat",
                    "base_url": f"http://127.0.0.1:{PORT}/v1",
                    "api_key": "sk-x",
                    "models": ["m-a"],
                }},
                "models": {"default": "mock/m-a"},
            }, f)
        env = dict(env, YAK_USER_PATH=user, TERM="xterm-256color")
        seen.clear()
        OUT.clear()
        OUT_DONE.clear()
        live_release.clear()
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(work)
            os.execve(binary, [binary], env)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()
        try:
            read_until(fd, rb">")
            OUT.clear()
            send(fd, b"live composer probe\r")
            read_until(fd, rb"live output above composer")
            send(fd, b"live supplement one\r")
            read_until(fd, rb"1 pending")
            send(fd, b"live supplement two\r")
            read_until(fd, rb"2 pending")
            between = out_bytes()
            assert b"Enter: supplement" not in between and b"arrows select" not in between
            live_release.set()
            read_until_after(fd, rb"ok from mock", rb"\x1b\[1m>\x1b\[0m ")
            assert seen["prompts"][-1] == "live supplement one\n\nlive supplement two", seen["prompts"]
            after = out_bytes().split(b"live output above composer", 1)[1].split(b"ok from mock", 1)[0]
            assert not re.search(rb"\x1b\[1m>\x1b\[0m ", after), (
                "the task returned to idle before delivering supplements"
            )
        finally:
            live_release.set()
            send(fd, b"/exit\r")
            deadline = time.time() + 5
            while time.time() < deadline:
                child, status = os.waitpid(pid, os.WNOHANG)
                if child:
                    assert os.waitstatus_to_exitcode(status) == 0, status
                    break
                time.sleep(0.05)
            else:
                os.kill(pid, 9)
                os.waitpid(pid, 0)
            OUT_DONE.wait(2)
            os.close(fd)


def resume_picker_lane(binary, work, env):
    """-r enters directly and replays the selected thread exactly once."""
    OUT.clear()
    OUT_DONE.clear()
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "-r"], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()
    try:
        read_until(fd, rb"conversations:")
        send(fd, b"01loca")
        time.sleep(0.15)
        OUT.clear()
        send(fd, b"\r")
        screen = read_until_after(fd, rb"local session marker", rb"\x1b\[1m>\x1b\[0m ")
        assert b"enter this conversation?" not in screen, screen[-1000:]
        assert screen.count(b"ok from mock") == 1, screen[-1000:]
    finally:
        send(fd, b"\x03")
        time.sleep(0.2)
        send(fd, b"\x03")
        for _ in range(60):
            child, status = os.waitpid(pid, os.WNOHANG)
            if child:
                assert os.waitstatus_to_exitcode(status) == 0, status
                break
            time.sleep(0.05)
        else:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
            raise AssertionError("resume picker child did not exit")
        OUT_DONE.wait(2)
        os.close(fd)


def main():
    if not hasattr(termios, "TIOCSWINSZ"):
        print("repl smoke: skipped (no pty on this platform)")
        return 0

    binary = os.path.abspath(sys.argv[1])
    user = tempfile.mkdtemp()
    srv = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    with open(os.path.join(user, "config.json"), "w") as f:
        json.dump(
            {
                "providers": {
                    "mock": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-x",
                        "models": ["m-a"],
                    },
                    "mock-ckpt": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-x",
                        "models": ["m-ckpt"],
                    }
                },
                "models": {"default": "mock/m-a"},
            },
            f,
        )
    env = dict(os.environ, YAK_USER_PATH=user, TERM="xterm-256color")
    # a stub $EDITOR so the ctrl+g round-trip is scriptable
    stub = os.path.join(tempfile.gettempdir(), "yak-ci-editor-stub.sh")
    with open(stub, "w") as f:
        f.write('#!/bin/sh\nprintf \'from editor\\n\' > "$1"\n')
    os.chmod(stub, 0o755)
    env["EDITOR"] = stub

    # the completion target lives in the child's cwd. realpath: the child
    # records getcwd()'s resolved spelling (/private/var on macOS) and the
    # resume scoping matches on it
    work = os.path.realpath(tempfile.mkdtemp())
    with open(os.path.join(work, "hello.txt"), "w") as f:
        f.write("from smoke\n")
    # skills are plugin-shaped: the skills extension installs project-local
    # (the second level of the plugin homes) and mounts the /skill:<name>
    # commands. A skill for the lane: its prompt must carry the skill's own
    # directory, or the references/ it points at resolve against cwd
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    proj_ext = os.path.join(work, ".yak", "extensions")
    os.makedirs(proj_ext, exist_ok=True)
    # project plugin homes load only for a trusted project: the lane uses
    # them on purpose (the skills plugin below), so record the trust the
    # way /trust would
    with open(os.path.join(user, "trusted-projects.json"), "w") as f:
        json.dump({work: "ci"}, f)
    os.makedirs(os.path.join(proj_ext, "skills"), exist_ok=True)
    shutil.copyfile(os.path.join(here, "extensions", "skills", "main.py"),
                    os.path.join(proj_ext, "skills", "main.py"))
    shutil.copytree(os.path.join(here, "extensions", "_learning"),
                    os.path.join(proj_ext, "_learning"))
    skill_dir = os.path.join(work, ".yak", "skills", "probe")
    os.makedirs(os.path.join(skill_dir, "references"))
    with open(os.path.join(skill_dir, "SKILL.md"), "w") as f:
        f.write("---\nname: probe\ndescription: smoke\n---\nRead references/x.md.\n")
    with open(os.path.join(skill_dir, "references", "x.md"), "w") as f:
        f.write("# x\n")

    # prompt templates are an extension now: the commands plugin must mount
    # the user commands directory and return the task-local system line
    user_ext = os.path.join(user, "extensions")
    os.makedirs(user_ext, exist_ok=True)
    for extension in ("status", "export"):
        src = os.path.join(here, "extensions", extension)
        dst = os.path.join(user_ext, extension)
        if os.path.isdir(src):
            shutil.copytree(src, dst)
        else:
            shutil.copyfile(src, dst)
            os.chmod(dst, 0o755)
    os.makedirs(os.path.join(user_ext, "commands"))
    shutil.copyfile(os.path.join(here, "extensions", "commands", "main.py"),
                    os.path.join(user_ext, "commands", "main.py"))
    cmds = os.path.join(user_ext, "commands", "templates")
    os.makedirs(cmds)
    with open(os.path.join(cmds, "review.md"), "w") as f:
        f.write("---\nsystem: SYSTEM-MARKER about $input\n---\nReview $input\n")

    # two stored conversations: one from this directory, one from another.
    # `/resume` must offer only the first (the reference-shaped scoping).
    os.makedirs(os.path.join(user, "threads"), exist_ok=True)
    write_thread(user, "01localresumeprobe0000000", work, "local session marker")
    write_thread(
        user,
        "01foreignresumeprobe000000",
        os.path.realpath(tempfile.mkdtemp()),
        "foreign session marker",
    )

    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--no-session"], env)

    # a bare pty.fork pty reports a 0x0 window; give it a real one
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    threading.Thread(target=drain_reader, args=(fd,), daemon=True).start()

    read_until(fd, rb"\x1b\[>1u")  # the kitty push ships with the prompt
    read_until(fd, rb">")
    send(fd, b"/help\r")
    read_until_after(fd, rb"plugin commands", rb"\x1b\[1m>\x1b\[0m ")
    assert b"/export" in out_bytes() and b"/review" in out_bytes(), out_bytes()[-2000:]
    for typo, expected in ((b"modl", b"model"), (b"exprot", b"export")):
        send(fd, b"/" + typo + b"\r")
        read_until_after(fd, rb"did you mean /" + expected, rb"\x1b\[1m>\x1b\[0m ")
    # whitespace after a command word (TAB, newline) separates its argument
    # exactly like a space: the command must dispatch, never reach the model.
    # bracketed paste keeps TAB literal instead of triggering completion.
    with OUT_lock:
        OUT.clear()
    send(fd, b"\x1b[200~/help\tignored\x1b[201~\r")
    read_until_after(fd, rb"multi-line: ctrl\+j", rb"\x1b\[1m>\x1b\[0m ")
    with OUT_lock:
        OUT.clear()
    send(fd, b"/help")
    send(fd, b"\x0a")              # ctrl+j -> newline
    send(fd, b"ignored\r")
    read_until_after(fd, rb"multi-line: ctrl\+j", rb"\x1b\[1m>\x1b\[0m ")
    assert not seen.get("prompts"), "help and command typo hints must not send model requests"

    # multiline: ctrl+j, shift+enter bytes, submit
    send(fd, b"line one")
    send(fd, b"\x0a")            # ctrl+j -> newline
    send(fd, b"line two")
    send(fd, b"\x1b[13;2u")      # shift+enter via kitty CSI-u -> newline
    send(fd, b"line three")
    time.sleep(0.3)
    send(fd, b"\r")              # enter submits
    # poll for the POST: pty delivery can lag, so give it a real window
    for _ in range(40):
        time.sleep(0.25)
        if seen.get("prompts"):
            break
    prompts = seen.get("prompts") or []
    if not (prompts and prompts[0] == "line one\nline two\nline three"):
        # the drain thread keeps the screen current; show what the REPL drew
        time.sleep(0.5)
        raise AssertionError(
            f"prompt on the wire: {prompts!r}; screen tail: {out_bytes()[-800:]!r}"
        )
    hist = open(os.path.join(user, "history.jsonl")).read()
    assert "line one\\nline two\\nline three" in hist, f"history: {hist!r}"

    # the answer line is append-only: printed once, never retracted. The
    # inline composer below it legitimately repaints its own rows with clear
    # and cursor-up sequences, so only sequences before the answer's line
    # break could erase the settled answer text itself.
    for _ in range(100):
        if b"ok from mock" in out_bytes():
            break
        time.sleep(0.1)
    screen = out_bytes()
    i = screen.find(b"ok from mock")
    assert i != -1, f"no answer on screen: {screen[-400:]!r}"
    assert screen.count(b"ok from mock") == 1, "the answer was reprinted"
    tail = screen[i + len(b"ok from mock") :]
    first_break = tail.find(b"\n")
    answer_line_tail = tail if first_break == -1 else tail[:first_break]
    for bad in (b"\x1b[2K", b"\x1b[1A", b"\x1b[J"):
        assert bad not in answer_line_tail, (
            f"the settled answer was redrawn ({bad!r}): {answer_line_tail[:400]!r}"
        )
    assert b"\x1b[2J" not in tail, "the screen was cleared after the answer"

    # history recall keeps the draft
    read_until(fd, rb">")
    send(fd, b"\x1b[A")          # up: empty buffer recalls history
    time.sleep(0.3)
    read_until(fd, rb"line three")
    send(fd, b"\x1b[B")          # down past newest: the draft returns
    time.sleep(0.3)
    send(fd, b"\r")
    time.sleep(0.3)

    # lone backslash + enter inserts a newline
    read_until(fd, rb">")
    send(fd, b"line four")
    send(fd, b"\\")
    send(fd, b"\r")              # enter after a lone \ -> newline, not submit
    time.sleep(0.3)
    read_until(fd, rb">")        # the continuation row's dim > marker
    send(fd, b"line five")
    send(fd, b"\r")
    time.sleep(1.0)
    prompts = seen.get("prompts") or []
    assert prompts and prompts[-1] == "line four\nline five", \
        f"prompt on the wire: {prompts!r}"
    hist = open(os.path.join(user, "history.jsonl")).read()
    assert "line four\\nline five" in hist, f"history: {hist!r}"

    # tab completion on ! shell lines
    read_until(fd, rb">")
    send(fd, b"!he")
    time.sleep(0.2)
    send(fd, b"\t")
    # command position: a dim listing of bang-prefixed $PATH candidates
    read_until(fd, rb"\r\n\x1b\[2m  !h")
    send(fd, b"\x15")            # ctrl-u clears the line
    time.sleep(0.2)
    send(fd, b"!cat he")
    time.sleep(0.2)
    send(fd, b"\t")
    read_until(fd, rb"!cat hello\.txt")  # the bang survives completion
    send(fd, b"\x15")
    time.sleep(0.2)

    # kitty CSI-u encoded keys fold back
    # esc first, while the double-press window is certainly closed (the
    # last interaction was a successful submit)
    send(fd, b"\x1b[27u")        # kitty plain esc -> interrupt
    read_until(fd, rb"ctrl-c again")
    read_until(fd, rb"\x1b\[\?2004h\x1b\[>1u")  # a fresh prompt cycle
    time.sleep(2.2)               # let the double-press window close
    send(fd, b"one")
    time.sleep(0.2)
    send(fd, b"\x1b[106;5u")     # kitty ctrl+j -> newline
    time.sleep(0.2)
    send(fd, b"two")
    time.sleep(0.2)
    read_until(fd, rb"two")
    send(fd, b"\x1b[99;5u")      # kitty ctrl+c -> interrupt
    read_until(fd, rb"ctrl-c again")
    read_until(fd, rb"\x1b\[\?2004h\x1b\[>1u")
    time.sleep(2.2)               # close the window before the editor lane
    OUT.clear()

    # ctrl+g editor round-trip
    send(fd, b"scratch")
    time.sleep(0.2)
    send(fd, b"\x07")            # ctrl+g: into $EDITOR and back
    time.sleep(1.0)
    read_until(fd, rb"from editor")
    send(fd, b"\r")
    time.sleep(1.0)
    prompts = seen.get("prompts") or []
    assert prompts and prompts[-1] == "from editor", \
        f"editor round-trip on the wire: {prompts!r}"

    # /skill:<name> ships the skill's directory on the wire; the command
    # round-trips through the skills plugin first, so wait for the prompt
    # itself rather than a fixed beat
    OUT.clear()
    send(fd, b"/skill:probe\r")
    want = f'<skill name="probe" dir="{skill_dir}">'
    got = None
    for _ in range(60):
        time.sleep(0.5)
        prompts = seen.get("prompts") or []
        if prompts and want in prompts[-1]:
            got = prompts[-1]
            break
    assert got is not None, \
        f"skill prompt: {prompts[-1] if prompts else None!r} (wanted {want!r})"

    # a commands-dir prompt ships its body and frontmatter system
    OUT.clear()
    send(fd, b"/review the-diff-arg\r")
    time.sleep(1.0)
    prompts = seen.get("prompts") or []
    assert prompts and prompts[-1] == "Review the-diff-arg", \
        f"commands-dir prompt on the wire: {prompts[-1] if prompts else None!r}"
    system = seen.get("system") or ""
    assert "SYSTEM-MARKER about the-diff-arg" in system, \
        f"frontmatter system missing from the wire: {system[:300]!r}"
    # the slimmed base no longer lists tools by name; its persona line is
    # the stable marker that the command's system appended to it
    assert "expert coding assistant" in system, \
        "a command's system must append to the agent prompt, not replace it"

    # /resume lists this directory's conversations only
    OUT.clear()
    send(fd, b"/resume")
    time.sleep(0.3)
    send(fd, b"\r")
    read_until(fd, rb"local session marker")
    time.sleep(0.3)
    screen = out_bytes()
    assert b"foreign session marker" not in screen, \
        f"/resume leaked another directory's session: {screen[-800:]!r}"
    send(fd, b"\x1b")             # esc closes the picker
    time.sleep(0.3)
    read_until(fd, rb">")

    # /export writes the loaded conversation as markdown
    OUT.clear()
    send(fd, b"/resume\r")          # the picker comes up
    read_until(fd, rb"enter select")
    send(fd, b"\r")              # a second enter loads the local session
    read_until_after(fd, rb"resumed 01localresumeprobe0000000",
                     rb"\x1b\[1m>\x1b\[0m ")
    # The picker already printed the thread id. Only fresh /status output
    # proves that resume finished and the command ran on the loaded session.
    with OUT_lock:
        OUT.clear()
    send(fd, b"/status\r")
    read_until_after(fd, rb"session\s+01localresumeprobe0000000",
                     rb"\x1b\[1m>\x1b\[0m ")
    screen = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", out_bytes())
    assert re.search(rb"(?:\r?\n)  model\s+[^\r\n]+\r?\n  session\s+01localresumeprobe0000000\r?\n  context", screen), \
        f"/status must print separate text rows: {screen[-1600:]!r}"
    assert " · ".encode() in screen, "/status must preserve Unicode text"
    assert b"\\n" not in screen and b"\\u00b7" not in screen, \
        f"/status must not print JSON escapes: {screen[-1600:]!r}"
    exported = os.path.join(work, "exported.md")
    with OUT_lock:
        OUT.clear()
    send(fd, b"/export exported.md\r")
    # the reply is the written path, so wait for the resolved path under the
    # work directory (the typed relative name alone is only the echo)
    read_until_after(fd, exported.encode(), rb"\x1b\[1m>\x1b\[0m ")
    assert os.path.exists(exported), f"no export written; screen: {out_bytes()[-800:]!r}"
    md = open(exported).read()
    assert md.startswith("# local session marker"), f"export: {md[:200]!r}"
    assert "**Assistant**" in md, f"export body: {md[:400]!r}"

    # /tree branches instead of truncating
    # a second child with a real store (the first runs --no-session),
    # resuming the same thread: two rounds, a /tree jump back to the first
    # turn, then a third. the file must hold the abandoned sibling, the
    # new branch's line must carry the jumped-to turn as its parent, and
    # the wire history after the jump must be the branch's chain only.
    # the model behind this child is m-ckpt: every round writes hello.txt
    # with the round's prompt in it, and the checkpoint extension (the
    # shipped example, installed into the probe user dir with its shadow
    # root pinned under /tmp) must restore the pre-jump bytes when the
    # jump lands — the write lane and the tree lane in one child
    OUT.clear()
    seen.clear()
    OUT_DONE.clear()
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    ckpt = os.path.join(user, "extensions", "workspace_checkpoint.py")
    os.makedirs(os.path.join(user, "extensions"), exist_ok=True)
    with open(os.path.join(here, "extensions",
                           "workspace_checkpoint.py")) as fsrc, open(ckpt, "w") as fdst:
        fdst.write(fsrc.read())
    os.chmod(ckpt, 0o755)
    ckpt_shadow = tempfile.mkdtemp()
    tree_env = dict(env, YAK_CHECKPOINT_DIR=ckpt_shadow)
    # the resumed root turn predates this lane; its own snapshot is whatever
    # hello.txt held before the child's first round rewrites it
    hello = os.path.join(work, "hello.txt")
    with open(hello, "w") as f:
        f.write("from smoke\n")
    pid2, fd2 = pty.fork()
    if pid2 == 0:
        os.chdir(work)
        os.execve(binary, [binary, "--session", "01localresumeprobe0000000",
                           "-m", "mock-ckpt/m-ckpt"], tree_env)
    fcntl.ioctl(fd2, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    threading.Thread(target=drain_reader, args=(fd2,), daemon=True).start()
    # the resumed history echoes the stored "ok from mock" and a "> " row
    # of its own, so the boot is settled by the real prompt glyph (bold >
    # followed by reset+space; the history row's ">" carries no reset)
    # the key watcher keeps draining stdin while the task's trailing UI
    # (footer, prompt redraw) lands; its stop() joins within ~100ms, so the
    # lane holds a beat after each round's prompt before typing the next
    # line — otherwise the first keystroke is swallowed by design
    read_until_after(fd2, rb"local session marker", rb"\x1b\[1m>\x1b\[0m ")
    OUT.clear()
    for label in (b"second round on the tree", b"third round on the tree"):
        time.sleep(0.2)
        send(fd2, label + b"\r")
        read_until_after(fd2, rb"checkpoint round done", rb"\x1b\[1m>\x1b\[0m ")
        OUT.clear()
    # the checkpoint extension must have snapshotted before each round; the
    # mock writes are real, so the file now holds the newest round's bytes
    with open(hello) as f:
        assert f.read() == "written during: third round on the tree\n", \
            f"m-ckpt never wrote the round: {open(hello).read()!r}"
    time.sleep(0.2)
    send(fd2, b"/tree\r")
    read_until(fd2, rb"jump to turn")
    # the picker lists every turn in file order, oldest first: the opening
    # selection is the root — the turn this child resumed from
    send(fd2, b"\r")
    read_until(fd2, rb"jumped to an earlier turn")
    read_until_after(fd2, rb"jumped to an earlier turn", rb"\x1b\[1m>\x1b\[0m ")
    # the checkpoint restore: two dropped rounds each rewrote hello.txt, so
    # by the time the prompt returns the workspace must hold the bytes the
    # first dropped round found — the pre-lane "from smoke" state, not any
    # dropped round's write. session_before_tree is fire-and-forget: the
    # event was sent, but the extension's writes may still be in flight, so
    # the check holds a short window rather than racing the subprocess
    restored = None
    for _ in range(50):
        with open(hello) as f:
            restored = f.read()
        if restored == "from smoke\n":
            break
        time.sleep(0.1)
    assert restored == "from smoke\n", \
        f"the checkpoint extension did not restore the pre-jump workspace: {restored!r}"
    # turn mirrors live under turns/, separate from pre-tool snapshots;
    # each mirror is named by a ULID-ordering stamp
    shadow_project = os.listdir(ckpt_shadow)[0]
    turn_snapshots = os.listdir(os.path.join(ckpt_shadow, shadow_project, "turns"))
    assert turn_snapshots and all(len(s) == 10 for s in turn_snapshots), \
        f"turn snapshot dirs must be stamp-named: {turn_snapshots!r}"
    OUT.clear()
    time.sleep(0.2)
    send(fd2, b"after the jump\r")
    # the final round's answer record is appended at its RoundEnd, which the
    # agent loop emits only after the answer text has settled onto the
    # screen — so the marker can be visible while line 7 is still a
    # microsecond from the file. The prompt glyph is the true barrier: it
    # is printed by the REPL loop after run_task returned, and run_task
    # returns only past every persist of the task. The glyph must be waited
    # for past the marker: the line typed above echoed its own glyph into
    # the buffer before the marker, and a plain read_until would match that
    # echo instantly — the barrier would be a no-op and the file read
    # below would race the append.
    read_until_after(fd2, rb"checkpoint round done", rb"\x1b\[1m>\x1b\[0m ")
    # the rebuilt wire history: the abandoned siblings must be gone and
    # the root chain intact
    wire = json.dumps(seen.get("last_msgs") or [])
    for gone in ("second round on the tree", "third round on the tree"):
        assert gone not in wire, "the abandoned branch reached the wire"
    assert "local session marker" in wire, "the root left the rebuilt history"
    # the thread file: five lines (the root, two tool rounds of two
    # lines each… the mock's rounds are tool-then-answer, so each user
    # turn persists two lines, plus the branch's own round) — assert the
    # shape by parent edges instead of a brittle count
    lines_f = [json.loads(l) for l in
               open(os.path.join(user, "threads",
                                 "01localresumeprobe0000000.jsonl"))
               if l.strip()]
    assert len(lines_f) == 7, \
        f"the file must hold both branches: {len(lines_f)} lines " \
        f"(prompts: {[t.get('prompt') for t in lines_f]})"
    assert all(t.get("parent") is None for t in lines_f[:-2]), \
        f"pre-jump lines carry no edge: {[t.get('id') for t in lines_f]}"
    # the jump's rounds branch off the root: the first post-jump line
    # carries the root's id as its parent
    assert lines_f[-2].get("parent") == lines_f[0]["id"], \
        f"the jump's round branches off the first turn: {lines_f[-2].get('parent')!r}"
    # and the branch's own round wrote through the restored workspace
    with open(hello) as f:
        assert f.read() == "written during: after the jump\n", \
            "the post-jump round never wrote the file"
    send(fd2, b"\x03")
    time.sleep(0.2)
    send(fd2, b"\x03")
    time.sleep(0.5)
    # the double ctrl-c must take the second child down too; a live one is
    # SIGKILLed so the lane's own exit state stays the assertion
    _, st2 = os.waitpid(pid2, os.WNOHANG)
    if st2 == 0 and not OUT_DONE.wait(3.0):
        os.kill(pid2, 9)
        os.waitpid(pid2, 0)

    # exit: the kitty stack is popped
    send(fd, b"\x03")
    time.sleep(0.2)
    send(fd, b"\x03")
    time.sleep(0.5)
    if not OUT_DONE.wait(3.0):
        OUT_DONE.wait(2.0)
    read_until(fd, rb"\x1b\[<u")  # popped on exit
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0, f"exit code {status}"

    resume_picker_lane(binary, work, env)
    hand_edited_provider_lane(binary, work, env)
    model_default_lane(binary, env)
    thinking_command_lane(binary, env)
    live_composer_lane(binary, env)
    print("repl pty smoke passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
