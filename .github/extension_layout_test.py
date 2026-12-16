import contextlib
import io
import json
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


WORKFLOW = Path(__file__).resolve().parents[1] / "extensions/workflow/main.py"
PROBE_GRAPH = {
    "name": "probe",
    "version": 1,
    "entry": "approve",
    "state": {},
    "nodes": {"approve": {"kind": "human", "prompt": "ok"}},
}


class ExtensionLayoutTests(unittest.TestCase):
    def test_skills_namespace_roots_and_collection_symlinks(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/skills/main.py"))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            # a real skill, an installed collection symlink, and unscanned
            # collection stores: only the namespace entries are advertised
            for relative, name, symlink in (
                ("extensions/skills/custom", "custom", None),
                ("extensions/skills/repos/academic/paper", "paper", "extensions/skills/paper"),
                ("extensions/skills/repos/nature/skills/figure", "figure", None),
                ("extensions/skills/repos/nature/examples/example", "example", None),
                ("extensions/skills/local/legacy", "legacy", None),
            ):
                directory = root / relative
                directory.mkdir(parents=True)
                (directory / "SKILL.md").write_text(
                    f"---\nname: {name}\ndescription: A sample skill.\n---\nBody\n", encoding="utf-8")
                if symlink:
                    target = root / symlink
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.symlink_to(directory, target_is_directory=True)
            with patch.object(Path, "home", return_value=root):
                skills = module["discover"](str(root), root, {"figure"})
            self.assertEqual({skill["name"] for skill in skills}, {"custom", "paper", "legacy"})

    def test_migrate_layout_moves_local_skills_into_the_namespace(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/skills/main.py"))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            for relative, skill, symlink in (
                ("extensions/skills/local/mine", True, None),
                ("extensions/skills/repos/academic/paper", True, None),
                ("extensions/skills/local/scripts", False, "extensions/skills/repos/academic/scripts"),
            ):
                directory = root / relative
                if symlink:
                    (root / symlink).mkdir(parents=True)
                    directory.symlink_to(root / symlink, target_is_directory=True)
                else:
                    directory.mkdir(parents=True)
                if skill:
                    (directory / "SKILL.md").write_text(
                        "---\nname: s\ndescription: d\n---\nBody\n", encoding="utf-8")
            (root / "extensions/skills/local/flat.md").write_text("---\nname: flat\ndescription: d\n---\nBody\n", encoding="utf-8")
            module["migrate_layout"](root, root)
            base = root / "extensions" / "skills"
            self.assertTrue((base / "mine" / "SKILL.md").is_file())
            self.assertTrue((base / "flat.md").is_file())
            self.assertFalse((base / "scripts").exists())  # not a skill: stays behind
            self.assertTrue((base / "local" / "scripts").is_dir())
            self.assertTrue((base / "repos" / "academic").exists())  # the store is untouched
            self.assertTrue((base / "local" / "scripts").is_symlink())  # a helper symlink is not a skill
            module["migrate_layout"](root, root)  # idempotent

    def test_commands_use_plugin_owned_templates(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/commands/main.py"))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            directory = root / "extensions/commands/templates"
            directory.mkdir(parents=True)
            (directory / "sample.md").write_text("Sample prompt", encoding="utf-8")
            self.assertIn("sample", module["names"](str(root), str(root)))

    def test_model_pin_uses_plugin_owned_state(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/model_pin.py"))
        with tempfile.TemporaryDirectory() as scratch:
            with patch.dict(os.environ, {"YAK_USER_PATH": scratch}):
                self.assertEqual(Path(module["pins_path"]()), Path(scratch) / "extensions/model_pin/pins.json")

    def test_workflow_uses_plugin_owned_graph_and_run_homes(self):
        module = runpy.run_path(str(WORKFLOW))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            user, work = root / "user", root / "work"
            work.mkdir()
            with patch.dict(os.environ, {"YAK_USER_PATH": str(user)}), \
                    patch.object(os, "getcwd", return_value=str(work)):
                self.assertEqual(Path(module["graphs_dir"]()), user / "extensions/workflow/graphs")
                self.assertEqual(Path(module["runs_dir"]()), user / "extensions/workflow/runs")
                self.assertEqual(Path(module["run_path"]("01sample")),
                                 user / "extensions/workflow/runs/01sample.jsonl")
                homes = [Path(home) for home, _ in module["graph_homes"]()]
                self.assertIn(work / ".yak/extensions/workflow/graphs", homes)
                self.assertIn(user / "extensions/workflow/graphs", homes)

                # a leftover single-file install collides with the plugin home
                # and is refused loudly instead of half-creating the layout
                (user / "extensions").mkdir(parents=True)
                (user / "extensions/workflow").write_text("#!/usr/bin/env python3\n", encoding="utf-8")
                with self.assertRaises(module["WorkflowError"]):
                    module["ensure_runs_home"]()
                (user / "extensions/workflow").unlink()

                project_graphs = work / ".yak/extensions/workflow/graphs"
                project_graphs.mkdir(parents=True)
                (project_graphs / "probe.json").write_text(json.dumps(PROBE_GRAPH), encoding="utf-8")
                self.assertIn("probe", module["load_graphs"]())

                started = module["start_run"](PROBE_GRAPH, {}, graphs={"probe": PROBE_GRAPH})
                self.assertTrue((user / "extensions/workflow/runs" / (started["run_id"] + ".jsonl")).is_file())

    def test_single_file_examples_are_discoverable_after_a_plain_copy(self):
        # discovery needs an executable entry (or a sidecar command) for a
        # single file on unix: a 0644 example mounts nothing when copied
        if os.name == "nt":
            self.skipTest("the exec bit is unix-only")
        root = Path(__file__).resolve().parents[1] / "extensions"
        missing = []
        for path in sorted(root.iterdir()):
            if not path.is_file() or path.name.endswith(".yak.json"):
                continue
            head = path.read_text(encoding="utf-8", errors="replace")[:4000]
            if "--- yak-tool:" in head:
                continue  # a script tool declares its own interpreter
            sidecar = path.with_name(path.name.rsplit(".", 1)[0] + ".yak.json"
                                     if "." in path.name else path.name + ".yak.json")
            if sidecar.is_file():
                try:
                    declared = json.loads(sidecar.read_text(encoding="utf-8"))
                except json.JSONDecodeError:
                    declared = {}
                if isinstance(declared, dict) and declared.get("command"):
                    continue
            if not os.access(path, os.X_OK):
                missing.append(path.name)
        self.assertEqual(missing, [], f"non-executable single-file examples: {missing}")

    def test_plugin_owned_state_homes_and_legacy_migration(self):
        here = Path(__file__).resolve().parents[1] / "extensions"
        for script, legacy_name, fn in (
            ("todo_board.py", "todos.json", "state_path"),
            ("stop_guard.py", "goals.json", "state_path"),
            ("usage_tracker.py", "usage.jsonl", "ledger_path"),
            ("scheduler.py", "schedules.json", "state_path"),
        ):
            module = runpy.run_path(str(here / script))
            with tempfile.TemporaryDirectory() as scratch:
                user = Path(scratch) / "user"
                user.mkdir()
                (user / legacy_name).write_text('{"legacy": true}', encoding="utf-8")
                module["migrate_legacy"](str(user))
                home = user / "extensions" / Path(script).stem / legacy_name
                self.assertEqual(Path(module[fn](str(user))), home, script)
                self.assertTrue(home.is_file(), script)
                self.assertFalse((user / legacy_name).exists(), script)
                self.assertEqual(home.read_text(encoding="utf-8"), '{"legacy": true}')
                module["migrate_legacy"](str(user))  # idempotent
                # an existing destination wins: the legacy file is left alone
                (user / legacy_name).write_text('{"new": true}', encoding="utf-8")
                home.write_text('{"kept": true}', encoding="utf-8")
                module["migrate_legacy"](str(user))
                self.assertEqual(home.read_text(encoding="utf-8"), '{"kept": true}')
                self.assertTrue((user / legacy_name).is_file(), script)

    def test_scheduler_migrates_the_legacy_log_directory(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/scheduler.py"))
        with tempfile.TemporaryDirectory() as scratch:
            user = Path(scratch) / "user"
            legacy = user / "scheduler-logs"
            legacy.mkdir(parents=True)
            (legacy / "daily-20260101-090000.log").write_text("ran\n", encoding="utf-8")
            module["migrate_legacy"](str(user))
            moved = user / "extensions" / "scheduler" / "logs" / "daily-20260101-090000.log"
            self.assertTrue(moved.is_file())
            self.assertEqual(moved.read_text(encoding="utf-8"), "ran\n")
            self.assertFalse(legacy.exists())
            self.assertEqual(Path(module["logs_dir"](str(user))), moved.parent)

    def test_ssh_plugin_home_holds_hosts_and_pinned_keys(self):
        here = Path(__file__).resolve().parents[1] / "extensions"
        with tempfile.TemporaryDirectory() as scratch:
            user = Path(scratch) / "user"
            user.mkdir()
            (user / "ssh.json").write_text(json.dumps({"dev": {"host": "10.0.0.5"}}), encoding="utf-8")
            (user / "ssh_known_hosts").write_text("10.0.0.5 ssh-ed25519 AAAA\n", encoding="utf-8")
            with patch.dict(os.environ, {"YAK_USER_PATH": str(user)}):
                module = runpy.run_path(str(here / "ssh.py"))
                home = user / "extensions" / "ssh"
                self.assertEqual(Path(module["known_hosts_path"]()), home / "known_hosts")
                self.assertTrue((home / "ssh.json").is_file())
                self.assertTrue((home / "known_hosts").is_file())
                self.assertFalse((user / "ssh.json").exists())
                self.assertEqual(sorted(module["HOSTS"]), ["dev"])
                sock = module["control_socket"]("dev")
                if sock is not None:
                    self.assertEqual(Path(sock).parent, home / "ctl")

    def test_workflow_reads_legacy_homes_in_place(self):
        module = runpy.run_path(str(WORKFLOW))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            user = root / "user"
            legacy = user / "workflows"
            legacy.mkdir(parents=True)
            (legacy / "probe.json").write_text(json.dumps(PROBE_GRAPH), encoding="utf-8")
            run_id = "01legacyprobe"
            log = legacy / (run_id + ".jsonl")
            log.write_text("".join(json.dumps(event) + "\n" for event in (
                {"type": "graph_start", "v": 1, "seq": 1, "graph": "probe", "graph_version": 1,
                 "entry": "approve", "models": {}, "input": {}},
                {"type": "node_start", "v": 1, "seq": 2, "node": "approve"},
                {"type": "human_interrupt", "v": 1, "seq": 3, "node": "approve", "prompt": "ok"},
                {"type": "graph_wait", "v": 1, "seq": 4, "node": "approve", "reason": "human"},
            )), encoding="utf-8")
            with patch.dict(os.environ, {"YAK_USER_PATH": str(user)}), \
                    patch.object(os, "getcwd", return_value=str(root)):
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    self.assertIn("probe", module["load_graphs"]())
                    # a same-name plugin-owned graph wins over the legacy file
                    plugin_graphs = user / "extensions/workflow/graphs"
                    plugin_graphs.mkdir(parents=True)
                    (plugin_graphs / "probe.json").write_text(
                        json.dumps(dict(PROBE_GRAPH, version=2)), encoding="utf-8")
                    self.assertEqual(module["load_graphs"]()["probe"]["version"], 2)
                    self.assertEqual(Path(module["run_path"]("01legacyprobe")), log)
                    outcome = module["resume_run"](run_id, answer="ok")
                    runs = module["list_runs"]()
                self.assertEqual(outcome["status"], "completed")
                self.assertTrue(log.is_file())  # legacy history stays in place
                self.assertFalse((user / "extensions/workflow/runs" / (run_id + ".jsonl")).exists())
                self.assertIn(run_id, [run.run_id for run in runs])
                warnings = stderr.getvalue()
                self.assertIn("legacy", warnings)
                self.assertIn(str(legacy), warnings)
                self.assertIn(str(user / "extensions/workflow/runs"), warnings)


if __name__ == "__main__":
    unittest.main()
