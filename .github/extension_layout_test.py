import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class ExtensionLayoutTests(unittest.TestCase):
    def test_skills_namespace_roots_and_collection_symlinks(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "examples/extensions/skills"))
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
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "examples/extensions/skills"))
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
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "examples/extensions/commands"))
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            directory = root / "extensions/commands/templates"
            directory.mkdir(parents=True)
            (directory / "sample.md").write_text("Sample prompt", encoding="utf-8")
            self.assertIn("sample", module["names"](str(root), str(root)))

    def test_model_pin_uses_plugin_owned_state(self):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "examples/extensions/model_pin"))
        with tempfile.TemporaryDirectory() as scratch:
            with patch.dict(os.environ, {"YAK_USER_PATH": scratch}):
                self.assertEqual(Path(module["pins_path"]()), Path(scratch) / "extensions/model_pin/pins.json")


if __name__ == "__main__":
    unittest.main()
