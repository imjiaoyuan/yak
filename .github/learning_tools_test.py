import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import stat
import subprocess
import sys
import time
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
SKILLS_PATH = ROOT / "extensions" / "skills" / "main.py"
MEMORY_PATH = ROOT / "extensions" / "memory.py"

SKILLS = runpy.run_path(str(SKILLS_PATH))
STORAGE = SKILLS["storage"]
MEMORY = runpy.run_path(str(MEMORY_PATH))


def skill_md(name, body="Body", description=None):
    description = description or f"Use {name} when the task matches."
    return f"---\nname: {name}\ndescription: {description}\n---\n{body}\n"


def digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def run_protocol(module, messages, env=None):
    stdin = io.StringIO("".join(json.dumps(message) + "\n" for message in messages))
    stdout = io.StringIO()
    with patch.dict(os.environ, env or {}):
        with patch.object(sys, "stdin", stdin), contextlib.redirect_stdout(stdout):
            module["main"]()
    return [json.loads(line) for line in stdout.getvalue().splitlines() if line.strip()]


class TempProject(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.user = self.root / "user"
        self.user.mkdir()
        clean_env = patch.dict(os.environ, {"YAK_EVOLVE_REVIEW": "", "YAK_USER_PATH": str(self.user),
                                            "YAK_EVOLVE_SOURCE_THREAD": "", "YAK_EVOLVE_SOURCE_TURN": ""})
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
        with self.assertRaises(SKILLS["ManageError"]) as caught:
            call(*args, **kwargs)
        self.assertEqual(caught.exception.code, code)


class SkillManageTests(TempProject):
    def test_write_creates_and_updates_with_snapshot(self):
        content = skill_md("alpha", "first body")
        created = self.skills.manage_write("global", "alpha", content, None)
        target = self.target("global", "alpha")

        self.assertTrue(created["created"])
        self.assertEqual(target.read_text(encoding="utf-8"), content)
        self.assertEqual(created["sha256"], digest(content))
        self.assertEqual(self.skills.manage_list("global")["skills"], [{
            "name": "alpha",
            "path": str(target),
            "bytes": len(content.encode("utf-8")),
            "sha256": digest(content),
        }])
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(target.parent.stat().st_mode), 0o700)
            self.assertEqual(
                stat.S_IMODE((self.user / "extensions" / "skills").stat().st_mode),
                0o700,
            )
            self.assertEqual(stat.S_IMODE(self.user.stat().st_mode), 0o700)

        viewed = self.skills.manage_view("global", "alpha")
        self.assertEqual(viewed["content"], content)
        self.assertEqual(viewed["sha256"], digest(content))

        updated = self.skills.manage_write(
            "global", "alpha", skill_md("alpha", "second body"), viewed["sha256"]
        )
        self.assertFalse(updated["created"])
        self.assertEqual(target.read_text(encoding="utf-8"), skill_md("alpha", "second body"))
        snapshot = Path(str(target) + ".bak")
        self.assertEqual(snapshot.read_text(encoding="utf-8"), content)
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(snapshot.stat().st_mode), 0o600)

    def test_update_requires_a_view_and_matching_current_bytes(self):
        target, content = self.seed("global", "alpha")
        self.assertCode(
            "SKILL_VIEW_REQUIRED",
            self.skills.manage_write,
            "global",
            "alpha",
            skill_md("alpha", "new"),
            digest(content),
        )

        viewed = self.skills.manage_view("global", "alpha")
        self.assertCode(
            "SKILL_CONFLICT",
            self.skills.manage_write,
            "global",
            "alpha",
            skill_md("alpha", "new"),
            "0" * 64,
        )

        target.write_text(skill_md("alpha", "external"), encoding="utf-8")
        self.assertCode(
            "SKILL_CONFLICT",
            self.skills.manage_write,
            "global",
            "alpha",
            skill_md("alpha", "new"),
            viewed["sha256"],
        )
        self.assertEqual(
            target.read_text(encoding="utf-8"), skill_md("alpha", "external")
        )

        fresh = self.skills.manage_view("global", "alpha")
        self.skills.manage_write("global", "alpha", skill_md("alpha", "new"), fresh["sha256"])
        self.assertEqual(target.read_text(encoding="utf-8"), skill_md("alpha", "new"))
        self.assertCode(
            "SKILL_VIEW_REQUIRED",
            self.skills.manage_write,
            "global",
            "alpha",
            skill_md("alpha", "again"),
            digest(skill_md("alpha", "new")),
        )

    def test_new_target_needs_empty_hash_and_absent_file(self):
        content = skill_md("beta")
        self.assertCode(
            "SKILL_NEW_EXPECTED_HASH",
            self.skills.manage_write,
            "global",
            "beta",
            content,
            "a" * 64,
        )
        self.skills.manage_write("global", "beta", content, None)
        self.assertCode(
            "SKILL_EXPECTED_HASH",
            self.skills.manage_write,
            "global",
            "beta",
            content,
            None,
        )

    def test_overlong_line_counts_cannot_be_viewed_or_written_partially(self):
        content = skill_md("many-lines", "x\n" * SKILLS["MAX_SKILL_LINES"])
        self.assertCode("SKILL_CONTENT_TOO_LARGE", self.skills.manage_write,
                        "global", "many-lines", content, None)
        self.seed("global", "many-lines", content)
        self.assertCode("SKILL_CONTENT_TOO_LARGE", self.skills.manage_view,
                        "global", "many-lines")

    def test_name_content_and_frontmatter_validation(self):
        for name in ("../escape", "a/b", "..", "Upper", "-lead", "trail-", "a--b", "x" * 65):
            with self.subTest(name=name):
                self.assertCode(
                    "SKILL_NAME_INVALID",
                    self.skills.manage_write,
                    "global",
                    name,
                    skill_md("valid"),
                    None,
                )
        self.assertFalse((self.user / "escape").exists())

        self.assertCode(
            "SKILL_FRONTMATTER",
            self.skills.manage_write,
            "global",
            "alpha",
            "# no frontmatter\n",
            None,
        )
        self.assertCode(
            "SKILL_FRONTMATTER",
            self.skills.manage_write,
            "global",
            "alpha",
            "---\nname: alpha\n---\nbody\n",
            None,
        )
        self.assertCode(
            "SKILL_FRONTMATTER",
            self.skills.manage_write,
            "global",
            "alpha",
            skill_md("other"),
            None,
        )
        oversized = skill_md("huge", "x" * SKILLS["MAX_SKILL_BYTES"])
        self.assertCode(
            "SKILL_CONTENT_TOO_LARGE",
            self.skills.manage_write,
            "global",
            "huge",
            oversized,
            None,
        )

    def test_list_is_scoped_to_local_homes_and_skips_repos(self):
        self.seed("global", "alpha")
        self.seed("project", "beta")
        repo = self.user / "extensions" / "skills" / "repos" / "pack" / "gamma"
        repo.mkdir(parents=True)
        (repo / "SKILL.md").write_text(skill_md("gamma"), encoding="utf-8")
        invalid = self.user / "extensions" / "skills" / "Bad"
        invalid.mkdir(parents=True)
        (invalid / "SKILL.md").write_text(skill_md("Bad"), encoding="utf-8")

        self.assertEqual(
            [row["name"] for row in self.skills.manage_list("global")["skills"]], ["alpha"]
        )
        self.assertEqual(
            [row["name"] for row in self.skills.manage_list("project")["skills"]], ["beta"]
        )
        self.assertCode("SKILL_NOT_FOUND", self.skills.manage_view, "global", "gamma")

    def test_project_scope_requires_a_root_or_creates_yak_at_the_git_root(self):
        outside = self.root / "outside"
        outside.mkdir()
        if SKILLS["project_root"](str(outside)) is not None:
            self.skipTest("temp dir sits inside a git work tree on this host")
        lonely = SKILLS["Skills"](str(self.user), str(outside))
        self.assertCode("SKILL_NO_PROJECT_ROOT", lonely.manage_list, "project")

        repo = self.root / "repo"
        (repo / ".git").mkdir(parents=True)
        nested = repo / "nested"
        nested.mkdir()
        rooted = SKILLS["Skills"](str(self.user), str(nested))
        rooted.manage_write("project", "delta", skill_md("delta"), None)
        self.assertTrue(
            (repo / ".yak" / "extensions" / "skills" / "delta" / "SKILL.md").is_file()
        )

    def test_symlinked_targets_and_containers_are_refused(self):
        outside = self.root / "outside.md"
        outside.write_text(skill_md("escape"), encoding="utf-8")
        target = self.target("global", "linked")
        target.parent.mkdir(parents=True)
        self.make_symlink(outside, target)
        self.assertCode("SKILL_SYMLINK", self.skills.manage_view, "global", "linked")
        self.assertCode(
            "SKILL_SYMLINK",
            self.skills.manage_write,
            "global",
            "linked",
            skill_md("linked"),
            None,
        )

        outside_dir = self.root / "outside-skill"
        outside_dir.mkdir()
        (outside_dir / "SKILL.md").write_text(skill_md("container"), encoding="utf-8")
        container = self.user / "extensions" / "skills" / "container"
        container.parent.mkdir(parents=True, exist_ok=True)
        self.make_symlink(outside_dir, container)
        self.assertCode("SKILL_SYMLINK", self.skills.manage_view, "global", "container")

        self.seed("global", "snap")
        viewed = self.skills.manage_view("global", "snap")
        snapshot = Path(str(self.target("global", "snap")) + ".bak")
        self.make_symlink(outside, snapshot)
        self.assertCode(
            "SKILL_SYMLINK",
            self.skills.manage_write,
            "global",
            "snap",
            skill_md("snap", "new"),
            viewed["sha256"],
        )

    def test_concurrent_processes_create_one_winner(self):
        script = (
            "import runpy, sys\n"
            "module = runpy.run_path(sys.argv[1])\n"
            "try:\n"
            "    skills = module['Skills'](sys.argv[2], sys.argv[3])\n"
            "    skills.manage_write('global', 'race', sys.argv[4], None)\n"
            "    print('ok')\n"
            "except module['ManageError'] as error:\n"
            "    print('error:' + error.code)\n"
        )
        content = skill_md("race")
        processes = [
            subprocess.Popen(
                [
                    sys.executable,
                    "-c",
                    script,
                    str(SKILLS_PATH),
                    str(self.user),
                    str(self.cwd),
                    content,
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            for _ in range(8)
        ]
        results = [process.communicate() for process in processes]
        for process, (_, errors) in zip(processes, results):
            self.assertEqual(process.returncode, 0, errors)
        outputs = [out.strip() for out, _ in results]
        self.assertEqual(outputs.count("ok"), 1, outputs)
        self.assertTrue(all(value == "ok" or value.startswith("error:SKILL_") for value in outputs))
        self.assertEqual(
            self.target("global", "race").read_text(encoding="utf-8"), content
        )

    def test_a_lock_held_by_another_process_fails_loudly(self):
        target = self.target("global", "busy")
        target.parent.mkdir(parents=True)
        holder = subprocess.Popen(
            [
                sys.executable,
                "-c",
                "import sys, time\n"
                "sys.path.insert(0, %r)\n" % str(ROOT / "extensions")
                + "from _learning import storage\n"
                # writes and the curator lock the skill directory, so a
                # foreign holder of that directory is what blocks a write
                "with storage.locked(%r):\n" % str(target.parent)
                + "    time.sleep(5)\n",
            ],
        )
        self.addCleanup(holder.kill)
        self.addCleanup(holder.wait)
        time.sleep(0.5)
        original_locked = STORAGE.locked

        def short_locked(path, timeout=0.2):
            return original_locked(path, timeout=timeout)

        STORAGE.locked = short_locked

        def restore():
            STORAGE.locked = original_locked

        self.addCleanup(restore)
        self.assertCode(
            "SKILL_LOCKED",
            self.skills.manage_write,
            "global",
            "busy",
            skill_md("busy"),
            None,
        )

    def test_review_child_can_write_through_guarded_skill_tool(self):
        messages = [
            {
                "id": 1,
                "type": "initialize",
                "params": {"user_dir": str(self.user), "cwd": str(self.cwd)},
            },
            {
                "id": 2,
                "type": "call_tool",
                "name": "skill_manage",
                "args": {
                    "action": "write",
                    "scope": "global",
                    "name": "blocked",
                    "content": skill_md("blocked"),
                    "expected_hash": "",
                },
            },
            {
                "id": 3,
                "type": "call_tool",
                "name": "skill_manage",
                "args": {"action": "list", "scope": "global"},
            },
            {"id": 4, "type": "shutdown"},
        ]
        replies = run_protocol(SKILLS, messages, {"YAK_EVOLVE_REVIEW": "1"})
        tools = [tool["name"] for tool in replies[0]["result"]["tools"]]
        self.assertIn("skill_manage", tools)
        self.assertTrue(json.loads(replies[1]["result"])["created"])
        self.assertEqual(json.loads(replies[2]["result"])["skills"][0]["name"], "blocked")
        self.assertTrue(self.target("global", "blocked").exists())

    def test_protocol_view_returns_content_and_sha256(self):
        content = skill_md("alpha", "protocol body")
        self.skills.manage_write("global", "alpha", content, None)
        messages = [
            {
                "id": 1,
                "type": "initialize",
                "params": {"user_dir": str(self.user), "cwd": str(self.cwd)},
            },
            {
                "id": 2,
                "type": "call_tool",
                "name": "skill_manage",
                "args": {"action": "view", "scope": "global", "name": "alpha"},
            },
            {"id": 3, "type": "shutdown"},
        ]
        replies = run_protocol(SKILLS, messages)
        self.assertIn(f"sha256: {digest(content)}", replies[1]["result"])
        self.assertIn(content, replies[1]["result"])


class MemoryTests(TempProject):
    def test_append_dedups_repeats_and_sets_private_modes(self):
        path = self.user / "YAK.md"
        wrote, error = MEMORY["remember_at"](str(path), "likes concise replies")
        self.assertTrue(wrote, error)
        wrote, error = MEMORY["remember_at"](str(path), "likes concise replies")
        self.assertFalse(wrote)
        self.assertIsNone(error)
        text = path.read_text(encoding="utf-8")
        self.assertEqual(text.count("likes concise replies"), 1)
        self.assertRegex(text, r"^- \[\d{4}-\d{2}-\d{2}\] likes concise replies\n$")
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(self.user.stat().st_mode), 0o700)

    def test_dedup_compares_the_fact_not_a_substring(self):
        path = self.user / "YAK.md"
        self.assertEqual(MEMORY["remember_at"](str(path), "cat"), (True, None))
        self.assertEqual(MEMORY["remember_at"](str(path), "category"), (True, None))
        self.assertEqual(MEMORY["remember_at"](str(path), "CAT"), (False, None))
        text = path.read_text(encoding="utf-8")
        self.assertIn("] cat\n", text)
        self.assertIn("] category\n", text)

    def test_update_snapshots_the_previous_file(self):
        path = self.user / "YAK.md"
        self.assertEqual(MEMORY["remember_at"](str(path), "first fact"), (True, None))
        self.assertEqual(MEMORY["remember_at"](str(path), "second fact"), (True, None))
        # the snapshot lives in the extension's own directory, not beside the
        # global memory file: the user root keeps only YAK.md itself
        snapshot = self.user / "extensions" / "memory" / "YAK.md.bak"
        self.assertFalse(Path(str(path) + ".bak").exists())
        self.assertIn("first fact", snapshot.read_text(encoding="utf-8"))
        self.assertNotIn("second fact", snapshot.read_text(encoding="utf-8"))
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(snapshot.stat().st_mode), 0o600)

    def test_a_legacy_sidecar_migrates_into_the_extension_directory(self):
        path = self.user / "YAK.md"
        path.write_text("- [2026-01-01] older fact\n", encoding="utf-8")
        legacy_snapshot = Path(str(path) + ".bak")
        legacy_snapshot.write_text("- [2025-12-01] before that\n", encoding="utf-8")
        self.assertEqual(MEMORY["remember_at"](str(path), "new fact"), (True, None))
        snapshot = self.user / "extensions" / "memory" / "YAK.md.bak"
        self.assertFalse(legacy_snapshot.exists())
        # the snapshot is one write deep: the migrated file was superseded by
        # the pre-write content of this very write
        self.assertIn("older fact", snapshot.read_text(encoding="utf-8"))
        self.assertNotIn("new fact", snapshot.read_text(encoding="utf-8"))

    def test_a_project_memory_keeps_its_sidecars_beside_it(self):
        project = self.project
        (project / ".yak").mkdir(parents=True, exist_ok=True)
        path = project / ".yak" / "YAK.md"
        for fact in ("p fact", "p fact two"):
            receipt = MEMORY["append_fact"](str(path), fact, scope="project")
            self.assertTrue(receipt)
        self.assertTrue(Path(str(path) + ".bak").is_file())
        self.assertFalse((self.user / "extensions" / "memory" / "YAK.md.bak").exists())

    def test_system_section_surfaces_an_unreadable_memory_file(self):
        path = self.user / "YAK.md"
        path.mkdir()
        section = MEMORY["memory_section"](str(path), "user_memory")
        self.assertIn("unreadable", section)

    def test_read_errors_surface_instead_of_looking_empty(self):
        path = self.user / "YAK.md"
        path.mkdir()
        wrote, error = MEMORY["remember_at"](str(path), "new fact")
        self.assertIsNone(wrote)
        self.assertIn("MEMORY_READ", error)
        self.assertTrue(path.is_dir())

    def test_symlinked_memory_file_is_refused(self):
        real = self.root / "real.md"
        real.write_text("keep me", encoding="utf-8")
        path = self.user / "YAK.md"
        self.make_symlink(real, path)
        wrote, error = MEMORY["remember_at"](str(path), "new fact")
        self.assertIsNone(wrote)
        self.assertIn("MEMORY_SYMLINK", error)
        self.assertEqual(real.read_text(encoding="utf-8"), "keep me")

    def test_project_memory_can_create_yak_at_the_git_root(self):
        project = self.root / "git-project"
        project.mkdir()
        (project / ".git").mkdir()
        with patch.object(os, "getcwd", return_value=str(project)):
            path = MEMORY["project_memory_path"]()
        self.assertEqual(Path(path), project / ".yak" / "YAK.md")
        wrote, error = MEMORY["remember_at"](str(path), "project fact")
        self.assertTrue(wrote)
        self.assertIsNone(error)

    def test_initialize_shows_project_memory_before_yak_exists(self):
        project = self.root / "new-project"
        project.mkdir()
        (project / ".git").mkdir()
        section = MEMORY["system_section"](
            {"user_dir": str(self.user), "cwd": str(project)}
        )
        self.assertIn(f'<project_memory path="{project / ".yak" / "YAK.md"}">', section)
        self.assertIn("empty", section)
        self.assertFalse((project / ".yak").exists())

    def test_global_yak_is_not_a_project_memory_root(self):
        home = self.root / "home"
        global_yak = home / ".yak"
        global_yak.mkdir(parents=True)
        cwd = home / "unrooted" / "sub"
        cwd.mkdir(parents=True)
        with patch.dict(os.environ, {"YAK_USER_PATH": str(global_yak)}):
            self.assertIsNone(MEMORY["project_memory_path"](str(cwd)))
            section = MEMORY["system_section"](
                {"user_dir": str(global_yak), "cwd": str(cwd)}
            )
        self.assertNotIn("<project_memory", section)
        self.assertEqual(section.count("<user_memory"), 1)

    def test_memory_policy_requires_project_scope_and_excludes_task_logs(self):
        policy = MEMORY["MEMORY_POLICY"]
        self.assertIn("project facts must use project=true", policy)
        self.assertIn("create .yak at the project root if needed", policy)
        self.assertIn("not task logs", policy)
        self.assertIn("Write only when explicitly asked", policy)
        section = MEMORY["system_section"](
            {"user_dir": str(self.user), "cwd": str(self.cwd)}
        )
        self.assertEqual(section.count(policy), 1)
        self.assertIn("Write only when explicitly asked", section)
        self.assertIn("project facts must use project=true", section)
        self.assertNotIn(policy, MEMORY["DESCRIPTION"])
        self.assertIn("explicitly asks", MEMORY["DESCRIPTION"])
        self.assertIn("project=true", MEMORY["DESCRIPTION"])
        self.assertNotIn("Memory:", MEMORY["memory_section"](str(self.user / "YAK.md"), "user_memory"))
        self.assertNotIn("Memory:", MEMORY["memory_section"](str(self.project / ".yak" / "YAK.md"), "project_memory"))

    def test_memory_policy_is_emitted_once_with_both_memory_blocks(self):
        (self.user / "YAK.md").write_text("- [2026-01-01] global fact\n", encoding="utf-8")
        (self.project / ".yak" / "YAK.md").write_text("- [2026-01-02] project fact\n", encoding="utf-8")
        section = MEMORY["system_section"](
            {"user_dir": str(self.user), "cwd": str(self.cwd)}
        )
        policy = MEMORY["MEMORY_POLICY"]
        self.assertEqual(section.count(policy), 1)
        self.assertEqual(section.count("<user_memory"), 1)
        self.assertEqual(section.count("<project_memory"), 1)
        self.assertLess(section.index(policy), section.index("<user_memory"))

    def test_review_child_can_record_durable_memory(self):
        path = self.user / "YAK.md"
        with patch.dict(os.environ, {"YAK_EVOLVE_REVIEW": "1"}):
            wrote, error = MEMORY["remember_at"](str(path), "durable fact")
        self.assertTrue(wrote)
        self.assertIsNone(error)
        self.assertIn("durable fact", path.read_text(encoding="utf-8"))

    def test_concurrent_processes_preserve_every_line(self):
        script = (
            "import runpy, sys\n"
            "module = runpy.run_path(sys.argv[1])\n"
            "wrote, error = module['remember_at'](sys.argv[2], sys.argv[3])\n"
            "if error:\n"
            "    sys.stderr.write(error + '\\n')\n"
            "    sys.exit(1)\n"
        )
        path = self.user / "YAK.md"
        facts = [f"concurrent-{index:02d}-fact" for index in range(12)]
        processes = [
            subprocess.Popen(
                [sys.executable, "-c", script, str(MEMORY_PATH), str(path), fact],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            for fact in facts
        ]
        results = [process.communicate() for process in processes]
        for process, (_, errors) in zip(processes, results):
            self.assertEqual(process.returncode, 0, errors)
        text = path.read_text(encoding="utf-8")
        for fact in facts:
            self.assertIn(f"] {fact}\n", text)
        self.assertEqual(sum(1 for line in text.splitlines() if line.startswith("- [")), len(facts))


if __name__ == "__main__":
    unittest.main()
