# Native Linux GPUI smoke regression (opt-in)

A focused end-to-end smoke test that drives an **unmodified, real `aero` binary**
through its installed Linux GPUI UI on a private Xvfb display. It checks saved
graphs, rail/canvas persistence and the captured PNG payload, not screenshots.
Coordinates target the Graphite Desk shell: 48 px app header, 30 px status
strip, graph document bar, 184 px canvas rail, 40 px editor toolbar, 248 px
docked inspector and the bottom-right selection action bar.

It is intentionally opt-in and lives outside `cargo test`. It needs a graphical
X server and synthetic input, so it only runs when `AERO_NATIVE_UI_SMOKE=1` is set.

## What it covers

On a standard **1320x860** window only.

1. **Draw.** Clicks the toolbar Draw mode, draws one ink stroke with pointer
   events inside the scene stage and waits for autosave. Asserts exactly one
   stroke, no stray toolbar/rail ink, and that the saved stroke's shape,
   direction and bounds match the intended in-canvas drag enclosed by the
   later capture region.
2. **Capture marquee.** Clicks Capture in the Draw-mode inspector palette and
   drags a precise region. Asserts no ink was added and no model was called.
3. **Single tap vs double tap.** One tap inside the marquee sends nothing and
   leaves the graph unchanged. A double tap opens the captured-region
   selection page and, for the ready vision model, automatically sends exactly
   **one** proposal. The selection page shows the submitted crop and proposed
   nodes/wires but does not mutate the graph until Append.
4. **Payload boundary.** Fake `AERO_PI_CLI` asserts the proposal used
   `--offline --no-session --no-tools --exclude-tools * --no-approve` with an
   empty appended system prompt, targeted the fake vision model, ran in an
   empty temporary cwd under the isolated `TMPDIR`, and received isolated
   `HOME`, `XDG_*`, `PATH`, `DISPLAY` and `XAUTHORITY`. It also asserts no
   credential-like or live-provider environment variables, exactly one valid
   model-visible PNG attachment under the isolated temporary directory, saved
   byte-for-byte by the fake CLI inside the artifacts directory, matching the
   dragged region's aspect and uniform scale within the 2400 px and 4
   megapixel bounds (and not the whole window), and no workspace path or prior
   node titles in the prompt.
5. **Append, Undo and Redo.** Clicks Append on the selection page; the saved
   graph gains the four proposed nodes and three wires while preserving the
   drawn stroke and baseline ids. Undo restores the exact baseline graph. Redo
   restores the exact appended graph. Exactly one proposal invocation exists
   across the whole run.
6. **Canvases and persistence.** Opens the rail's New canvas dialog via Add,
   cancels once with Esc (book and graph unchanged, no stale modal), then
   creates a second named canvas with a blank graph, switches between both
   canvases via the rail tabs, closes via `WM_DELETE_WINDOW` with exit 0,
   reopens the same private profile, verifies the persisted active canvas and
   saved graphs and that no stale selection re-fires, then switches back and
   closes cleanly again.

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
private Xvfb with its own display number and Xauthority, and absolute private
overrides for all three provider CLIs: `AERO_PI_CLI` points to the scripted
`fake_pi.py` launcher, while `AERO_OPENCODE_CLI` and `AERO_CODEX_CLI` point to
distinct fail-closed dummy launchers that write a private invocation marker and
exit nonzero. The smoke test asserts that marker stays empty (no OpenCode or
Codex invocation, including status/model discovery), because the app resolves
an unset override via fallback directories outside `PATH`. The app's entire
inherited `PATH` is the private fixture `bin` directory; every launcher embeds
an absolute Python shebang, so no ambient tool or profile directory is added.
It never uses the network, your real profiles, real Pi/OpenCode/Codex CLIs,
microphone, devices or credentials.

`test_smoke_assertions.py` runs the smoke assertions against synthetic capture
records and mutates isolated fields to verify unsafe `PATH`, environment,
provider-key, missing/cross-wired provider overrides, unexpected dummy-provider
markers, tool-flag, crop-geometry/attachment states fail without launching the
app.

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
sandbox and artifacts, writes `failure.txt`, snapshots the current
`failure-graph.json` / `failure-canvases.json` when present, and prints the
failed stage, last observations, fake-Pi invocation kinds, artifact paths and
app stderr. On success the temporary sandbox is removed unless `--keep` is
set. Artifacts are retained only when `--artifacts DIR` or `--keep` is used.
`run-info.json` records the driven binary's SHA-256 and byte count; for QA,
freeze a copy of the built binary before driving it and pass that path to
`--binary`.

The fixture is `fake_pi.py`, a scripted Pi JSONL stand-in with no network.
Inspect `fake-pi.jsonl` and `graph-after-*.json` in the artifacts directory for
the exact payload and persisted state from a run.
