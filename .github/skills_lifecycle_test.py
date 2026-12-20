import io
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
SKILLS_PATH = ROOT / "extensions" / "skills" / "main.py"

SKILLS = runpy.run_path(str(SKILLS_PATH))
MANAGE = SKILLS["ManageError"]
STORAGE = SKILLS["storage"]


def skill_md(name, body="Body", description=None):
    description = description or f"Use {name} when the task matches."
    return f"---\nname: {name}\ndescription: {description}\n---\n{body}\n"


def digest(text):
    return STORAGE.digest(text.encode("utf-8"))


class TempProject(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.user = self.root / "user"
        self.user.mkdir()
        clean_env = patch.dict(os.environ, {
            "YAK_USER_PATH": str(self.user),
            "YAK_EVOLVE_REVIEW": "",
            "YAK_EVOLVE_SOURCE_THREAD": "",
            "YAK_EVOLVE_SOURCE_TURN": "",
            "YAK_SUBAGENT_DEPTH": "",
        })
        clean_env.start()
        self.addCleanup(clean_env.stop)
        self.project = self.root / "project"
        self.project.mkdir()
        (self.project / ".yak").mkdir()
        self.cwd = self.project / "sub"
        self.cwd.mkdir()
        self.skills = SKILLS["Skills"](str(self.user), str(self.cwd))

    def target(self, scope, name):
        if scope == "global":
            base = self.user / "extensions" / "skills"
        else:
            base = self.project / ".yak" / "extensions" / "skills"
        return base / name / "SKILL.md"

    def state_path(self, scope):
        if scope == "global":
            return self.user / "extensions" / "skills" / "state.json"
        return self.project / ".yak" / "extensions" / "skills" / "state.json"

    def read_state(self, scope):
        return json.loads(self.state_path(scope).read_text(encoding="utf-8"))

    def write_state(self, scope, data):
        STORAGE.atomic_write(
            str(self.state_path(scope)),
            (json.dumps(data, ensure_ascii=False, indent=2) + "\n").encode("utf-8"),
        )

    def seed(self, scope, name, content=None):
        target = self.target(scope, name)
        target.parent.mkdir(parents=True, exist_ok=True)
        content = content or skill_md(name)
        target.write_text(content, encoding="utf-8")
        return target, content

    def make_symlink(self, source, link):
        try:
            os.symlink(source, link)
        except (OSError, NotImplementedError):
            self.skipTest("symlinks are unavailable")

    def assertCode(self, code, call, *args, **kwargs):
        with self.assertRaises(MANAGE) as caught:
            call(*args, **kwargs)
        self.assertEqual(caught.exception.code, code)


class SkillDiscoveryTests(TempProject):
    def test_discovery_stops_after_frontmatter_without_reading_the_body(self):
        header = "---\nname: alpha\ndescription: |\n  Read alpha.\n  Keep details in the body.\n---\n"

        class HeaderOnly(io.StringIO):
            def read(self, *args):
                raise AssertionError("discovery must not read the whole skill")

            def __next__(self):
                if self.tell() >= len(header):
                    raise AssertionError("discovery read beyond the frontmatter")
                return super().__next__()

        with patch.object(Path, "open", return_value=HeaderOnly(header + "Large body.\n" * 1000)):
            parsed = SKILLS["parse_skill_md"](self.root / "SKILL.md", "fallback")
        self.assertEqual(parsed["name"], "alpha")
        self.assertEqual(parsed["description"], "Read alpha.\nKeep details in the body.")

    def test_discovery_metadata_matches_the_existing_frontmatter_parser(self):
        for text in (
            skill_md("alpha"),
            "---\n\nname: alpha\ndescription: >\n  Fold this\n  description.\n---\nBody\n",
            "---\nname: alpha\ndescription: Short.\n--- body on delimiter line\n",
        ):
            path = self.root / "SKILL.md"
            path.write_text(text, encoding="utf-8")
            parsed = SKILLS["parse_skill_md"](path, "fallback")
            self.assertEqual(parsed["description"], SKILLS["parse_frontmatter"](text)["description"])


class ReferenceFileTests(TempProject):
    def test_helper_files_are_owned_text_under_references_and_templates(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)

        created = self.skills.manage_write(
            "global", "alpha", "# Notes\n\nKeep this next to the skill.\n",
            None, file_path="references/notes.md",
        )
        self.assertTrue(created["created"])
        path = self.target("global", "alpha").parent / "references" / "notes.md"
        self.assertEqual(path.read_text(encoding="utf-8"), "# Notes\n\nKeep this next to the skill.\n")

        viewed = self.skills.manage_view("global", "alpha", "references/notes.md")
        self.assertEqual(viewed["sha256"], digest(viewed["content"]))
        updated = self.skills.manage_write(
            "global", "alpha", "# Notes\n\nUpdated.\n",
            viewed["sha256"], file_path="references/notes.md",
        )
        self.assertFalse(updated["created"])
        self.assertEqual(path.read_text(encoding="utf-8"), "# Notes\n\nUpdated.\n")

        template = self.skills.manage_write(
            "global", "alpha", "name: {name}\n", None, file_path="templates/item.yaml"
        )
        self.assertTrue(template["created"])
        self.assertTrue(
            (self.target("global", "alpha").parent / "templates" / "item.yaml").is_file()
        )

    def test_helper_paths_refuse_escape_symlinks_scripts_and_oversize(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        outside = self.root / "outside.md"
        outside.write_text("outside", encoding="utf-8")
        link = self.target("global", "alpha").parent / "references" / "link.md"
        link.parent.mkdir(parents=True)
        self.make_symlink(outside, link)

        for bad in ("../escape.md", "/tmp/escape.md", "references/../escape.md",
                    "scripts/run.sh", "references", ""):
            with self.subTest(path=bad):
                self.assertCode(
                    "SKILL_FILE_PATH", self.skills.manage_write,
                    "global", "alpha", "text", None, file_path=bad,
                )
        self.assertCode(
            "SKILL_SCRIPT_REFUSED", self.skills.manage_write,
            "global", "alpha", "#!/bin/sh\n", None, file_path="references/run.sh",
        )
        self.assertCode(
            "SKILL_SYMLINK", self.skills.manage_view,
            "global", "alpha", "references/link.md",
        )
        self.assertCode(
            "SKILL_SYMLINK", self.skills.manage_write,
            "global", "alpha", "replacement", None, file_path="references/link.md",
        )
        self.assertFalse((self.target("global", "alpha").parent / "references" / "escape.md").exists())

        self.assertCode(
            "SKILL_NOT_FOUND", self.skills.manage_write,
            "global", "missing", "text", None, file_path="references/notes.md",
        )
        self.assertCode(
            "SKILL_CONTENT_TOO_LARGE", self.skills.manage_write,
            "global", "alpha", "x" * (SKILLS["MAX_AUX_BYTES"] + 1), None,
            file_path="references/big.md",
        )
        self.assertCode(
            "SKILL_CONTENT_TOO_LARGE", self.skills.manage_write,
            "global", "alpha", "x\n" * (SKILLS["MAX_AUX_LINES"] + 1), None,
            file_path="references/long.md",
        )

    def test_new_references_links_must_resolve_but_existing_dangling_links_survive(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        linked = skill_md("alpha", "See [notes](references/notes.md).")
        self.assertCode(
            "SKILL_VIEW_REQUIRED", self.skills.manage_write,
            "global", "alpha", linked, digest(skill_md("alpha")),
        )
        viewed = self.skills.manage_view("global", "alpha")
        self.assertCode(
            "SKILL_DANGLING_REFERENCE", self.skills.manage_write,
            "global", "alpha", linked, viewed["sha256"],
        )
        self.skills.manage_write(
            "global", "alpha", "notes\n", None, file_path="references/notes.md"
        )
        viewed = self.skills.manage_view("global", "alpha")
        self.skills.manage_write("global", "alpha", linked, viewed["sha256"])
        self.assertEqual(
            self.target("global", "alpha").read_text(encoding="utf-8"), linked
        )

        legacy = skill_md("legacy", "Old [missing](references/old.md).")
        self.seed("global", "legacy", legacy)
        viewed = self.skills.manage_view("global", "legacy")
        self.skills.manage_write(
            "global", "legacy",
            skill_md("legacy", "Still [missing](references/old.md), now with more text."),
            viewed["sha256"],
        )

    def test_helper_writes_need_a_fresh_view_hash(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        self.skills.manage_write(
            "global", "alpha", "first\n", None, file_path="references/notes.md"
        )
        viewed = self.skills.manage_view("global", "alpha", "references/notes.md")
        path = self.target("global", "alpha").parent / "references" / "notes.md"
        path.write_text("changed outside\n", encoding="utf-8")
        self.assertCode(
            "SKILL_CONFLICT", self.skills.manage_write,
            "global", "alpha", "second\n", viewed["sha256"],
            file_path="references/notes.md",
        )
        fresh = self.skills.manage_view("global", "alpha", "references/notes.md")
        self.skills.manage_write(
            "global", "alpha", "second\n", fresh["sha256"],
            file_path="references/notes.md",
        )
        self.assertEqual(path.read_text(encoding="utf-8"), "second\n")

    def test_scan_rejection_stops_skill_and_helper_writes(self):
        content = skill_md("alpha", "safe")
        with patch.object(STORAGE, "scan_content", return_value=["aws key"]):
            self.assertCode(
                "SKILL_SCAN_REJECTED", self.skills.manage_write,
                "global", "alpha", content, None,
            )
            self.assertFalse(self.target("global", "alpha").exists())
        self.skills.manage_write("global", "alpha", content, None)
        with patch.object(STORAGE, "scan_content", return_value=["private key"]):
            self.assertCode(
                "SKILL_SCAN_REJECTED", self.skills.manage_write,
                "global", "alpha", "secret\n", None,
                file_path="references/secret.md",
            )
        self.assertFalse(
            (self.target("global", "alpha").parent / "references" / "secret.md").exists()
        )


class UsageAndLifecycleTests(TempProject):
    def test_real_task_usage_is_recorded_but_metadata_and_review_are_not(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        target = self.target("global", "alpha")
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 0)
        context = {"thread": "thread-1", "cwd": str(self.cwd), "turn": 1}

        self.skills.handle_event(
            "tool_call",
            {"tool": "read", "args": {"path": str(target)}, "tool_call_id": "c1"},
            context,
        )
        self.skills.handle_event(
            "tool_result",
            {"tool": "read", "args": {"path": str(target)},
             "tool_call_id": "c1", "is_error": False},
            context,
        )
        # reads buffer per turn; the flush rides agent_end (direct call:
        # handle_event would also schedule the background curator, which
        # races the temp-dir teardown)
        self.skills._flush_usage()
        record = self.read_state("global")["skills"]["alpha"]
        self.assertEqual(record["uses"], 1)
        self.assertIsNotNone(record["last_used"])

        self.skills.manage_view("global", "alpha")
        self.skills.manage_list("global")
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 1)

        self.skills.record_command_usage({"path": str(target)})
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 2)

        with patch.dict(os.environ, {"YAK_EVOLVE_REVIEW": "1"}):
            self.skills.handle_event(
                "tool_result",
                {"tool": "read", "args": {"path": str(target)}, "is_error": False},
                {"thread": "thread-2", "cwd": str(self.cwd), "turn": 2},
            )
            self.skills._flush_usage()
            self.skills.record_command_usage({"path": str(target)})
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 2)

    def test_a_read_tool_call_alone_counts_once(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        target = self.target("global", "alpha")
        context = {"thread": "thread-1", "cwd": str(self.cwd), "turn": 1}
        params = {"tool": "read", "args": {"path": str(target)}, "tool_call_id": "c9"}
        self.skills.handle_event("tool_call", params, context)
        self.skills._flush_usage()
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 1)
        self.skills.handle_event(
            "tool_result", dict(params, is_error=False), context
        )
        self.skills._flush_usage()
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["uses"], 1)

    def test_curator_indexes_first_then_archives_only_managed_unpinned_unlocked(self):
        for name in ("alpha", "beta"):
            self.skills.manage_write("global", name, skill_md(name), None)
        self.seed("global", "handwritten")

        first = self.skills.curator_run("global")
        self.assertTrue(first["first_run"])
        self.assertEqual(first["archived"], [])
        state = self.read_state("global")
        self.assertEqual(state["runs"], 1)
        self.assertFalse(state["skills"]["handwritten"]["managed"])
        self.assertTrue(state["skills"]["alpha"]["managed"])

        old = time.time() - 100 * 86400
        state["skills"]["alpha"]["last_used"] = old
        state["skills"]["beta"]["last_used"] = old
        state["skills"]["beta"]["pinned"] = True
        self.write_state("global", state)

        second = self.skills.curator_run("global")
        self.assertEqual([item["name"] for item in second["archived"]], ["alpha"])
        state = self.read_state("global")
        self.assertEqual(state["skills"]["alpha"]["status"], "archived")
        self.assertEqual(state["skills"]["beta"]["status"], "active")
        self.assertEqual(state["skills"]["handwritten"]["status"], "active")
        self.assertFalse(self.target("global", "alpha").exists())
        self.assertTrue(Path(state["skills"]["alpha"]["archived_path"]).exists())
        self.assertTrue(self.target("global", "beta").exists())
        self.assertTrue(self.target("global", "handwritten").exists())

        restored = self.skills.curator_restore("global", "alpha")
        self.assertTrue(Path(restored["path"]).exists())
        self.assertEqual(self.read_state("global")["skills"]["alpha"]["status"], "active")

        self.skills.curator_set("global", "alpha", "locked", True)
        self.skills.manage_view("global", "alpha")
        self.assertCode(
            "SKILL_LOCKED", self.skills.manage_write,
            "global", "alpha", skill_md("alpha", "blocked"), digest(skill_md("alpha")),
        )
        denied = self.skills.handle_event(
            "tool_call",
            {"tool": "write", "args": {"path": str(self.target("global", "alpha"))}},
            {"thread": "thread-1", "cwd": str(self.cwd)},
        )
        self.assertEqual(denied["decision"], "deny")
        self.skills.curator_set("global", "alpha", "locked", False)

        state = self.read_state("global")
        state["skills"]["beta"]["last_used"] = time.time() - 40 * 86400
        self.write_state("global", state)
        status = self.skills.curator_status("global", "beta")
        self.assertEqual(status["skills"][0]["status"], "stale")
        self.assertTrue(status["skills"][0]["pinned"])

    def test_exact_duplicate_copies_are_archived_but_different_content_is_not(self):
        self.skills.manage_write("global", "alpha", skill_md("alpha"), None)
        source = self.target("global", "alpha").parent
        shutil.copytree(source, self.target("global", "beta").parent)

        self.skills.curator_run("global")
        state = self.read_state("global")
        state["skills"]["beta"]["managed"] = True
        self.write_state("global", state)

        summary = self.skills.curator_run("global")
        self.assertEqual([item["name"] for item in summary["deduped"]], ["beta"])
        state = self.read_state("global")
        self.assertEqual(state["skills"]["beta"]["status"], "archived")
        self.assertEqual(state["skills"]["beta"]["duplicate_of"], "alpha")
        self.assertEqual(state["skills"]["beta"]["archived_reason"], "duplicate")
        self.assertTrue(state["duplicates"])
        self.assertTrue(self.target("global", "alpha").exists())
        self.assertFalse(self.target("global", "beta").exists())
        self.skills.curator_restore("global", "beta")
        self.assertTrue(self.target("global", "beta").exists())

    def test_identical_project_copy_supersedes_a_global_managed_copy(self):
        content = skill_md("alpha", "same complete skill")
        self.skills.manage_write("global", "alpha", content, None)
        self.skills.manage_write("project", "alpha", content, None)
        self.skills.curator_run("global")
        self.skills.curator_run("project")
        summary = self.skills.curator_run("project")
        self.assertEqual([item["name"] for item in summary["deduped"]], ["alpha"])
        self.assertTrue(self.target("project", "alpha").exists())
        self.assertFalse(self.target("global", "alpha").exists())
        self.assertEqual(
            self.read_state("global")["skills"]["alpha"]["status"], "archived"
        )
        self.skills.curator_restore("global", "alpha")
        self.assertTrue(self.target("global", "alpha").exists())

    def test_semantic_overlap_is_reported_not_destroyed(self):
        self.skills.manage_write(
            "global", "alpha", skill_md(
                "alpha", description="Review rust code and write tests carefully.",
            ), None,
        )
        self.skills.manage_write(
            "global", "beta", skill_md(
                "beta", description="Review rust code and document tests carefully.",
            ), None,
        )
        status = self.skills.curator_status("global")
        names = {row["name"] for row in status["skills"]}
        self.assertEqual(names, {"alpha", "beta"})
        self.assertTrue(any(
            {candidate["a"], candidate["b"]} == {"alpha", "beta"}
            for candidate in status["overlaps"]
        ))
        self.assertTrue(self.target("global", "alpha").exists())
        self.assertTrue(self.target("global", "beta").exists())

    def test_curator_scan_does_not_follow_symlinked_skill_dirs(self):
        outside = self.root / "outside-skill"
        outside.mkdir()
        (outside / "SKILL.md").write_text(skill_md("outside"), encoding="utf-8")
        local = self.user / "extensions" / "skills"
        local.mkdir(parents=True, exist_ok=True)
        self.make_symlink(outside, local / "linked")
        self.skills.curator_run("global")
        self.assertNotIn("linked", self.read_state("global")["skills"])
        self.assertTrue((outside / "SKILL.md").exists())

    def test_curator_help_and_unknown_name(self):
        help_text = SKILLS["curator_command"](self.skills, "help")
        self.assertIn("/curator status", help_text)
        self.assertIn("/curator run", help_text)
        self.assertCode(
            "SKILL_NOT_FOUND", self.skills.curator_status, "global", "missing",
        )

    def test_concurrent_writers_preserve_every_state_record(self):
        script = (
            "import runpy, sys\n"
            "module = runpy.run_path(sys.argv[1])\n"
            "skills = module['Skills'](sys.argv[2], sys.argv[3])\n"
            "skills.manage_write('global', sys.argv[4], sys.argv[5], None)\n"
        )
        names = [f"skill-{index:02d}" for index in range(6)]
        processes = [
            subprocess.Popen(
                [sys.executable, "-c", script, str(SKILLS_PATH),
                 str(self.user), str(self.cwd), name, skill_md(name)],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            for name in names
        ]
        results = [process.communicate() for process in processes]
        for process, (_, errors) in zip(processes, results):
            self.assertEqual(process.returncode, 0, errors)
        state = self.read_state("global")
        self.assertEqual(set(state["skills"]), set(names))
        self.assertTrue(all(state["skills"][name]["managed"] for name in names))


if __name__ == "__main__":
    unittest.main()
