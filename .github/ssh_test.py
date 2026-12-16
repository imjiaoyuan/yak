import json
import os
import runpy
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class SshExtensionTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = Path(self.scratch.name) / "user"
        self.user.mkdir()
        self.env = patch.dict(os.environ, {"YAK_USER_PATH": str(self.user)})
        self.env.start()
        self.addCleanup(self.env.stop)

    def load(self):
        return runpy.run_path(str(ROOT / "ssh.py"))

    def write_hosts(self, payload):
        home = self.user / "extensions" / "ssh"
        home.mkdir(parents=True, exist_ok=True)
        (home / "ssh.json").write_text(json.dumps(payload), encoding="utf-8")

    def test_the_command_line_is_hardened_and_pins_host_keys(self):
        self.write_hosts({"dev": {"host": "10.0.0.5"}})
        module = self.load()
        argv = module["ssh_argv"]({"host": "10.0.0.5", "user": "root", "port": 2222},
                                  "dev")
        joined = " ".join(argv)
        for expected in ("BatchMode=yes", "ForwardAgent=no", "ForwardX11=no",
                         "ClearAllForwardings=yes", "StrictHostKeyChecking=yes",
                         "GlobalKnownHostsFile=none", "HostKeyAlias=10.0.0.5"):
            self.assertIn(expected, joined)
        known = [arg for arg in argv if arg.startswith("UserKnownHostsFile=")][0]
        self.assertTrue(known.endswith(os.path.join("extensions", "ssh", "known_hosts")),
                        known)
        self.assertEqual(argv[-2:], ["--", "10.0.0.5"])

    def test_host_fields_cannot_smuggle_ssh_options(self):
        self.write_hosts({"dev": {"host": "10.0.0.5"}})
        module = self.load()
        for entry in ({"host": "-oProxyCommand=sh"},
                      {"host": "10.0.0.5", "user": "root -x"},
                      {"host": "10.0.0.5", "port": "22"},
                      {"host": "10.0.0.5", "known_hosts": "-x"}):
            with self.assertRaises(ValueError, msg=repr(entry)):
                module["ssh_argv"](entry, "dev")

    def test_flat_and_wrapped_host_maps_both_load(self):
        self.write_hosts({"dev": {"host": "10.0.0.5"}})
        self.assertEqual(sorted(self.load()["HOSTS"]), ["dev"])
        self.write_hosts({"hosts": {"gpu": {"host": "gpu.lab"}}})
        self.assertEqual(sorted(self.load()["HOSTS"]), ["gpu"])

    def test_an_unknown_host_is_a_typed_failure(self):
        module = self.load()
        status, text, timed_out = module["run_ssh"]("nope", "true")
        self.assertEqual(status, 1)
        self.assertIn("unknown host 'nope'", text)
        self.assertFalse(timed_out)

    def test_status_without_hosts_names_the_plugin_home(self):
        text = self.load()["status"]()
        self.assertIn("no hosts configured", text)
        self.assertIn(os.path.join("extensions", "ssh"), text)

    def test_remote_shell_quoting_is_single_quoted(self):
        module = self.load()
        self.assertEqual(module["sh_quote"]("plain"), "'plain'")
        self.assertEqual(module["sh_quote"]("a'b"), "'a'\\''b'")


if __name__ == "__main__":
    unittest.main()
