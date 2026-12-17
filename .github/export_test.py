import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "extensions" / "export" / "main.py"
THREAD_ID = "01EXPORTBRANCH000000000000"
MARKER_ACTIVE = "forked branch prompt"
MARKER_ABANDONED = "abandoned sibling prompt"


def turn(tid, parent, ts, prompt, answer, model="mock/model", messages=None):
    return {
        "v": 2,
        "id": tid,
        "parent": parent,
        "ts": ts,
        "mode": "agent",
        "model": model,
        "cwd": "/tmp/project",
        "prompt": prompt,
        "response": answer,
        "options": [],
        "messages": messages if messages is not None else [
            {"role": "user", "text": prompt, "attachments": []},
            {"role": "assistant", "text": answer, "tool_calls": []},
        ],
    }


class ExportTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-export-")
        self.root = Path(self.scratch.name)
        self.user = self.root / "user"
        self.cwd = self.root / "work"
        self.threads = self.user / "threads"
        self.threads.mkdir(parents=True)
        self.cwd.mkdir()
        self.thread_file = self.threads / (THREAD_ID + ".jsonl")
        turns = [
            turn(
                "t1", None, "2026-09-13T10:00:00+00:00",
                "first prompt", "first answer",
                messages=[
                    {"role": "user", "text": "first prompt", "attachments": []},
                    {"role": "assistant", "text": "", "tool_calls": [
                        {"id": "c1", "name": "read",
                         "arguments": {"path": "a.txt"}}]},
                    {"role": "tool_result", "call_id": "c1", "name": "read",
                     "content": "alpha", "error": None, "attachments": []},
                ],
            ),
            turn(
                "t2", None, "2026-09-13T10:05:00+00:00",
                MARKER_ABANDONED, "abandoned answer",
            ),
            turn(
                "t3", "t1", "2026-09-13T10:10:00+00:00",
                MARKER_ACTIVE, "forked answer", model="mock/other",
                messages=[
                    {"role": "user", "text": MARKER_ACTIVE, "attachments": [
                        {"mime_type": "application/pdf", "path": "/tmp/doc.pdf",
                         "base64_data": "QUJDREVGRw"}]},
                    {"role": "assistant", "text": "forked answer",
                     "tool_calls": []},
                ],
            ),
        ]
        self.thread_file.write_text(
            "".join(json.dumps(t) + "\n" for t in turns), encoding="utf-8")

    def tearDown(self):
        self.scratch.cleanup()

    def exchange(self, args="", context=None, user_dir=None):
        requests = [
            {"id": 1, "v": 1, "type": "initialize", "params": {
                "version": "0.0.0-test",
                "cwd": str(self.cwd),
                "user_dir": str(user_dir or self.user),
            }},
            {"id": 2, "type": "run_command", "name": "export", "args": args,
             "context": context if context is not None else {
                 "thread": THREAD_ID, "cwd": str(self.cwd)}},
            {"id": 3, "type": "shutdown"},
        ]
        out = subprocess.run(
            [sys.executable, str(EXT)],
            input="".join(json.dumps(r) + "\n" for r in requests),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            encoding="utf-8", timeout=20,
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        replies = [json.loads(line) for line in out.stdout.splitlines() if line.strip()]
        self.assertGreaterEqual(len(replies), 2, out.stdout)
        self.assertEqual(replies[0]["id"], 1)
        self.assertEqual(replies[0]["result"], {"commands": ["export"]})
        return replies[1]

    def test_markdown_export_writes_only_the_active_branch(self):
        reply = self.exchange()
        self.assertIn("result", reply, reply)
        path = Path(reply["result"])
        self.assertEqual(path, self.cwd / f"yak-{THREAD_ID}.md")
        md = path.read_text(encoding="utf-8")
        self.assertTrue(md.startswith("# first prompt\n"), md[:120])
        self.assertIn("**User**\n\nfirst prompt", md)
        self.assertIn("**Tool** `read`", md)
        self.assertIn('"path": "a.txt"', md)
        self.assertIn("**Tool result** `read`", md)
        self.assertIn("first answer", md)
        self.assertIn(MARKER_ACTIVE, md)
        self.assertIn("forked answer", md)
        self.assertNotIn(MARKER_ABANDONED, md)
        self.assertNotIn("abandoned answer", md)
        # attachment provenance only, never its base64 payload
        self.assertIn("*attachment* `application/pdf` — `/tmp/doc.pdf`", md)
        self.assertNotIn("QUJDREVGRw", md)

    def test_html_flag_writes_the_document_with_the_active_chain_sidebar(self):
        target = self.root / "out" / "page.html"
        target.parent.mkdir()
        reply = self.exchange("--html " + str(target))
        self.assertIn("result", reply, reply)
        self.assertEqual(Path(reply["result"]), target)
        html = target.read_text(encoding="utf-8")
        self.assertTrue(html.startswith("<!doctype html>"), html[:80])
        # every branch is in the sidebar, only the active chain is marked
        self.assertIn('<a class="on" href="#t0"', html)
        self.assertIn('<a href="#t1"', html)
        self.assertIn('<a class="on" href="#t2"', html)
        self.assertNotIn('<a class="on" href="#t1"', html)
        self.assertIn("first prompt", html)
        self.assertIn(MARKER_ACTIVE, html)
        # the abandoned sibling is in the sidebar only, never the transcript
        self.assertIn("> " + MARKER_ABANDONED + "</a>", html)
        self.assertNotIn('<div class="u">' + MARKER_ABANDONED, html)
        self.assertNotIn('<section id="t1">', html)
        self.assertIn('<section id="t0">', html)
        self.assertIn('<section id="t2">', html)
        self.assertIn(
            '<p class="attachment">attachment application/pdf — file /tmp/doc.pdf</p>',
            html,
        )
        self.assertNotIn("QUJDREVGRw", html)

    def test_html_suffix_selects_html_without_the_flag(self):
        target = self.cwd / "notes.htm"
        reply = self.exchange(str(target))
        self.assertIn("result", reply, reply)
        html = target.read_text(encoding="utf-8")
        self.assertTrue(html.startswith("<!doctype html>"), html[:80])
        self.assertIn('<a class="on" href="#t0"', html)
        self.assertIn(MARKER_ACTIVE, html)
        self.assertNotIn('<div class="u">' + MARKER_ABANDONED, html)

    def test_non_html_suffix_is_written_as_markdown(self):
        target = self.cwd / "notes.out"
        reply = self.exchange(str(target))
        self.assertIn("result", reply, reply)
        md = target.read_text(encoding="utf-8")
        self.assertTrue(md.startswith("# first prompt\n"), md[:120])
        self.assertIn(MARKER_ACTIVE, md)
        self.assertNotIn("<!doctype html>", md)

    def test_directory_argument_receives_the_default_name_inside(self):
        directory = self.cwd / "exports"
        directory.mkdir()
        reply = self.exchange(str(directory))
        self.assertIn("result", reply, reply)
        target = directory / f"yak-{THREAD_ID}.md"
        self.assertEqual(Path(reply["result"]), target)
        self.assertTrue(target.is_file())

    def test_default_export_name_lands_in_context_cwd(self):
        reply = self.exchange()
        self.assertIn("result", reply, reply)
        target = self.cwd / f"yak-{THREAD_ID}.md"
        self.assertEqual(Path(reply["result"]), target)
        self.assertTrue(target.is_file())

    def test_empty_session_replies_nothing_to_export_yet(self):
        reply = self.exchange(context={"thread": None, "cwd": str(self.cwd)})
        self.assertEqual(
            reply,
            {"id": 2,
             "result": "nothing to export yet — the session has no thread"},
        )

    def test_unreadable_thread_fails_loudly(self):
        reply = self.exchange(context={"thread": "missing-thread",
                                       "cwd": str(self.cwd)})
        self.assertIn("error", reply, reply)
        self.assertIn("cannot read thread missing-thread", reply["error"])
        self.assertNotIn("result", reply)

    def test_corrupt_thread_file_fails_loudly(self):
        self.thread_file.write_text(
            json.dumps(turn("t1", None, "2026-09-13T10:00:00+00:00",
                            "one", "answer")) + "\n{not json}\n",
            encoding="utf-8",
        )
        reply = self.exchange()
        self.assertIn("error", reply, reply)
        self.assertIn("corrupt turn on line 2", reply["error"])
        self.assertNotIn("result", reply)


if __name__ == "__main__":
    unittest.main()
