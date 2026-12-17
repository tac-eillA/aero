#!/usr/bin/env python3
"""Opt-in native Linux GPUI smoke regression for aero.

Launches an unmodified real aero binary on a private Xvfb with empty private
HOME/XDG/TMP directories, a private temporary workspace, and an absolute fake
AERO_PI_CLI fixture. It drives the installed UI with xdotool and asserts saved
graph state plus the single captured PNG payload at the fake Pi boundary.

Everything stays under one temporary sandbox. No user session, profile,
microphone, device, real agent CLI, credential, or network endpoint is used.
Coordinate constants target the standard 1320x860 window.
"""

import argparse
import ctypes
import hashlib
import json
import os
import random
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

OPT_IN_ENV = "AERO_NATIVE_UI_SMOKE"
SCREEN_SIZE = "1440x900x24"
WINDOW_SIZE = (1320, 860)
SETTLE_SECONDS = 2.0
FAKE_MODEL = "aero-fake/fake-vision"

# Standard 1320x860 window-relative coordinates for the Graphite Desk shell:
# 48px app header + 30px status strip + graph document bar above the workspace
# row; below that a 184px canvas rail, a 40px editor toolbar (centered at
# y=165), the scene stage (x=208..1046, y=191..826), and a 248px docked
# inspector on the right. Draw mode exposes Pen/Eraser/Capture in the
# inspector; the selection page has an action bar above the 24px footer with
# Append at the bottom-right. Measured against a fresh 1320x860 native frame.
COORD = {
    "draw_tool": (561, 165),
    "undo": (613, 165),
    "redo": (644, 165),
    "capture_tool": (1251, 212),
    "rail_add_canvas": (119, 165),
    "rail_canvas_first": (100, 200),
    "rail_canvas_second": (100, 245),
    "append_proposal": (1218, 812),
}
# Interior of the graph stage (not the inspector or rail) for stroke checks.
CANVAS_BOUNDS = (210, 193, 834, 632)  # x, y, width, height
INK_STROKE = [(300, 680), (340, 680), (380, 680), (410, 700)]
CAPTURE_RECT = (260, 630, 240, 110)  # x, y, width, height (encloses INK_STROKE)
SINGLE_TAP = (320, 665)
DOUBLE_TAP = (430, 695)

PROPOSAL_TITLES = {
    "Drawn constraint": "system",
    "Drawn step": "function",
    "Drawn follow-up": "function",
    "Drawn check": "note",
}
PROPOSAL_EDGES = {
    ("Drawn constraint", "Drawn step"),
    ("Drawn step", "Drawn follow-up"),
    ("Drawn follow-up", "Drawn check"),
}

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
FAKE_PI_SOURCE = HERE / "fake_pi.py"


class SmokeFailure(Exception):
    def __init__(self, stage, message):
        super().__init__(message)
        self.stage = stage
        self.message = message


def fail_with(message):
    sys.stderr.write("native-ui-smoke: %s\n" % message)
    raise SystemExit(2)


def require_preflight(binary_arg):
    binary = Path(binary_arg).expanduser()
    try:
        binary = binary.resolve(strict=True)
    except FileNotFoundError:
        fail_with(
            "binary not found: %s\n"
            "Build it first (for example: cargo build --locked) or pass --binary /path/to/aero."
            % binary
        )
    if not binary.is_file():
        fail_with("binary is not a regular file: %s" % binary)
    if not os.access(binary, os.X_OK):
        fail_with("binary is not executable: %s" % binary)

    missing = [name for name in ("Xvfb", "xauth", "xdotool") if shutil.which(name) is None]
    if missing:
        fail_with(
            "missing required command(s) on PATH: %s\n"
            "Required: Xvfb (virtual X server), xauth (private X authority), xdotool (synthetic input).\n"
            "Install them or run inside an environment that provides them, then re-run with %s=1."
            % (", ".join(missing), OPT_IN_ENV)
        )
    try:
        ctypes.CDLL("libX11.so.6")
    except OSError as error:
        fail_with("missing libX11.so.6 (needed to send WM_DELETE_WINDOW): %s" % error)
    vk_icd = os.environ.get("AERO_NATIVE_UI_VK_ICD")
    if vk_icd:
        vk_icd_path = Path(vk_icd)
        if not vk_icd_path.is_absolute() or not vk_icd_path.is_file():
            fail_with(
                "AERO_NATIVE_UI_VK_ICD must be an absolute path to an existing Vulkan ICD JSON file: %s"
                % vk_icd
            )
    if not FAKE_PI_SOURCE.is_file():
        fail_with("test fixture missing: %s" % FAKE_PI_SOURCE)
    return binary


def path_within(path, parent):
    try:
        Path(path).relative_to(parent)
        return True
    except ValueError:
        return False


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def install_fake_pi_launcher(bin_dir):
    """Install the fake Pi launcher with an absolute Python shebang.

    Keeping the interpreter absolute means the private fixture PATH contains
    only the fake CLI directory and never needs a python3 symlink or ambient
    tool directories.
    """
    python = Path(sys.executable).resolve()
    if not python.is_absolute() or not python.is_file():
        fail_with("resolved Python interpreter is not an absolute file: %s" % python)
    source = FAKE_PI_SOURCE.read_text(encoding="utf-8")
    if source.startswith("#!"):
        _, separator, body = source.partition("\n")
        if not separator:
            body = ""
        source = body
    launcher = bin_dir / "pi"
    launcher.write_text("#!%s\n%s" % (python, source), encoding="utf-8")
    os.chmod(launcher, 0o700)
    return launcher


def install_dummy_provider_launcher(bin_dir, name, marker_path):
    """Install a fail-closed dummy CLI that records any attempted invocation."""
    python = Path(sys.executable).resolve()
    if not python.is_absolute() or not python.is_file():
        fail_with("resolved Python interpreter is not an absolute file: %s" % python)
    marker_literal = json.dumps(str(marker_path))
    name_literal = json.dumps(name)
    script = (
        "#!%s\n"
        "import json, os, sys\n"
        "marker = %s\n"
        "record = {'provider': %s, 'argv': sys.argv[1:], 'cwd': os.getcwd()}\n"
        "try:\n"
        "    line = (json.dumps(record, sort_keys=True) + '\\n').encode('utf-8')\n"
        "    fd = os.open(marker, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)\n"
        "    try:\n"
        "        os.write(fd, line)\n"
        "    finally:\n"
        "        os.close(fd)\n"
        "except Exception:\n"
        "    pass\n"
        "sys.stderr.write('aero native-ui smoke dummy provider %s: unexpected invocation refused (marker written)\\n')\n"
        "sys.stderr.flush()\n"
        "sys.exit(97)\n"
    ) % (python, marker_literal, name_literal, name)
    launcher = bin_dir / name
    launcher.write_text(script, encoding="utf-8")
    os.chmod(launcher, 0o700)
    return launcher


def require_private_executable(path, root, label):
    candidate = Path(path)
    if not candidate.is_absolute() or not candidate.is_file() or not os.access(candidate, os.X_OK):
        fail_with("%s is not an absolute executable file: %s" % (label, candidate))
    resolved = candidate.resolve()
    try:
        resolved.relative_to(Path(root).resolve())
    except ValueError:
        fail_with("%s is outside the private sandbox: %s" % (label, candidate))
    return candidate


def parse_geometry(text):
    values = {}
    for line in text.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            values[key.strip()] = value.strip()
    return {
        "x": int(values.get("X", "0")),
        "y": int(values.get("Y", "0")),
        "width": int(values.get("WIDTH", "0")),
        "height": int(values.get("HEIGHT", "0")),
    }


