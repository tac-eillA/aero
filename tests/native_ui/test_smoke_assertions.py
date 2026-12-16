#!/usr/bin/env python3
"""Isolated negative tests for the native UI smoke assertions.

These tests do not launch aero, Xvfb, or any external command. They construct
a valid fake Pi capture record and mutate one isolated field at a time to make
sure the checked-in smoke assertions reject unsafe PATH, environment, provider
credential, tool-flag and attachment states instead of silently passing.
"""

import copy
import hashlib
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import run_smoke  # noqa: E402


class SmokeAssertionTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="aero-smoke-assertions-")
        self.root = Path(self._tmp.name).resolve()
        sandbox = self.root / "sandbox"
        for name in (
            "home",
            "config",
            "data/aero",
            "cache",
            "state",
            "tmp",
            "runtime",
            "work/Workspace",
            "bin",
        ):
            (sandbox / name).mkdir(parents=True, exist_ok=True)
        artifacts = self.root / "artifacts"
        (artifacts / "received-images").mkdir(parents=True, exist_ok=True)

        self.runner = object.__new__(run_smoke.SmokeRunner)
        self.runner.sandbox = sandbox
        self.runner.artifacts = artifacts
        self.runner.workspace = sandbox / "work" / "Workspace"
        self.runner.build_fixture_env()
        self.runner.display = ":321"
        self.runner.xauth = sandbox / "Xauthority"
        self.runner.xauth.touch(mode=0o600)
        self.runner.baseline_titles = []
        self.runner.evidence = {}
        self.runner.stage = "assertion-test"
        self.runner.log = lambda _message: None

        self.cwd = self.runner.tmp / "job"
        self.cwd.mkdir()
        width, height = 956, 308
        self.png = (
            b"\x89PNG\r\n\x1a\n"
            + b"\x00\x00\x00\rIHDR"
            + width.to_bytes(4, "big")
            + height.to_bytes(4, "big")
            + b"\x00" * 20
        )
        self.source = self.runner.tmp / "capture.png"
        self.saved = self.runner.artifacts / "received-images" / "capture.png"
        self.source.write_bytes(self.png)
        self.saved.write_bytes(self.png)
        self.record = self.make_record()

    def tearDown(self):
        self._tmp.cleanup()

    def make_record(self):
        env = {
            "HOME": str(self.runner.home),
            "TMPDIR": str(self.runner.tmp),
            "PATH": str(self.runner.bin_dir),
            "DISPLAY": self.runner.display,
            "XAUTHORITY": str(self.runner.xauth),
            "AERO_PI_CLI": str(self.runner.fake_pi),
            "AERO_OPENCODE_CLI": str(self.runner.fake_pi),
            "AERO_CODEX_CLI": str(self.runner.fake_pi),
            "XDG_CONFIG_HOME": str(self.runner.xdg_config),
            "XDG_DATA_HOME": str(self.runner.xdg_data),
            "XDG_CACHE_HOME": str(self.runner.xdg_cache),
            "XDG_STATE_HOME": str(self.runner.xdg_state),
            "XDG_RUNTIME_DIR": str(self.runner.xdg_runtime),
        }
        argv = [
            "--mode",
            "json",
            "--print",
            "--no-session",
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-approve",
            "--no-context-files",
            "--no-tools",
            "--exclude-tools",
            "*",
            "--system-prompt",
            "system",
            "--append-system-prompt",
            "",
            "--provider",
            "aero-fake",
            "--model",
            "fake-vision",
            "@%s" % self.source,
        ]
        return {
            "kind": "proposal",
            "argv": argv,
            "cwd": str(self.cwd),
            "cwd_entries": [],
            "env": env,
            "env_keys": sorted(list(env.keys()) + ["AERO_FAKE_PI_LOG", "LANG"]),
            "prompt": "Interpret the attached hand-drawn sketch\nDo NOT use any tools",
            "attachments": [
                {
                    "path": str(self.source),
                    "basename": self.source.name,
                    "bytes": len(self.png),
                    "sha256": hashlib.sha256(self.png).hexdigest(),
                    "saved": str(self.saved),
                }
            ],
        }

    def records(self):
        return [copy.deepcopy(self.record)]

    def assert_rejected(self, records, expected_message=None):
        with self.assertRaises(run_smoke.SmokeFailure) as caught:
            self.runner.assert_capture_payload(records)
        if expected_message is not None:
            self.assertIn(expected_message, caught.exception.message)

    def test_fixture_env_uses_only_private_path_and_absolute_python_launcher(self):
        env = self.runner.app_env
        self.assertEqual(env["PATH"], str(self.runner.bin_dir))
        self.assertTrue(Path(env["PATH"]).is_absolute())
        self.assertTrue(run_smoke.path_within(env["PATH"], self.runner.sandbox))
        self.assertFalse((self.runner.bin_dir / "python3").exists())
        first_line = self.runner.fake_pi.read_text(encoding="utf-8").splitlines()[0]
        self.assertTrue(first_line.startswith("#!"))
        interpreter = first_line[2:]
        self.assertTrue(os.path.isabs(interpreter))
        self.assertEqual(Path(interpreter), Path(sys.executable).resolve())
        self.assertTrue(os.access(self.runner.fake_pi, os.X_OK))
        markers = ("API_KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL")
        for key in env:
            upper = key.upper()
            self.assertFalse(any(marker in upper for marker in markers), key)

    def test_valid_record_passes(self):
        self.runner.assert_capture_payload(self.records())

    def test_rejects_ambient_fallback_path_entry(self):
        records = self.records()
        records[0]["env"]["PATH"] += os.pathsep + "/run/current-system/sw/bin"
        self.assert_rejected(records, "expected isolated")

    def test_rejects_empty_relative_duplicate_and_workspace_path_entries(self):
        for suffix in (
            os.pathsep,
            os.pathsep + ".",
            os.pathsep + "relative-bin",
            os.pathsep + str(self.runner.bin_dir),
            os.pathsep + str(self.runner.workspace),
            os.pathsep + os.getcwd(),
        ):
            with self.subTest(suffix=suffix):
                records = self.records()
                records[0]["env"]["PATH"] += suffix
                self.assert_rejected(records, "expected isolated")

    def test_rejects_missing_or_non_string_path(self):
        for value in (None, "", "relative-bin"):
            with self.subTest(value=value):
                records = self.records()
                if value is None:
                    records[0]["env"].pop("PATH", None)
                else:
                    records[0]["env"]["PATH"] = value
                self.assert_rejected(records)

    def test_rejects_wrong_isolated_env_values(self):
        mutations = {
            "HOME": str(self.root / "real-home"),
            "XDG_CONFIG_HOME": str(self.root / "real-config"),
            "XDG_DATA_HOME": str(self.root / "real-data"),
            "XDG_CACHE_HOME": str(self.root / "real-cache"),
            "XDG_STATE_HOME": str(self.root / "real-state"),
            "XDG_RUNTIME_DIR": str(self.root / "real-runtime"),
            "XAUTHORITY": str(self.root / "real-Xauthority"),
            "DISPLAY": ":0",
            "AERO_PI_CLI": "/usr/bin/pi",
        }
        for key, value in mutations.items():
            with self.subTest(key=key):
                records = self.records()
                records[0]["env"][key] = value
                self.assert_rejected(records, key)

    def test_rejects_provider_keys_and_forbidden_environment_variables(self):
        for key in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "AWS_ACCESS_KEY_ID"):
            with self.subTest(key=key):
                records = self.records()
                records[0]["env_keys"].append(key)
                self.assert_rejected(records, "credential-like")
        for key in ("CODEX_HOME", "PI_CODING_AGENT_DIR", "SSH_AUTH_SOCK"):
            with self.subTest(key=key):
                records = self.records()
                records[0]["env_keys"].append(key)
                self.assert_rejected(records, "forbidden environment")

    def test_rejects_extra_or_tool_enabled_proposal_invocations(self):
        duplicates = self.records()
        duplicates.append(copy.deepcopy(duplicates[0]))
        self.assert_rejected(duplicates, "exactly 1 capture proposal")

        missing_no_tools = self.records()
        missing_no_tools[0]["argv"].remove("--no-tools")
        self.assert_rejected(missing_no_tools, "missing --no-tools")

        with_tools = self.records()
        with_tools[0]["argv"].append("--tools")
        self.assert_rejected(with_tools, "unexpectedly passes --tools")

        missing_exclude = self.records()
        index = missing_exclude[0]["argv"].index("--exclude-tools")
        del missing_exclude[0]["argv"][index : index + 2]
        self.assert_rejected(missing_exclude, "--exclude-tools")

    def test_rejects_prompt_leak_and_bad_attachments(self):
        leaked_prompt = self.records()
        leaked_prompt[0]["prompt"] += "\n%s" % self.runner.workspace
        self.assert_rejected(leaked_prompt, "leaked path")

        workspace_attachment = self.records()
        workspace_attachment[0]["attachments"][0]["path"] = str(
            self.runner.workspace / "capture.png"
        )
        self.assert_rejected(workspace_attachment, "not under the isolated TMPDIR")

        two_attachments = self.records()
        two_attachments[0]["attachments"].append(
            copy.deepcopy(two_attachments[0]["attachments"][0])
        )
        self.assert_rejected(two_attachments, "exactly 1 captured PNG attachment")

        nonempty_cwd = self.records()
        nonempty_cwd[0]["cwd_entries"] = ["leak.txt"]
        self.assert_rejected(nonempty_cwd, "temporary workspace was not empty")


if __name__ == "__main__":
    unittest.main(verbosity=2)
