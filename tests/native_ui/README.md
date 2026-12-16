# Native Linux GPUI smoke regression (opt-in)

A focused end-to-end smoke test that drives an **unmodified, real `aero` binary**
through its installed Linux GPUI UI on a private Xvfb display. It checks saved
graphs and the captured PNG payload, not screenshots.

It is intentionally opt-in and lives outside `cargo test`. It needs a graphical
X server and synthetic input, so it only runs when `AERO_NATIVE_UI_SMOKE=1` is set.

## What it covers

On a standard **1320x860** window only.

1. **Draw.** Enters Draw mode, draws one ink stroke and waits for autosave.
2. **Capture marquee.** Selects Capture and drags a precise region. Asserts no
   ink was added and no model was called.
3. **Single tap vs double tap.** One tap inside the marquee sends nothing and
   leaves the graph unchanged. A double tap sends exactly **one** proposal.
4. **Payload boundary.** Fake `AERO_PI_CLI` asserts the proposal used
   `--offline --no-session --no-tools --exclude-tools * --no-approve` with an
   empty appended system prompt, targeted the fake vision model, ran in an
   empty temporary cwd under the isolated `TMPDIR`, and received isolated
   `HOME`, `XDG_*`, `PATH`, `DISPLAY` and `XAUTHORITY`. It also asserts no
   credential-like or live-provider environment variables, exactly one valid
   PNG under the isolated temporary directory matching the dragged aspect
   within the 2400 px and 4 megapixel bounds, and no workspace path or prior
   node titles in the prompt.
5. **Append, Undo and Redo.** Append saves the four proposed nodes and three
   wires while preserving the drawn stroke. Undo restores the exact baseline
   graph. Redo restores the exact appended graph.
6. **Canvases and persistence.** Creates a second named canvas with a blank
   graph, switches between both canvases, closes via `WM_DELETE_WINDOW` with
   exit 0, reopens the same private profile, verifies the persisted active
   canvas and saved graphs, then closes cleanly again.

It does not cover other window sizes, overview zoom capture, model picking,
Dictate, canvas rename or duplicate or delete dialogs, rejection states, real
pen input, real microphones or a real provider.

## Requirements

- Linux X11 support with `Xvfb`, `xauth`, `xdotool` and `libX11.so.6`. Missing
  commands or libX11 fail before launch with a clear message.
- Mesa **lavapipe** software Vulkan for headless rendering. If needed, set
  `AERO_NATIVE_UI_VK_ICD` to the absolute path of an existing
  `lvp_icd.x86_64.json`. A missing or rejected ICD fails at app startup.
- Python 3.7 or newer, standard library only.
- A built or installed `aero` binary. The default is `<repo>/target/debug/aero`.

The test creates a fresh private sandbox with empty `HOME`, `XDG_*` and `TMPDIR`,
an empty temporary workspace, seed-only settings selecting the fake Pi model, a
private Xvfb with its own display number and Xauthority, and fake `pi`, `opencode`
and `codex` CLI overrides. The app's entire inherited `PATH` is the private
fixture `bin` directory; the fake Pi launcher embeds an absolute Python shebang,
so no ambient tool or profile directory is added. It never uses the network,
your real profiles, real Pi/OpenCode/Codex CLIs, microphone, devices or
credentials.

`test_smoke_assertions.py` runs the smoke assertions against synthetic capture
records and mutates isolated fields to verify unsafe `PATH`, environment,
provider-key, tool-flag and attachment states fail without launching the app.

## Usage

From the repository root:

```sh
cargo build --locked
AERO_NATIVE_UI_SMOKE=1 python3 tests/native_ui/run_smoke.py \
  --binary target/debug/aero
```

You can pass an installed binary with `--binary` instead. On NixOS, if `xdotool`
is not on your PATH, run it inside a shell that provides it:

```sh
nix-shell -p xdotool --run \
  'AERO_NATIVE_UI_SMOKE=1 python3 tests/native_ui/run_smoke.py \
     --binary target/debug/aero --artifacts /tmp/aero-native-ui-smoke-artifacts'
```

Options:

- `--binary PATH` points to the unmodified aero binary to drive.
  `AERO_NATIVE_UI_BIN` also works.
- `--artifacts DIR` writes and retains logs, graph snapshots, the fake-Pi log
  and the received PNG in `DIR` on success too.
- `--keep` keeps the temporary sandbox, profile and workspace on success.
- `-h`, `--help` prints usage without opting in.

## Failure handling

Every wait is bounded. On failure the script stops the app and Xvfb, keeps the
sandbox and artifacts, writes `failure.txt`, and prints the failed stage, last
observations, fake-Pi invocation kinds, artifact paths and app stderr. On
success the temporary sandbox is removed unless `--keep` is set. Artifacts are
retained only when `--artifacts DIR` or `--keep` is used.

The fixture is `fake_pi.py`, a scripted Pi JSONL stand-in with no network.
Inspect `fake-pi.jsonl` and `graph-after-*.json` in the artifacts directory for
the exact payload and persisted state from a run.