class SmokeRunner:
    def __init__(self, binary, artifacts_arg, keep):
        self.binary = binary
        self.keep = keep
        self.stage = "preflight"
        self.artifacts_external = artifacts_arg is not None
        self.success = False
        self.sandbox = None
        self.artifacts = None
        self.xvfb = None
        self.app = None
        self.app_tag = None
        self.app_out_path = None
        self.app_err_path = None
        self.win = None
        self.win_x = 0
        self.win_y = 0
        self.display_num = None
        self.display = None
        self.xauth = None
        self.ws_dir = None
        self.tool_env = None
        self.app_env = None
        self.artifacts_kept = False
        self.sandbox_kept = False
        self.failure = None
        self.evidence = {}
        self.run_info = {}
        self.fake_log = None
        self.fake_images = None
        self.workspace = None

        os.umask(0o077)
        base_tmp = "/tmp" if Path("/tmp").is_dir() and os.access("/tmp", os.W_OK) else None
        self.sandbox = Path(tempfile.mkdtemp(prefix="aero-native-ui-smoke-", dir=base_tmp)).resolve()
        os.chmod(self.sandbox, 0o700)
        for name in ("home", "config", "data/aero", "cache", "state", "tmp", "runtime", "work/Workspace", "bin"):
            (self.sandbox / name).mkdir(parents=True, exist_ok=True)
        for name in ("home", "tmp", "runtime"):
            os.chmod(self.sandbox / name, 0o700)
        if artifacts_arg is not None:
            self.artifacts = Path(artifacts_arg).expanduser().resolve()
            self.artifacts.mkdir(parents=True, exist_ok=True)
        else:
            self.artifacts = self.sandbox / "artifacts"
            self.artifacts.mkdir(mode=0o700)
        (self.artifacts / "received-images").mkdir(exist_ok=True)
        self.actions_log = self.artifacts / "actions.log"
        self.actions_log.write_text("")
        self.run_info_path = self.artifacts / "run-info.json"
        stale_failure = self.artifacts / "failure.txt"
        if stale_failure.exists():
            stale_failure.unlink()
        self.write_run_info(
            binary=str(self.binary),
            binary_sha256=sha256_file(self.binary),
            binary_bytes=self.binary.stat().st_size,
            expected_window="%dx%d" % WINDOW_SIZE,
            screen=SCREEN_SIZE,
            fake_model=FAKE_MODEL,
            opt_in_env=OPT_IN_ENV,
            started=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        )

    def write_run_info(self, **updates):
        self.run_info.update(updates)
        self.run_info_path.write_text(
            json.dumps(self.run_info, indent=2, sort_keys=True) + "\n"
        )

    def log(self, message):
        line = "%s %s" % (time.strftime("%H:%M:%S", time.gmtime()), message)
        print(line, flush=True)
        with open(self.actions_log, "a") as handle:
            handle.write(line + "\n")

    def fail(self, message):
        raise SmokeFailure(self.stage, message)

    def check(self, condition, message):
        if not condition:
            self.fail(message)

    def set_stage(self, stage):
        self.stage = stage
        self.log("[%s] %s" % (stage, "start"))

    # -- process/file helpers ------------------------------------------------

    def tail(self, path, lines=30):
        try:
            text = Path(path).read_text(errors="replace").splitlines()
        except OSError:
            return "<unreadable: %s>" % path
        return "\n".join(text[-lines:]) if text else "<empty>"

    def check_app_alive(self):
        if self.app is not None and self.app.poll() is not None:
            status = self.app.returncode
            self.fail(
                "aero exited unexpectedly with status %s\n--- app stderr ---\n%s"
                % (status, self.tail(self.app_err_path))
            )

    def wait_for(self, description, predicate, timeout, interval=0.1):
        deadline = time.monotonic() + timeout
        last = "not checked"
        while time.monotonic() < deadline:
            self.check_app_alive()
            try:
                ok, observation = predicate()
            except Exception as error:
                ok, observation = False, "error: %s" % error
            if ok:
                return observation
            last = observation
            time.sleep(interval)
        self.fail(
            "timed out after %.1fs waiting for %s; last observation: %s"
            % (timeout, description, last)
        )

    def read_json(self, path):
        return json.loads(Path(path).read_text())

    def save_snapshot(self, name, data):
        (self.artifacts / name).write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")

    # -- tool env / fake CLI / app env --------------------------------------

    def build_fixture_env(self):
        sandbox = self.sandbox
        self.workspace = sandbox / "work" / "Workspace"
        self.bin_dir = sandbox / "bin"
        self.home = sandbox / "home"
        self.xdg_config = sandbox / "config"
        self.xdg_data = sandbox / "data"
        self.xdg_cache = sandbox / "cache"
        self.xdg_state = sandbox / "state"
        self.xdg_runtime = sandbox / "runtime"
        self.tmp = sandbox / "tmp"

        # The launcher embeds this exact Python interpreter in its shebang, so
        # the app's deliberately minimal PATH needs no python3 symlink, real
        # profile, or ambient tool directory.
        self.fake_pi = install_fake_pi_launcher(self.bin_dir)
        self.unexpected_provider_log = self.sandbox / "unexpected-provider-invocations.log"
        self.unexpected_provider_log.write_text("")
        os.chmod(self.unexpected_provider_log, 0o600)
        self.dummy_opencode = install_dummy_provider_launcher(
            self.bin_dir, "opencode", self.unexpected_provider_log
        )
        self.dummy_codex = install_dummy_provider_launcher(
            self.bin_dir, "codex", self.unexpected_provider_log
        )
        for label, path in (
            ("AERO_PI_CLI", self.fake_pi),
            ("AERO_OPENCODE_CLI", self.dummy_opencode),
            ("AERO_CODEX_CLI", self.dummy_codex),
        ):
            require_private_executable(path, self.sandbox, label)
        if len({self.fake_pi, self.dummy_opencode, self.dummy_codex}) != 3:
            fail_with("provider CLI overrides are not distinct private executables")

        settings = {
            "last_workspace": str(self.workspace),
            "source": "pi",
            "model": FAKE_MODEL,
            "base_url": "http://127.0.0.1:11434/v1",
        }
        (self.xdg_data / "aero" / "settings.json").write_text(
            json.dumps(settings, indent=2) + "\n"
        )

        self.fake_log = self.artifacts / "fake-pi.jsonl"
        self.fake_log.write_text("")
        self.fake_images = self.artifacts / "received-images"

        app_env = {
            "PATH": str(self.bin_dir),
            "HOME": str(self.home),
            "USER": "test",
            "LOGNAME": "test",
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "TZ": "UTC",
            "XDG_CONFIG_HOME": str(self.xdg_config),
            "XDG_DATA_HOME": str(self.xdg_data),
            "XDG_CACHE_HOME": str(self.xdg_cache),
            "XDG_STATE_HOME": str(self.xdg_state),
            "XDG_RUNTIME_DIR": str(self.xdg_runtime),
            "TMPDIR": str(self.tmp),
            "GSETTINGS_BACKEND": "memory",
            "NO_AT_BRIDGE": "1",
            "WINIT_UNIX_BACKEND": "x11",
            "RUST_BACKTRACE": "1",
            "LIBGL_ALWAYS_SOFTWARE": "1",
            "AERO_PI_CLI": str(self.fake_pi),
            "AERO_OPENCODE_CLI": str(self.dummy_opencode),
            "AERO_CODEX_CLI": str(self.dummy_codex),
            "AERO_FAKE_PI_LOG": str(self.fake_log),
            "AERO_FAKE_PI_IMAGES": str(self.fake_images),
        }
        for key in ("AERO_PI_CLI", "AERO_OPENCODE_CLI", "AERO_CODEX_CLI"):
            if not app_env.get(key):
                fail_with("provider override missing from app env: %s" % key)
            require_private_executable(app_env[key], self.sandbox, key)
        vk_icd = os.environ.get("AERO_NATIVE_UI_VK_ICD")
        if vk_icd:
            app_env["VK_DRIVER_FILES"] = vk_icd
            app_env["VK_ICD_FILENAMES"] = vk_icd
        else:
            # Prefer Mesa's software Vulkan (lavapipe) on a headless X server
            # without embedding any machine-specific ICD path.
            app_env["VK_LOADER_DRIVERS_SELECT"] = "*lvp*"
        self.app_env = app_env

    # -- private Xvfb --------------------------------------------------------

    def tool_run(self, args, check=True, timeout=10):
        try:
            result = subprocess.run(
                args,
                env=self.tool_env,
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=timeout,
            )
        except FileNotFoundError as error:
            self.fail("required tool disappeared: %s (%s)" % (args[0], error))
        except subprocess.TimeoutExpired:
            self.fail("command timed out after %ss: %s" % (timeout, " ".join(map(str, args))))
        if check and result.returncode != 0:
            self.fail(
                "command failed (status %s): %s\n%s"
                % (result.returncode, " ".join(map(str, args)), (result.stderr or result.stdout).strip())
            )
        return result

    def xdo(self, *args, check=True, timeout=10):
        return self.tool_run(["xdotool", *map(str, args)], check=check, timeout=timeout)

    def wait_display_ready(self, proc, timeout=5.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                return False
            result = self.xdo("getmouselocation", check=False, timeout=2)
            if result.returncode == 0:
                return True
            time.sleep(0.05)
        return False

    def start_xvfb(self):
        randomizer = random.SystemRandom()
        candidates = randomizer.sample(range(200, 900), 24)
        ambient_display = os.environ.get("DISPLAY", "")
        ambient_num = None
        try:
            if ambient_display.startswith(":"):
                ambient_num = int(ambient_display[1:].split(".")[0])
        except ValueError:
            ambient_num = None
        xvfb_log = self.artifacts / "xvfb.log"
        xvfb_log.write_text("")
        xenv = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
        }
        last_error = "no display candidate tried"
        for display_num in candidates:
            if display_num == ambient_num:
                continue
            if Path("/tmp/.X%d-lock" % display_num).exists() or Path(
                "/tmp/.X11-unix/X%d" % display_num
            ).exists():
                continue
            xauth = self.sandbox / "Xauthority"
            if xauth.exists():
                xauth.unlink()
            xauth.touch(mode=0o600)
            display = ":%d" % display_num
            cookie = secrets.token_hex(16)
            self.tool_env = dict(xenv)
            self.tool_env.update({"DISPLAY": display, "XAUTHORITY": str(xauth)})
            add = self.tool_run(
                ["xauth", "-f", str(xauth), "add", display, ".", cookie],
                check=False,
                timeout=5,
            )
            if add.returncode != 0:
                last_error = "xauth add failed: %s" % (add.stderr or add.stdout).strip()
                continue
            self.display_num = display_num
            self.display = display
            self.xauth = xauth
            with open(xvfb_log, "a") as log_handle:
                log_handle.write(
                    "--- starting Xvfb %s screen %s ---\n" % (display, SCREEN_SIZE)
                )
                log_handle.flush()
                self.xvfb = subprocess.Popen(
                    [
                        "Xvfb",
                        display,
                        "-screen",
                        "0",
                        SCREEN_SIZE,
                        "-nolisten",
                        "tcp",
                        "-noreset",
                        "-auth",
                        str(xauth),
                        "-dpi",
                        "96",
                    ],
                    stdin=subprocess.DEVNULL,
                    stdout=log_handle,
                    stderr=subprocess.STDOUT,
                    env=xenv,
                    start_new_session=True,
                )
            if self.wait_display_ready(self.xvfb, timeout=5.0):
                self.log(
                    "[xvfb] private Xvfb on %s (pid %d, screen %s)"
                    % (display, self.xvfb.pid, SCREEN_SIZE)
                )
                return
            last_error = "Xvfb %s did not become ready; log:\n%s" % (
                display,
                self.tail(xvfb_log, 20),
            )
            self.stop_xvfb()
        self.fail("could not start a private Xvfb: %s" % last_error)

    def stop_xvfb(self):
        proc = self.xvfb
        self.xvfb = None
        if proc is not None and proc.poll() is None:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
        if proc is not None:
            self.sandbox_xauth_cleanup()

    def sandbox_xauth_cleanup(self):
        # Xvfb removes its own lock; only remove the authority file we own.
        if self.xauth is not None and self.xauth.exists():
            try:
                self.xauth.unlink()
            except OSError:
                pass

    # -- app lifecycle -------------------------------------------------------

    def launch_app(self, tag, settle=True):
        self.app_tag = tag
        self.app_out_path = self.artifacts / ("app-%s.out" % tag)
        self.app_err_path = self.artifacts / ("app-%s.err" % tag)
        if self.display == os.environ.get("DISPLAY"):
            self.fail("refusing to launch aero on the ambient DISPLAY %s" % self.display)
        self.app_env["DISPLAY"] = self.display
        self.app_env["XAUTHORITY"] = str(self.xauth)
        out_handle = open(self.app_out_path, "wb")
        err_handle = open(self.app_err_path, "wb")
        try:
            self.app = subprocess.Popen(
                [str(self.binary)],
                cwd=str(self.sandbox / "work"),
                env=self.app_env,
                stdin=subprocess.DEVNULL,
                stdout=out_handle,
                stderr=err_handle,
                start_new_session=True,
            )
        finally:
            out_handle.close()
            err_handle.close()
        self.log("[launch] aero pid %d (env isolated, cwd sandbox/work)" % self.app.pid)
        self.find_window(timeout=20.0)
        if settle:
            time.sleep(SETTLE_SECONDS)
            self.check_app_alive()

    def find_window(self, timeout=20.0):
        deadline = time.monotonic() + timeout
        last = "no window yet"
        while time.monotonic() < deadline:
            self.check_app_alive()
            result = self.xdo(
                "search", "--onlyvisible", "--pid", str(self.app.pid), check=False, timeout=3
            )
            ids = result.stdout.split()
            best = None
            for candidate in ids:
                geometry = self.xdo(
                    "getwindowgeometry", "--shell", candidate, check=False, timeout=3
                )
                if geometry.returncode != 0:
                    continue
                try:
                    parsed = parse_geometry(geometry.stdout)
                except ValueError:
                    continue
                area = parsed["width"] * parsed["height"]
                if area >= 400 and (best is None or area > best[0]):
                    best = (area, candidate)
            if best is not None:
                self.win = best[1]
                self.xdo("windowmove", self.win, "0", "0", check=False)
                time.sleep(0.3)
                geometry = self.xdo("getwindowgeometry", "--shell", self.win)
                parsed = parse_geometry(geometry.stdout)
                if parsed["x"] != 0 or parsed["y"] != 0:
                    self.xdo("windowmove", self.win, "0", "0", check=False)
                    time.sleep(0.2)
                    parsed = parse_geometry(
                        self.xdo("getwindowgeometry", "--shell", self.win).stdout
                    )
                self.win_x, self.win_y = parsed["x"], parsed["y"]
                self.xdo("windowfocus", self.win, check=False)
                time.sleep(0.15)
                expected_w, expected_h = WINDOW_SIZE
                if (parsed["width"], parsed["height"]) != WINDOW_SIZE:
                    self.fail(
                        "aero window is %dx%d, expected the standard %dx%d used by these coordinates"
                        % (parsed["width"], parsed["height"], expected_w, expected_h)
                    )
                self.log(
                    "[window] id=%s geometry=%dx%d%+d%+d"
                    % (self.win, parsed["width"], parsed["height"], self.win_x, self.win_y)
                )
                return
            last = "xdotool saw no viewable toplevel yet"
            time.sleep(0.1)
        self.fail(
            "timed out after %.1fs waiting for the aero window; %s\n--- app stderr ---\n%s"
            % (timeout, last, self.tail(self.app_err_path))
        )

    def wait_app_exit(self, timeout=10.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            status = self.app.poll()
            if status is not None:
                if status != 0:
                    self.fail(
                        "aero exited with status %s instead of 0\n--- app stderr ---\n%s"
                        % (status, self.tail(self.app_err_path))
                    )
                self.log("[close] aero exited cleanly with status 0")
                return
            time.sleep(0.1)
        self.fail(
            "aero did not exit within %.1fs after WM_DELETE_WINDOW\n--- app stderr ---\n%s"
            % (timeout, self.tail(self.app_err_path))
        )

    def stop_app(self):
        proc = self.app
        self.app = None
        if proc is not None and proc.poll() is None:
            try:
                os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pass

    def send_wm_delete(self, window_id):
        x11 = ctypes.CDLL("libX11.so.6")

        class XClientMessageEvent(ctypes.Structure):
            _fields_ = [
                ("type", ctypes.c_int),
                ("serial", ctypes.c_ulong),
                ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p),
                ("window", ctypes.c_ulong),
                ("message_type", ctypes.c_ulong),
                ("format", ctypes.c_int),
                ("data", ctypes.c_long * 5),
            ]

        x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        x11.XOpenDisplay.restype = ctypes.c_void_p
        x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
        x11.XInternAtom.restype = ctypes.c_ulong
        x11.XSendEvent.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.c_int,
            ctypes.c_long,
            ctypes.c_void_p,
        ]
        x11.XSendEvent.restype = ctypes.c_int
        x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        x11.XCloseDisplay.argtypes = [ctypes.c_void_p]

        old_display = os.environ.get("DISPLAY")
        old_xauth = os.environ.get("XAUTHORITY")
        os.environ["DISPLAY"] = self.display
        os.environ["XAUTHORITY"] = str(self.xauth)
        try:
            display = x11.XOpenDisplay(self.display.encode("ascii"))
            if not display:
                self.fail("XOpenDisplay(%s) failed while sending close" % self.display)
            try:
                wm_protocols = x11.XInternAtom(display, b"WM_PROTOCOLS", 0)
                wm_delete = x11.XInternAtom(display, b"WM_DELETE_WINDOW", 0)
                event = XClientMessageEvent()
                event.type = 33  # ClientMessage
                event.send_event = 1
                event.display = display
                event.window = int(window_id)
                event.message_type = wm_protocols
                event.format = 32
                event.data[0] = wm_delete
                event.data[1] = 0
                sent = x11.XSendEvent(
                    display, int(window_id), 0, 0, ctypes.byref(event)
                )
                x11.XSync(display, 0)
                if not sent:
                    self.fail("XSendEvent WM_DELETE_WINDOW failed for window %s" % window_id)
            finally:
                x11.XCloseDisplay(display)
        finally:
            if old_display is None:
                os.environ.pop("DISPLAY", None)
            else:
                os.environ["DISPLAY"] = old_display
            if old_xauth is None:
                os.environ.pop("XAUTHORITY", None)
            else:
                os.environ["XAUTHORITY"] = old_xauth
        self.log("[close] sent WM_DELETE_WINDOW to window %s" % window_id)

    # -- synthetic input -----------------------------------------------------

    def abs_xy(self, rx, ry):
        return self.win_x + rx, self.win_y + ry

    def move(self, rx, ry):
        self.xdo("mousemove", self.win_x + rx, self.win_y + ry)
        time.sleep(0.02)

    def click(self, rx, ry, settle=0.3):
        self.move(rx, ry)
        time.sleep(0.25)
        self.xdo("click", "1")
        self.log("[input] click (%d,%d)" % (rx, ry))
        time.sleep(settle)

    def tap(self, rx, ry):
        self.move(rx, ry)
        time.sleep(0.25)
        self.xdo("click", "1")
        self.log("[input] single tap (%d,%d)" % (rx, ry))

    def double_tap(self, rx, ry):
        self.move(rx, ry)
        time.sleep(0.25)
        self.xdo("click", "--repeat", "2", "--delay", "110", "1")
        self.log("[input] double tap (%d,%d)" % (rx, ry))

    def key(self, key_name, settle=0.3):
        self.xdo("key", key_name)
        self.log("[input] key %s" % key_name)
        time.sleep(settle)

    def type_text(self, text, settle=0.35):
        self.xdo("type", "--delay", "70", "--", text)
        self.log("[input] type %r" % text)
        time.sleep(settle)

    def drag(self, points, hover=0.3, hold=0.25, step=0.05, release_wait=0.25):
        x0, y0 = self.abs_xy(*points[0])
        self.xdo("mousemove", x0, y0)
        time.sleep(hover)
        self.xdo("mousedown", "1")
        time.sleep(hold)
        for rx, ry in points[1:]:
            self.xdo("mousemove", self.win_x + rx, self.win_y + ry)
            time.sleep(step)
        time.sleep(0.2)
        self.xdo("mouseup", "1")
        time.sleep(release_wait)

    def capture_rect_drag(self, x, y, width, height, steps=10):
        points = [(x, y)]
        for index in range(1, steps + 1):
            points.append((x + width * index // steps, y))
        for index in range(1, steps + 1):
            points.append((x + width, y + height * index // steps))
        self.drag(points, hover=0.3, hold=0.25, step=0.06, release_wait=0.3)
        self.log("[input] capture drag (%d,%d) %dx%d" % (x, y, width, height))

    # -- saved-state inspection ---------------------------------------------

    def find_workspace_dir(self):
        base = self.xdg_data / "aero" / "workspaces"
        if not base.is_dir():
            return None
        dirs = sorted(path for path in base.iterdir() if path.is_dir())
        if len(dirs) == 1:
            return dirs[0]
        for path in dirs:
            if (path / "canvases.json").is_file():
                return path
        return None

    def wait_workspace_ready(self, timeout=8.0):
        def probe():
            path = self.find_workspace_dir()
            if path is None:
                return False, "workspace directory not created yet"
            book_path = path / "canvases.json"
            if not book_path.is_file():
                return False, "canvases.json not created yet"
            book = self.read_json(book_path)
            canvases = book.get("canvases", [])
            if book.get("version") != 1 or len(canvases) != 1:
                return False, "unexpected canvas book: %r" % (book,)
            return True, path

        self.ws_dir = self.wait_for("initial workspace canvas book", probe, timeout)
        self.graph_path = self.ws_dir / "graph.json"
        self.canvases_path = self.ws_dir / "canvases.json"
        self.canvases_dir = self.ws_dir / "canvases"
        self.log("[ready] workspace state at %s" % self.ws_dir)

    def wait_graph(self, description, predicate, timeout=8.0):
        def probe():
            if not self.graph_path.is_file():
                return False, "graph.json does not exist yet"
            graph = self.read_json(self.graph_path)
            ok = predicate(graph)
            if ok:
                return True, graph
            return False, "nodes=%d edges=%d strokes=%d" % (
                len(graph.get("nodes", [])),
                len(graph.get("edges", [])),
                len(graph.get("strokes", [])),
            )

        return self.wait_for(description, probe, timeout)

    def validate_graph(self, graph, label):
        self.check(isinstance(graph, dict), "%s: graph is not an object" % label)
        self.check(graph.get("version") == 1, "%s: version != 1" % label)
        for key in ("nodes", "edges", "images"):
            self.check(isinstance(graph.get(key), list), "%s: %s is not a list" % (label, key))
        # Empty strokes are omitted from the on-disk graph JSON.
        strokes = graph.get("strokes", [])
        self.check(isinstance(strokes, list), "%s: strokes is not a list" % label)
        node_ids = [node.get("id") for node in graph["nodes"]]
        self.check(
            len(node_ids) == len(set(node_ids)) and all(node_ids),
            "%s: node ids missing or duplicated" % label,
        )
        for node in graph["nodes"]:
            self.check(node.get("id"), "%s: node without id" % label)
            self.check(node.get("kind") in ("function", "system", "note"), "%s: bad node kind" % label)
            self.check(isinstance(node.get("title"), str), "%s: bad node title" % label)
            self.check(isinstance(node.get("body"), str), "%s: bad node body" % label)
        node_id_set = set(node_ids)
        edge_ids = []
        for edge in graph["edges"]:
            edge_ids.append(edge.get("id"))
            self.check(
                edge.get("from") in node_id_set and edge.get("to") in node_id_set,
                "%s: edge references a missing node" % label,
            )
            self.check(edge.get("from") != edge.get("to"), "%s: self-edge" % label)
        self.check(
            len(edge_ids) == len(set(edge_ids)) and all(edge_ids),
            "%s: edge ids missing or duplicated" % label,
        )
        for index, stroke in enumerate(strokes):
            points = stroke.get("points")
            self.check(isinstance(points, list) and points, "%s: stroke %d has no points" % (label, index))
            self.check(isinstance(stroke.get("color"), int), "%s: stroke %d bad color" % (label, index))
            self.check(
                isinstance(stroke.get("width"), (int, float))
                and 1.0 <= float(stroke["width"]) <= 64.0,
                "%s: stroke %d bad width" % (label, index),
            )
            for point in points:
                self.check(
                    all(isinstance(point.get(axis), (int, float)) for axis in ("x", "y", "pressure")),
                    "%s: stroke %d has a bad point" % (label, index),
                )
                self.check(
                    0.0 <= float(point["pressure"]) <= 1.0,
                    "%s: stroke %d pressure out of range" % (label, index),
                )

    def assert_stroke_from_drag(self, graph, screen_points, label):
        """The saved stroke must come from the intended in-canvas drag.

        Checks that exactly one stroke was stored (no toolbar/rail click leaked
        ink), every pointer point was inside the scene stage and capture
        region, and the stored world-space stroke has the same bounding-box
        shape and direction as the synthetic pointer path.
        """
        strokes = graph.get("strokes", [])
        self.check(len(strokes) == 1, "%s: expected exactly 1 ink stroke, saw %d" % (label, len(strokes)))
        points = strokes[0].get("points", [])
        self.check(len(points) >= 3, "%s: stroke has too few points (%d)" % (label, len(points)))
        bx, by, bw, bh = CANVAS_BOUNDS
        cx, cy, cw, ch = CAPTURE_RECT
        for sx, sy in screen_points:
            self.check(
                bx <= sx <= bx + bw and by <= sy <= by + bh,
                "%s: pointer point (%d,%d) is outside the intended canvas bounds %r"
                % (label, sx, sy, CANVAS_BOUNDS),
            )
            self.check(
                cx <= sx <= cx + cw and cy <= sy <= cy + ch,
                "%s: pointer point (%d,%d) is outside the capture region %r"
                % (label, sx, sy, CAPTURE_RECT),
            )
        xs = [float(point["x"]) for point in points]
        ys = [float(point["y"]) for point in points]
        world_w = max(xs) - min(xs)
        world_h = max(ys) - min(ys)
        screen_w = max(x for x, _ in screen_points) - min(x for x, _ in screen_points)
        screen_h = max(y for _, y in screen_points) - min(y for _, y in screen_points)
        self.check(
            world_w > 0 and world_h > 0 and screen_w > 0 and screen_h > 0,
            "%s: degenerate stroke geometry (world %.2fx%.2f, screen %dx%d)"
            % (label, world_w, world_h, screen_w, screen_h),
        )
        world_ratio = world_w / world_h
        screen_ratio = screen_w / screen_h
        self.check(
            abs(world_ratio - screen_ratio) / screen_ratio <= 0.25,
            "%s: saved stroke aspect %.3f does not match the drawn pointer path %.3f"
            % (label, world_ratio, screen_ratio),
        )
        dx_world = xs[-1] - xs[0]
        dy_world = ys[-1] - ys[0]
        dx_screen = screen_points[-1][0] - screen_points[0][0]
        dy_screen = screen_points[-1][1] - screen_points[0][1]
        self.check(
            dx_world * dx_screen > 0 and dy_world * dy_screen > 0,
            "%s: saved stroke direction does not match the intended pointer drag"
            % label,
        )

    def read_canvases(self):
        return self.read_json(self.canvases_path)

    def wait_canvases(self, description, predicate, timeout=6.0):
        def probe():
            if not self.canvases_path.is_file():
                return False, "canvases.json missing"
            book = self.read_canvases()
            ok = predicate(book)
            if ok:
                return True, book
            return False, "canvases=%r active=%r" % (
                [c.get("name") for c in book.get("canvases", [])],
                book.get("active"),
            )

        return self.wait_for(description, probe, timeout)

    def read_pi_log(self):
        records = []
        if not self.fake_log.exists():
            return records
        for line in self.fake_log.read_text().splitlines():
            line = line.strip()
            if not line:
                continue
            records.append(json.loads(line))
        return records

    def proposal_count(self):
        return sum(1 for record in self.read_pi_log() if record.get("kind") == "proposal")

    # -- assertions ----------------------------------------------------------

    def node_titles(self, graph):
        return {node["title"]: node["kind"] for node in graph["nodes"]}

    def edge_title_pairs(self, graph):
        by_id = {node["id"]: node["title"] for node in graph["nodes"]}
        return {(by_id[edge["from"]], by_id[edge["to"]]) for edge in graph["edges"]}

    def assert_isolated_path(self, actual, expected):
        self.check(
            isinstance(actual, str) and actual != "",
            "fake Pi PATH was missing or empty: %r" % (actual,),
        )
        self.check(
            actual == expected,
            "fake Pi PATH was %r, expected isolated %r" % (actual, expected),
        )
        entries = actual.split(os.pathsep)
        self.check(
            all(entry and os.path.isabs(entry) for entry in entries),
            "fake Pi PATH contains empty or relative entries: %r" % (entries,),
        )
        normalized = [os.path.normpath(entry) for entry in entries]
        self.check(
            len(normalized) == len(set(normalized)),
            "fake Pi PATH contains duplicate entries: %r" % (entries,),
        )
        for entry in entries:
            path = Path(entry)
            self.check(
                all(part not in ("", ".", "..") for part in path.parts),
                "fake Pi PATH entry is not clean absolute: %r" % (entry,),
            )
            self.check(
                path_within(path, self.sandbox),
                "fake Pi PATH entry is outside the private sandbox: %r" % (entry,),
            )
            self.check(
                not path_within(path, self.workspace),
                "fake Pi PATH entry leaked the user workspace: %r" % (entry,),
            )
            self.check(
                entry != os.getcwd(),
                "fake Pi PATH entry leaked the caller cwd: %r" % (entry,),
            )

    def assert_no_unexpected_provider_invocations(self):
        marker = getattr(
            self, "unexpected_provider_log", self.sandbox / "unexpected-provider-invocations.log"
        )
        if not Path(marker).is_file():
            self.fail("unexpected-provider invocation marker is missing: %s" % marker)
        if Path(marker).stat().st_size != 0:
            self.fail(
                "unexpected provider invocation(s) refused by fail-closed dummy CLI: %s"
                % Path(marker).read_text(encoding="utf-8", errors="replace").strip()[:2000]
            )

    def assert_capture_payload(self, records):
        self.assert_no_unexpected_provider_invocations()
        allowed = {"version", "list_models", "proposal"}
        unexpected = [record for record in records if record.get("kind") not in allowed]
        self.check(
            not unexpected,
            "fake Pi saw unexpected invocation(s): %s"
            % "; ".join("%s %s" % (r.get("kind"), r.get("argv")) for r in unexpected),
        )
        proposals = [record for record in records if record.get("kind") == "proposal"]
        self.check(
            len(proposals) == 1,
            "expected exactly 1 capture proposal invocation, saw %d" % len(proposals),
        )
        record = proposals[0]
        argv = record.get("argv", [])
        self.log("[payload] proposal argv=%s" % " ".join(argv))
        self.check("--no-tools" in argv, "proposal invocation is missing --no-tools")
        self.check("--tools" not in argv, "proposal invocation unexpectedly passes --tools")
        self.check(
            "--no-approve" in argv and "--approve" not in argv,
            "proposal invocation must be non-approving",
        )
        if "--exclude-tools" in argv:
            index = argv.index("--exclude-tools")
            self.check(
                index + 1 < len(argv) and argv[index + 1] == "*",
                "proposal --exclude-tools must be '*'",
            )
        else:
            self.fail("proposal invocation is missing --exclude-tools '*'")
        for flag in (
            "--mode",
            "--print",
            "--no-session",
            "--offline",
            "--no-extensions",
            "--no-mcp",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--system-prompt",
            "--append-system-prompt",
        ):
            self.check(flag in argv, "proposal invocation is missing %s" % flag)
        self.check(
            argv[argv.index("--mode") + 1] == "json" if "--mode" in argv else False,
            "proposal --mode must be json",
        )
        append_index = argv.index("--append-system-prompt")
        self.check(
            append_index + 1 < len(argv) and argv[append_index + 1] == "",
            "proposal --append-system-prompt must be empty",
        )
        system_index = argv.index("--system-prompt")
        self.check(
            system_index + 1 < len(argv) and argv[system_index + 1] != "",
            "proposal --system-prompt must be set",
        )
        self.check(
            "--provider" in argv
            and argv[argv.index("--provider") + 1] == "aero-fake"
            and "--model" in argv
            and argv[argv.index("--model") + 1] == "fake-vision",
            "proposal did not target the fake vision model aero-fake/fake-vision",
        )

        prompt = record.get("prompt", "")
        self.check("Interpret the attached hand-drawn sketch" in prompt, "capture prompt instruction missing")
        self.check("Do NOT use any tools" in prompt, "capture prompt no-tools rule missing")
        for forbidden in (str(self.workspace), str(self.sandbox)):
            self.check(forbidden not in prompt, "capture prompt leaked path %s" % forbidden)
        for title in self.baseline_titles:
            if title:
                self.check(title not in prompt, "capture prompt leaked prior graph title %r" % title)

        cwd = Path(record.get("cwd", ""))
        self.check(
            not path_within(cwd, self.workspace),
            "proposal ran inside the user workspace: %s" % cwd,
        )
        try:
            common = Path(os.path.commonpath([str(cwd), str(self.tmp)]))
        except ValueError:
            common = None
        self.check(common == self.tmp, "proposal cwd is not under the isolated TMPDIR: %s" % cwd)
        self.check(record.get("cwd_entries") == [], "proposal temporary workspace was not empty: %r" % record.get("cwd_entries"))

        env = record.get("env", {})
        self.assert_isolated_path(env.get("PATH"), str(self.bin_dir))
        expected_env = {
            "HOME": str(self.home),
            "TMPDIR": str(self.tmp),
            "DISPLAY": self.display,
            "XAUTHORITY": str(self.xauth),
            "AERO_PI_CLI": str(self.fake_pi),
            "AERO_OPENCODE_CLI": str(self.dummy_opencode),
            "AERO_CODEX_CLI": str(self.dummy_codex),
            "XDG_CONFIG_HOME": str(self.xdg_config),
            "XDG_DATA_HOME": str(self.xdg_data),
            "XDG_CACHE_HOME": str(self.xdg_cache),
            "XDG_STATE_HOME": str(self.xdg_state),
            "XDG_RUNTIME_DIR": str(self.xdg_runtime),
        }
        for key, expected in expected_env.items():
            self.check(
                env.get(key) == expected,
                "fake Pi %s was %r, expected isolated %r" % (key, env.get(key), expected),
            )
        env_keys = record.get("env_keys", [])
        self.check(isinstance(env_keys, list), "fake Pi env_keys was not a list")
        for key in env_keys:
            upper = str(key).upper()
            if any(
                marker in upper
                for marker in (
                    "API_KEY",
                    "TOKEN",
                    "SECRET",
                    "PASSWORD",
                    "CREDENTIAL",
                    "ACCESS_KEY",
                    "PRIVATE_KEY",
                )
            ):
                self.fail("fake Pi saw credential-like environment variable %s" % key)
        forbidden_keys = {
            "CODEX_HOME",
            "PI_CODING_AGENT_DIR",
            "AERO_WHISPER_MODEL",
            "AERO_WHISPER_CLI",
            "DBUS_SESSION_BUS_ADDRESS",
            "WAYLAND_DISPLAY",
            "SSH_AUTH_SOCK",
        }
        leaked = sorted(forbidden_keys.intersection(env_keys))
        self.check(not leaked, "fake Pi inherited forbidden environment variables: %s" % leaked)

        attachments = record.get("attachments", [])
        self.check(len(attachments) == 1, "expected exactly 1 captured PNG attachment, saw %d" % len(attachments))
        attachment = attachments[0]
        source = Path(attachment.get("path") or "")
        self.check(
            path_within(source, self.tmp) and not path_within(source, self.workspace),
            "attachment source is not under the isolated TMPDIR: %s" % source,
        )
        saved = Path(attachment.get("saved") or "")
        self.check(
            saved.is_file() and path_within(saved, self.fake_images),
            "saved attachment missing outside received-images: %s" % saved,
        )
        received = sorted(path for path in self.fake_images.iterdir() if path.is_file())
        self.check(
            len(received) == 1 and received[0].resolve() == saved.resolve(),
            "expected exactly 1 model-visible attachment file, saw %r"
            % ([str(path) for path in received],),
        )
        data = saved.read_bytes()
        self.check(len(data) == attachment.get("bytes"), "attachment byte count mismatch")
        digest = hashlib.sha256(data).hexdigest()
        self.check(digest == attachment.get("sha256"), "attachment sha256 mismatch")
        self.check(data.startswith(b"\x89PNG\r\n\x1a\n"), "attachment is not a PNG")
        self.check(len(data) > 24 and data[12:16] == b"IHDR", "PNG has no IHDR header")
        width = int.from_bytes(data[16:20], "big")
        height = int.from_bytes(data[20:24], "big")
        region_w, region_h = CAPTURE_RECT[2], CAPTURE_RECT[3]
        self.check(
            width >= region_w and height >= region_h,
            "captured PNG %dx%d is smaller than the dragged region %dx%d"
            % (width, height, region_w, region_h),
        )
        self.check(
            width <= 2400 and height <= 2400 and width * height <= 4_000_000,
            "captured PNG %dx%d exceeds the 2400 px and 4 megapixel bounds" % (width, height),
        )
        self.check(
            width < WINDOW_SIZE[0] and height < WINDOW_SIZE[1],
            "captured PNG %dx%d looks like the whole window instead of the dragged crop"
            % (width, height),
        )
        expected_ratio = region_w / region_h
        self.check(
            abs(width / height - expected_ratio) / expected_ratio <= 0.03,
            "captured PNG aspect %dx%d does not match the dragged region %dx%d"
            % (width, height, region_w, region_h),
        )
        scale_x = width / region_w
        scale_y = height / region_h
        self.check(
            abs(scale_x - scale_y) / max(scale_x, scale_y) <= 0.03,
            "captured PNG %dx%d is not a uniform crop of the dragged %dx%d region"
            % (width, height, region_w, region_h),
        )
        self.evidence["capture_png"] = {
            "saved": str(saved),
            "width": width,
            "height": height,
            "bytes": len(data),
            "sha256": digest,
            "drag_region": {"x": CAPTURE_RECT[0], "y": CAPTURE_RECT[1], "width": region_w, "height": region_h},
            "scale_x": round(scale_x, 4),
            "scale_y": round(scale_y, 4),
        }
        self.log(
            "[payload] 1 PNG %dx%d %d bytes sha256=%s; prompt=%d chars; cwd empty temp dir"
            % (width, height, len(data), digest[:16], len(prompt))
        )

    # -- the regression flow -------------------------------------------------

    def run(self):
        self.set_stage("setup")
        self.build_fixture_env()
        self.start_xvfb()
        self.launch_app("initial", settle=False)
        self.wait_workspace_ready()
        time.sleep(0.8)
        self.check_app_alive()

        # Stage 1: draw one stroke and wait for autosave.
        self.set_stage("draw")
        self.click(*COORD["draw_tool"], settle=0.6)
        self.drag(INK_STROKE, hover=0.3, hold=0.25, step=0.06, release_wait=0.3)
        self.move(760, 740)
        baseline = self.wait_graph(
            "autosave of one drawn ink stroke",
            lambda graph: len(graph.get("strokes", [])) == 1,
            timeout=8.0,
        )
        self.validate_graph(baseline, "graph-after-draw")
        self.assert_stroke_from_drag(baseline, INK_STROKE, "graph-after-draw")
        self.save_snapshot("graph-after-draw.json", baseline)
        baseline_nodes = len(baseline["nodes"])
        baseline_edges = len(baseline["edges"])
        self.baseline_titles = [node["title"] for node in baseline["nodes"]]
        baseline_node_ids = {node["id"] for node in baseline["nodes"]}
        baseline_edge_ids = {edge["id"] for edge in baseline["edges"]}
        baseline_stroke = baseline["strokes"][0]
        self.check(baseline_stroke["points"], "drawn stroke has no points")
        self.log(
            "[draw] autosaved graph: %d nodes, %d edges, %d stroke (%d points), stroke confined to intended canvas/region"
            % (baseline_nodes, baseline_edges, len(baseline["strokes"]), len(baseline_stroke["points"]))
        )

        # Stage 2: Capture tool drag arms a precise marquee without creating ink.
        self.set_stage("capture-marquee")
        self.click(*COORD["capture_tool"], settle=0.7)
        self.capture_rect_drag(*CAPTURE_RECT)
        self.move(760, 740)
        time.sleep(1.0)
        after_marquee = self.read_json(self.graph_path)
        self.check(
            after_marquee == baseline,
            "capture tool drag changed saved graph/ink (expected no new stroke)",
        )
        self.check(self.proposal_count() == 0, "arming the marquee unexpectedly invoked Pi")

        # Single tap inside the marquee must not send and must not alter the graph.
        self.set_stage("single-tap")
        self.tap(*SINGLE_TAP)
        time.sleep(1.0)  # longer than the 450 ms double-tap window
        self.check_app_alive()
        self.check(
            self.proposal_count() == 0,
            "single tap inside marquee triggered a Pi proposal request",
        )
        self.check(
            self.read_json(self.graph_path) == baseline,
            "single tap inside marquee modified the saved graph",
        )
        self.log("[single-tap] no request, no graph change")

        # Double tap inside the marquee opens the captured-region selection page
        # and sends exactly one tool-free PNG request (auto-send once the crop
        # is rendered for a ready vision model). Nothing is appended until the
        # explicit Append action on that page.
        self.set_stage("double-tap")
        self.double_tap(*DOUBLE_TAP)
        self.wait_for(
            "fake Pi capture proposal invocation",
            lambda: (
                self.proposal_count() >= 1,
                "proposal invocations=%d" % self.proposal_count(),
            ),
            timeout=12.0,
        )
        self.wait_for(
            "fake Pi to receive the single model-visible crop attachment",
            lambda: (
                len(list(self.fake_images.glob("attachment-*.png"))) == 1,
                "received attachments=%d"
                % len(list(self.fake_images.glob("attachment-*.png"))),
            ),
            timeout=6.0,
        )
        time.sleep(0.8)  # allow the selection page to parse and display the reply
        records = self.read_pi_log()
        self.assert_capture_payload(records)
        self.check(
            self.read_json(self.graph_path) == baseline,
            "previewing the proposal modified the saved graph before Append",
        )
        self.check(self.proposal_count() == 1, "double tap produced more than one proposal")
        self.save_snapshot("fake-pi-summary.json", {"invocations": records})

        # Stage 3: Append -> persisted graph; Undo -> exact baseline; Redo -> persisted proposal.
        self.set_stage("append-undo-redo")
        self.click(*COORD["append_proposal"], settle=0.4)
        appended = self.wait_graph(
            "Append to save 4 proposed nodes and 3 wires",
            lambda graph: len(graph.get("nodes", [])) == baseline_nodes + 4
            and len(graph.get("edges", [])) == baseline_edges + 3,
            timeout=8.0,
        )
        self.validate_graph(appended, "graph-after-append")
        self.check(len(appended["strokes"]) == 1, "Append changed the ink stroke count")
        self.check(appended["strokes"][0] == baseline_stroke, "Append changed the existing ink stroke")
        appended_titles = self.node_titles(appended)
        for title, kind in PROPOSAL_TITLES.items():
            self.check(appended_titles.get(title) == kind, "appended graph missing %s node %r" % (kind, title))
        for title in self.baseline_titles:
            self.check(title in appended_titles, "Append dropped baseline node %r" % title)
        self.check(
            baseline_node_ids.issubset({node["id"] for node in appended["nodes"]}),
            "Append rewrote baseline node ids",
        )
        self.check(
            baseline_edge_ids.issubset({edge["id"] for edge in appended["edges"]}),
            "Append rewrote baseline edge ids",
        )
        appended_pairs = self.edge_title_pairs(appended)
        self.check(
            PROPOSAL_EDGES.issubset(appended_pairs),
            "appended graph missing proposed wires: %r" % (PROPOSAL_EDGES - appended_pairs),
        )
        self.save_snapshot("graph-after-append.json", appended)
        self.log(
            "[append] saved graph: %d nodes, %d edges, 1 stroke"
            % (len(appended["nodes"]), len(appended["edges"]))
        )

        self.click(*COORD["undo"], settle=0.4)
        undone = self.wait_graph(
            "Undo to restore the pre-Append graph",
            lambda graph: len(graph.get("nodes", [])) == baseline_nodes
            and len(graph.get("edges", [])) == baseline_edges,
            timeout=8.0,
        )
        self.validate_graph(undone, "graph-after-undo")
        self.check(undone == baseline, "Undo did not restore the exact baseline graph")
        self.save_snapshot("graph-after-undo.json", undone)
        self.log("[undo] exact baseline graph restored")

        self.click(*COORD["redo"], settle=0.4)
        redone = self.wait_graph(
            "Redo to restore the appended graph",
            lambda graph: len(graph.get("nodes", [])) == baseline_nodes + 4
            and len(graph.get("edges", [])) == baseline_edges + 3,
            timeout=8.0,
        )
        self.validate_graph(redone, "graph-after-redo")
        self.check(redone == appended, "Redo did not restore the exact appended graph")
        self.save_snapshot("graph-after-redo.json", redone)
        self.log("[redo] exact appended graph restored")

        # Stage 4: create a second named canvas, switch between canvases, and close.
        self.set_stage("canvases")
        book = self.read_canvases()
        first_id = book["active"]
        first_name = book["canvases"][0]["name"]

        # The rail Add key opens a real modal dialog; Esc must dismiss it
        # without creating a canvas, changing the book, or leaving a stale
        # modal blocking the next dialog.
        self.click(*COORD["rail_add_canvas"], settle=0.6)
        self.key("Escape", settle=0.4)
        time.sleep(0.3)
        cancelled_book = self.read_canvases()
        self.check(
            len(cancelled_book.get("canvases", [])) == 1
            and cancelled_book.get("active") == first_id,
            "cancelling the New canvas dialog changed the canvas book: %r"
            % (cancelled_book,),
        )
        self.check(
            self.read_json(self.graph_path) == appended,
            "cancelling the New canvas dialog changed the saved graph",
        )
        self.log("[canvases] New canvas dialog Esc cancel kept the book unchanged")

        self.click(*COORD["rail_add_canvas"], settle=0.8)
        self.type_text("Second canvas", settle=0.4)
        self.key("Return", settle=0.5)
        book = self.wait_canvases(
            "new canvas 'Second canvas' to be created and selected",
            lambda book: len(book.get("canvases", [])) == 2
            and book["canvases"][-1].get("name") == "Second canvas"
            and book.get("active") == book["canvases"][-1].get("id"),
            timeout=6.0,
        )
        second_id = book["active"]
        self.check(second_id != first_id, "new canvas reused the first canvas id")
        self.save_snapshot("canvases-created.json", book)
        second_graph_path = self.canvases_dir / ("%s.json" % second_id)
        self.wait_for(
            "blank graph file for the new canvas",
            lambda: (second_graph_path.is_file(), "missing %s" % second_graph_path),
            timeout=4.0,
        )
        second_graph = self.read_json(second_graph_path)
        self.validate_graph(second_graph, "second-canvas-blank")
        self.check(
            (
                len(second_graph.get("nodes", [])),
                len(second_graph.get("edges", [])),
                len(second_graph.get("strokes", [])),
            ) == (0, 0, 0),
            "new canvas did not start as a blank graph",
        )
        self.save_snapshot("second-canvas-blank.json", second_graph)
        self.check(
            self.read_json(self.graph_path) == appended,
            "creating the second canvas altered the first canvas graph",
        )
        self.log("[canvases] created %r (%s); first canvas saved graph preserved" % ("Second canvas", second_id))

        self.click(*COORD["rail_canvas_first"], settle=0.3)
        book = self.wait_canvases(
            "switch back to first canvas",
            lambda book: book.get("active") == first_id,
            timeout=5.0,
        )
        self.save_snapshot("canvases-first-active.json", book)
        self.check(
            self.read_json(self.graph_path) == appended,
            "switching to the first canvas did not preserve its saved graph",
        )

        self.click(*COORD["rail_canvas_second"], settle=0.3)
        book = self.wait_canvases(
            "switch to second canvas",
            lambda book: book.get("active") == second_id,
            timeout=5.0,
        )
        self.save_snapshot("canvases-final.json", book)
        if second_graph_path.exists():
            self.check(
                self.read_json(second_graph_path) == second_graph,
                "second blank canvas graph changed during switching",
            )
        self.check(
            self.read_json(self.graph_path) == appended,
            "first canvas graph changed while switching canvases",
        )
        self.log("[canvases] switched first <-> second (%r active)" % first_name)

        self.set_stage("clean-exit")
        self.send_wm_delete(self.win)
        self.wait_app_exit(timeout=10.0)
        final_book = self.read_json(self.canvases_path)
        self.check(final_book.get("active") == second_id, "active second canvas was not persisted on exit")
        self.check(self.read_json(self.graph_path) == appended, "saved first canvas graph changed on exit")
        self.check(
            self.read_json(second_graph_path) == second_graph,
            "saved second canvas graph changed on exit",
        )
        self.save_snapshot("canvases-after-exit.json", final_book)

        # Stage 5: reopen the same private profile; restored active canvas and saved graph survive.
        self.set_stage("reopen")
        self.launch_app("reopen", settle=True)
        reopened_book = self.read_json(self.canvases_path)
        self.check(
            reopened_book.get("active") == second_id,
            "reopening did not restore the persisted active second canvas",
        )
        self.click(*COORD["rail_canvas_first"], settle=0.3)
        reopened_book = self.wait_canvases(
            "switch to first canvas after reopen",
            lambda book: book.get("active") == first_id,
            timeout=6.0,
        )
        self.save_snapshot("canvases-after-reopen.json", reopened_book)
        self.check(
            self.read_json(self.graph_path) == appended,
            "reopened first canvas graph does not match the persisted appended graph",
        )
        self.check(
            second_graph_path.is_file() and self.read_json(second_graph_path) == second_graph,
            "reopened second canvas graph changed",
        )
        self.log("[reopen] restored active second canvas and persisted first graph")

        self.send_wm_delete(self.win)
        self.wait_app_exit(timeout=10.0)
        self.check(
            self.read_json(self.canvases_path).get("active") == first_id,
            "final active first canvas was not persisted on clean exit",
        )
        self.final_book = self.read_json(self.canvases_path)
        self.final_graph = self.read_json(self.graph_path)
        final_records = self.read_pi_log()
        self.check(
            self.proposal_count() == 1,
            "expected exactly 1 proposal across the whole run, saw %d" % self.proposal_count(),
        )
        self.check(
            all(record.get("kind") in ("version", "list_models", "proposal") for record in final_records),
            "unexpected fake Pi invocation remained in the log: %r"
            % [record.get("kind") for record in final_records],
        )
        self.assert_no_unexpected_provider_invocations()

        self.set_stage("summary")
        self.evidence.update(
            {
                "baseline_graph": {
                    "nodes": baseline_nodes,
                    "edges": baseline_edges,
                    "strokes": 1,
                },
                "appended_graph": {
                    "nodes": len(appended["nodes"]),
                    "edges": len(appended["edges"]),
                    "strokes": 1,
                    "proposal_titles": sorted(PROPOSAL_TITLES),
                },
                "canvases": [
                    {"id": c["id"], "name": c["name"]} for c in self.final_book["canvases"]
                ],
                "final_active_canvas": self.final_book["active"],
                "proposal_invocations": 1,
                "clean_exit_statuses": [0, 0],
                "artifacts": str(self.artifacts),
            }
        )
        self.write_run_info(
            finished=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            result="pass",
            evidence=self.evidence,
        )
        self.save_snapshot("evidence.json", self.evidence)
        self.success = True
        self.log("[pass] combined native UI smoke regression passed")

    # -- failure/cleanup reporting ------------------------------------------

    def report_failure(self, failure):
        self.failure = failure
        self.sandbox_kept = True
        self.artifacts_kept = True
        details = [
            "FAIL [%s] %s" % (failure.stage, failure.message),
            "artifacts: %s" % self.artifacts,
            "sandbox: %s" % self.sandbox,
            "actions log: %s" % self.actions_log,
        ]
        if self.fake_log is not None and self.fake_log.exists():
            kinds = []
            try:
                for record in self.read_pi_log():
                    kinds.append(record.get("kind"))
            except Exception as error:
                kinds = ["<unreadable fake log: %s>" % error]
            details.append("fake Pi invocations: %s" % (kinds or "<none>"))
        marker = getattr(self, "unexpected_provider_log", None)
        if marker is not None and Path(marker).exists() and Path(marker).stat().st_size:
            details.append(
                "unexpected provider invocations:\n%s" % self.tail(marker, 10)
            )
        if self.app_err_path is not None and Path(self.app_err_path).exists():
            details.append("app stderr (last 20 lines):\n%s" % self.tail(self.app_err_path, 20))
        if self.xvfb is not None:
            details.append("xvfb log: %s" % (self.artifacts / "xvfb.log"))
        for attr, name in (("graph_path", "failure-graph.json"), ("canvases_path", "failure-canvases.json")):
            path = getattr(self, attr, None)
            if path is not None and Path(path).is_file():
                try:
                    shutil.copyfile(path, self.artifacts / name)
                    details.append("snapshot: %s" % (self.artifacts / name))
                except OSError as error:
                    details.append("snapshot %s failed: %s" % (name, error))
        report = "\n".join(details) + "\n"
        (self.artifacts / "failure.txt").write_text(report)
        self.write_run_info(
            finished=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            result="fail",
            failed_stage=failure.stage,
            failure_message=failure.message,
            artifacts=str(self.artifacts),
            sandbox=str(self.sandbox),
        )
        sys.stderr.write("\n" + report)

    def cleanup(self):
        self.stop_app()
        self.stop_xvfb()
        self.sandbox_xauth_cleanup()
        if self.failure is not None:
            return
        if self.success:
            if self.artifacts_external:
                self.artifacts_kept = True
            elif self.keep:
                self.artifacts_kept = True
            if self.keep:
                self.sandbox_kept = True
            else:
                shutil.rmtree(self.sandbox, ignore_errors=True)
                self.sandbox_kept = False


def build_parser():
    parser = argparse.ArgumentParser(
        description=(
            "Opt-in native Linux GPUI smoke regression: drives an unmodified real "
            "aero binary on a private Xvfb with a fake AERO_PI_CLI fixture."
        ),
        epilog=(
            "Opt-in: set %s=1 to run. Coordinate constants target the standard "
            "1320x860 window. Requires Xvfb, xauth, xdotool, and libX11 on PATH/system."
            % OPT_IN_ENV
        ),
    )
    parser.add_argument(
        "--binary",
        default=os.environ.get("AERO_NATIVE_UI_BIN")
        or str(REPO_ROOT / "target" / "debug" / "aero"),
        help="path to the unmodified built/installed aero binary "
        "(default: <repo>/target/debug/aero; or AERO_NATIVE_UI_BIN)",
    )
    parser.add_argument(
        "--artifacts",
        default=None,
        help="keep artifacts (logs, snapshots, captured PNG) in this directory",
    )
    parser.add_argument(
        "--keep",
        action="store_true",
        help="keep the temporary sandbox/profile/workspace on success",
    )
    return parser


def main():
    parser = build_parser()
    args = parser.parse_args()
    if os.environ.get(OPT_IN_ENV) != "1":
        sys.stderr.write(
            "This is an opt-in native GUI smoke regression: it launches the real aero binary on a\n"
            "private Xvfb with synthetic input and an absolute fake AERO_PI_CLI fixture.\n"
            "Re-run with %s=1, for example:\n"
            "  %s=1 python3 tests/native_ui/run_smoke.py --binary target/debug/aero\n"
            "See tests/native_ui/README.md for requirements and options.\n"
            % (OPT_IN_ENV, OPT_IN_ENV)
        )
        return 2
    binary = require_preflight(args.binary)
    info_sha = sha256_file(binary)
    runner = None
    try:
        runner = SmokeRunner(binary, args.artifacts, args.keep)
        print(
            "native-ui-smoke: binary %s (sha256 %s)"
            % (binary, info_sha[:16]),
            flush=True,
        )
        runner.run()
    except SmokeFailure as failure:
        if runner is None:
            fail_with(failure.message)
        runner.report_failure(failure)
        return 1
    except KeyboardInterrupt:
        if runner is not None:
            runner.report_failure(SmokeFailure(runner.stage, "interrupted by user"))
        return 130
    except Exception as error:
        if runner is None:
            raise
        failure = SmokeFailure(
            runner.stage, "unexpected error: %s\n%s" % (error, traceback.format_exc())
        )
        runner.report_failure(failure)
        return 1
    finally:
        if runner is not None:
            runner.cleanup()
            if runner.success:
                print("PASS: combined native UI smoke regression")
                if runner.artifacts_kept:
                    print("artifacts: %s" % runner.artifacts)
                else:
                    print(
                        "artifacts: removed on success (pass --keep or --artifacts DIR to retain)"
                    )
                if runner.sandbox_kept:
                    print("sandbox: %s" % runner.sandbox)
    return 0


if __name__ == "__main__":
    sys.exit(main())
