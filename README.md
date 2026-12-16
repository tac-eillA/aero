# aero

![aero Graph tab with the Linkboard starter graph](docs/screens/graph.png)

aero is a native Rust desktop agent and visual graph studio for Linux, macOS and Windows. You choose a folder, shape a graph of Functions, Systems and Notes, and compile it into one reviewable brief. Runs route through agent CLIs you already have installed and configured.

aero has no account or sign-in of its own. Graph editing, sketching, image attachments, local drafts, autosave and export work before any model is chosen. Local Whisper dictation and Local via Pi against a loopback server need no account or cloud service.

## Documentation

- [SETUP.md](SETUP.md) covers native prerequisites, Nix, runtime notes, agent CLI setup and offline speech.
- [packaging/README.md](packaging/README.md) covers desktop assets, Linux install layout, macOS `.app`, Windows portable packages, script variables and optional speech bundling.
- [docs/design.html](docs/design.html) and [docs/design.pdf](docs/design.pdf) are the offline visual handbook.
- [docs/verification.md](docs/verification.md) is the acceptance matrix, focused test commands, opt-in tests and native-only checklist.
- [docs/security-performance.md](docs/security-performance.md) covers security boundaries, resource limits, measured evidence caveats and reproduction notes.
- [docs/rustsec-audit.md](docs/rustsec-audit.md) records the pinned dependency advisory baseline, reviewed unmaintained warnings and remediation tracking.
- [tests/native_ui/README.md](tests/native_ui/README.md) covers the opt-in Linux Xvfb window smoke, its prerequisites, options and tested scope.

## Quick start

Build requirements and native packages are in [SETUP.md](SETUP.md). Nix is optional on every platform.

**Linux and NixOS.** On NixOS or any host with Nix, run the following from the repository root.

```sh
nix-shell --run 'cargo run --locked'
```

Build once and launch the debug binary with these commands.

```sh
nix-shell --run 'cargo build --locked'
./target/debug/aero
```

On other Linux distributions install the packages listed in [SETUP.md](SETUP.md), then build and run natively.

```sh
cargo run --locked
```

For user-local desktop integration build the release binary and install it for the current user.

```sh
cargo build --release --locked
scripts/install-desktop.sh
```

Inside Nix use `nix-shell --run 'cargo build --release --locked'` before `scripts/install-desktop.sh`. The installer places `aero` in `~/.local/bin` plus the launcher and icons under `~/.local/share`, without `sudo`. Keep `~/.local/bin` on `PATH`. Remove those files with `scripts/uninstall-desktop.sh`. Wayland or X11, Vulkan, fonts, the desktop portal and microphone backends are runtime requirements covered in [SETUP.md](SETUP.md#runtime-on-linux-wayland-or-x11).

**macOS.** Full Xcode is required because GPUI compiles Metal shaders during the build. Standalone Command Line Tools are not enough.

```sh
cargo run --locked
```

Build and launch the app bundle with these commands.

```sh
cargo build --release --locked
scripts/package-macos.sh
open dist/aero.app
```

`scripts/package-macos.sh` creates `dist/aero.app` with an icon, microphone usage description, hardened runtime, audio-input entitlement and ad hoc signature. It bundles `whisper-cli` and its non-system dylibs into `Contents/Helpers` when available, and can bundle the pinned Whisper model with `AERO_BUNDLE_MODEL`. A downloaded ad hoc signed bundle is not notarized and may need Finder right-click **Open** on first launch. Variables and layouts are in [packaging/README.md](packaging/README.md).

**Windows.** Use PowerShell on x86_64 with the MSVC Rust toolchain, Visual Studio 2022 Build Tools with the C++ workload and Windows 11 SDK, CMake, and NASM or `AWS_LC_SYS_PREBUILT_NASM=1`. Release builds compile GPUI shaders with the SDK `fxc.exe` and accept `GPUI_FXC_PATH` when it is not on `PATH`.

```powershell
cargo run --locked
```

Build and package the portable folder and zip from PowerShell.

```powershell
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1
dist\aero-0.1.0-windows-x64\aero.exe
```

The script writes `dist\aero-0.1.0-windows-x64\` and its `.zip`, and bundles `whisper-cli.exe` with DLLs into `whisper\` when available. `-WhisperCli`, `-WhisperLibDir` and `-WhisperModel` control bundling. The package is unsigned, so SmartScreen may warn. Details are in [packaging/README.md](packaging/README.md).

**Agent CLIs.** aero does not bundle agent CLIs. It finds `pi`, `opencode` and `codex` on the `PATH` inherited by the GUI process or in known user install locations. Absolute overrides `AERO_PI_CLI`, `AERO_OPENCODE_CLI` and `AERO_CODEX_CLI` are also supported. Apps launched from Finder or a desktop launcher may not inherit your shell `PATH`, so launch aero from a terminal or make the CLIs visible to the GUI session.

- **Pi.** Install Node.js and npm, then run `npm install -g @earendil-works/pi-coding-agent`. Confirm `pi --version` works and configure Pi providers and credentials in Pi as usual.
- **OpenCode.** Install the official `opencode` CLI v2.5.0, sign in with `opencode auth login` or configure providers, and confirm `opencode --version` works. aero accepts only the exact v2.5.0 contract and rejects other, missing or malformed versions before discovery, preflight or a run. Discovery runs `opencode models --standalone` in a temporary working directory outside the project, so project config and plugins are not evaluated, but it still uses trusted global OpenCode config, auth and global plugins.
- **Codex.** Install the official Codex CLI, run `codex login` with your ChatGPT subscription, and confirm `codex login status` reports `Logged in using ChatGPT`.

Setup detail and environment variables are in [SETUP.md](SETUP.md#agent-cli-prerequisites-pi-opencode-codex) and [SETUP.md](SETUP.md#offline-local-speech).

## Defaults, model routes and provider boundaries

On first launch aero runs `pi --list-models` in the background. When Pi returns configured models, aero selects `Pi default` for text runs and saves the choice. If Pi is unavailable or returns no models, the status shows `NO MODEL` and any model-backed action asks you to choose a route. Graph editing, drawing, attachments, autosave and export still work without a model. `Dictate` opens the model picker first when no model is selected.

Click the model chip to open **Choose a model**. Discovery only lists models and sends no chat request or inference. `Apply` commits the selection, and `Cancel` keeps the current model. If discovery fails or returns nothing, type a custom model ID. Four sources appear in a fixed order.

- **Local via Pi.** Requires the `pi` CLI and an OpenAI-compatible server such as Ollama, LM Studio or llama.cpp. `Base URL · include /v1` defaults to `http://127.0.0.1:11434/v1`. Enter the API base rather than `/models` or `/chat/completions`, and do not embed credentials, queries or fragments. `Key env name` is optional and takes the NAME of an exported variable such as `LOCAL_API_KEY`, never the key value. A newly entered name is accepted only when that variable is defined and non-empty in aero's environment. Leave it blank for a server without authentication. A previously saved ordinary name (for example `OPENAI_API_KEY`) is preserved even when the variable is not set at a later launch. Secret-shaped names — common prefixed tokens, long 32/40/64-character hex-like tokens, and convincingly token-like base64 strings — are rejected by the shared validator even if equal to a previously stored value. Such legacy values are never accepted, persisted or echoed. Press `Refresh` or enter a custom model ID, then `Apply`. Runs use a session-only `aero-local` provider and isolated Pi agent directory, so your Pi configuration is not edited. aero stores the base URL and env variable name, never the key value. Token-like values, undefined new names and validation errors never echo the submitted text. Local discovery requests time out after 10 seconds. Image-capability and run-time local probes time out after 3 seconds. Local HTTP work is bounded to four concurrent live probe workers. A probe blocked in DNS or connect keeps its worker permit until its deadline, so repeated cancelled probes cannot accumulate backend threads.
- **Configured Pi models.** Lists the models already configured in Pi from `pi --list-models`, including hosted Loom local models and other Pi providers. Picker rows show `provider/model` only. Nothing needs to be re-entered. `Pi default` uses Pi's configured default for text runs. aero does not read, copy or emit Pi credential values, auth files or literal API keys. Discovery and normal runs are delegated to the installed Pi CLI. Only when verifying a loopback image-capability upgrade for a configured Pi model, aero parses Pi's `models.json` provider and model metadata (including `baseUrl`, `api`, `compat`, context and token limits, reasoning/name and whether `apiKey` is a single `$NAME` reference) to probe the loopback endpoint's live `/models` response for image input. It writes only non-secret provider and model metadata plus that `$NAME` reference (or a dummy local key) into a session-only `models.json`. It never copies literal keys, credential headers or `!command` values, and does not expose those values in errors. Use a concrete model rather than `Pi default` when images are involved. Check the images column in `pi --list-models` to confirm vision support, because the picker does not show `images=yes`.
- **OpenCode.** Uses your installed, signed-in OpenCode CLI and its configured providers. aero requires and is verified against exactly OpenCode v2.5.0. `Refresh` lists models from `opencode models --standalone`, including `opencode-go/*` models for OpenCode GO, built-in `opencode/*` models and custom providers as `provider/model` with an optional `#variant`. Custom IDs use the same shape. OpenCode caps each attached image at 10 MiB.
- **ChatGPT via Codex.** Uses the official `codex` CLI with an existing ChatGPT subscription login only. `codex login status` must report `Logged in using ChatGPT` as its sole status line. API-key, token, mixed or unverifiable logins are rejected before discovery or a run, and aero never falls back to API-key authentication. API-key, token, organization, project and endpoint override environment variables are stripped from every Codex invocation. `CODEX_HOME` is resolved once to an absolute path (a relative value is resolved from aero's working directory) and that same path is used for the child CLI, the cached model fallback and proposal preflight. For a proposal run the global-instructions guard and the child share that single resolution. The `models_cache.json` fallback is read-only and only accepts a regular file of at most 2 MiB opened without following symlinks or reparse points. Symlinks, FIFOs, other non-regular files and oversized files are ignored, with cancellation and a 2 second timeout. `Default` lets Codex choose the account default, and the remaining entries come from the Codex model catalog.

**Image-capable models.** Any run with images needs a concrete vision-capable model. This includes node attachments, the compiled canvas drawing and a captured region. aero refuses `Pi default` for image runs and captures because it cannot verify image support, and Pi can silently omit images for text-only models. For Configured Pi, use a model declared as accepting image input (`pi --list-models` shows an images column, and local models can add `"image"` to their input list in `models.json`). Local via Pi rejects a model whose `/models` entry reports text-only input. OpenCode and Codex do not verify vision capability, so choose a model you know accepts images. Attachments are PNG, JPEG or WebP up to 20 MiB and 40 megapixels each, with a plain display file name of at most 255 bytes. They are stored in the graph with their original bytes. One build accepts up to 16 attachments and 64 MiB total, including the canvas drawing rendered as `drawing.png` last.

**Provider boundaries.** aero sends nothing until you explicitly send, authorize or double-tap a capture. Once a route runs, the prompt, attachments and metadata go to the selected provider under that provider's own logging and retention rules. Route-specific limits remain.

- **Pi.** Runs use `--no-session`. Minimal proposal prompts still receive Pi's model identity and the empty temporary working-directory path, and Pi still reads configured provider auth and model metadata. For a verified loopback image-capability upgrade on a Configured Pi model, aero also reads `models.json` provider and model metadata and a `$NAME` key reference as described above. It does not copy credential values into session configs or expose them in errors.
- **OpenCode.** Requires exactly OpenCode v2.5.0. Before discovery, Ask, Build, proposal or the Ask permission preflight, aero runs `opencode --version` with a 30 second timeout in fresh private temporary working and config directories. That isolates global config, disables project and Claude config loading, and applies protective policies with default tool deny plus plugin, skill, MCP, web search and permission-save denies. Only a three-part numeric version equal to `2.5.0` is accepted, with an optional `opencode` prefix and optional leading `v`, after stripping ANSI and trimming whitespace. Other, missing or malformed versions fail closed before dispatch. Model discovery runs `opencode models --standalone` from a temporary working directory outside the project, so project config and plugins are not evaluated, but it still uses trusted global OpenCode config, auth and global plugins. Ask and Build runs merge global, project and inline OpenCode configuration. OpenCode persists session history in its own local database. Ask defines `aero-ask` with an explicit default-deny permission policy. OpenCode evaluates rules last-match-wins, so the agent starts with `*:* deny` after top-level user/project/inline rules and then allows only `read`, `glob`, `grep` and `list` (where OpenCode supports it). Writing, editing, shell, MCP, automation, session/worktree, plugin, custom and all other tools stay denied. `.env` and `.env.*` reads through the `read` tool are denied while `.env.example` stays readable unless explicitly denied. The `.env` rules block only the `read` tool, so `glob` and `grep` remain available as read-only workspace search and can still match environment files and return their contents. Before launching Ask's preflight or run (after the isolated version probe), aero inspects system, global, explicit `OPENCODE_CONFIG` and project/ancestor `opencode.json`/`opencode.jsonc` config documents (including `experimental.policies`) for any `plugin.use` allow (or `integration.use` `plugin:` allow), because OpenCode v2.5.0 orders those policy sources ahead of aero's inline `plugin.use * deny`. If a global, project, system or explicit config grants plugin use, or a config cannot be safely verified (symlink, non-regular or oversized file, invalid JSON/JSONC or malformed policy shape), Ask refuses before launching its preflight or run. Only config documents are inspected; auth/data files are not read and config values are not copied or exposed. Then Ask runs `opencode debug agents --standalone` with the same merged configuration and the same protective policies, including `plugin.use` deny, so no OpenCode plugin runs during the probe. It captures user, project and inline non-allow rules, checks the expected v2.5.0 permission shape, replays those rules after its read-only allows with `ask` treated as `deny` because Ask never prompts, and fails closed if the installed CLI's effective permission shape cannot be verified. Top-level Ask policies also deny MCP, skills, plugins, web search, permission saving and all tools by default before allowing the read-only four. Broader wildcard grants therefore cannot re-enable denied or unexpected tools. Ask never passes `--auto`. Build runs only after the user authorizes each Build message, graph build or pinned Build action; it then uses custom `aero-build` with `--auto`, preserves explicit user or project denials, and runs the shell with user privileges outside an OS sandbox. Proposal runs exclude project and global configuration and disable project and Claude instructions, so providers defined only in global or project configuration are unavailable and marker plugins are not evaluated even when external `plugin.use` allow policies exist. The isolated version probe uses fresh private config/profile directories and does not evaluate marker plugins either. Proposal runs still append model metadata, today's date and a working-directory and platform block, and may use OpenCode's normal data directory for authentication and its session database. Routine tests use fake CLIs. An opt-in isolated real-CLI loopback regression for v2.5.0 is listed in [docs/verification.md](docs/verification.md).
- **Codex.** `CODEX_HOME` must remain for normal ChatGPT sign-in and managed or system configuration, and is passed to the CLI as a resolved absolute path. Codex's built-in base and model instructions remain. For Dictate Generate and captured-image proposals, aero checks file metadata only for `$CODEX_HOME/AGENTS.md` and `AGENTS.override.md` and refuses before launch if either global instruction file exists or cannot be checked. Proposals also fail closed if no Codex home can be determined. The Codex CLI has no supported per-run flag to suppress those global instructions while preserving your ChatGPT sign-in, and aero will not read, edit, copy or delete them. Choose `Local via Pi`, `Configured Pi models` or `OpenCode` for that proposal. No deletion is required for ordinary use, and Codex Ask and Build are unaffected. Routine Codex tests use a fake CLI only, and real Codex login acceptance is manual.
- **Hosted models.** Provider logging, retention and training policies are outside aero's control. Use Local via Pi with a loopback server when prompts and images must stay on your machine.

**Diagnostics and redaction.** aero redacts known credential values (values of sensitive environment variables, the selected local API key value, sensitive command-line flag values) and recognizable credential shapes — Authorization/API-key/Cookie headers, inline credential JSON fields, Bearer/Basic tokens, sensitive query parameters and URL passwords — from its own error, status and tool-detail events, captured stderr snippets and local model HTTP error snippets. Assistant response text (`Event::Text`) is passed through unchanged and is not redacted, so model output can contain anything the provider or model emits and can quote values it was sent. Do not rely on aero to redact secrets the model itself prints. Redaction is best-effort and shape or name based. It cannot recognize arbitrary or unknown secret values, credentials under non-credential-looking names or headers, values split across lines, fields or chunks, encoded or obfuscated forms, or values supplied in prompts, which are sent to the provider as entered.

## Ask, Build and permissions

`CHAT` has two modes under `NEXT MESSAGE`. `ASK read-only` sends directly without a confirmation dialog. `BUILD workspace` opens **Authorize workspace build** before every message, showing the workspace, model, access text, tool capability note and the exact message. `Cancel` keeps the draft and sends nothing.

`Build graph ▸` (`Ctrl/Cmd+B`) compiles the graph and always opens **Authorize graph build** before sending. Authorizing creates a new `Graph build · <title>` chat with Build access and no previous chat history, and leaves the composer in Ask for follow-up questions. Pinned Build actions require fresh authorization on every run.

While a reply runs, mode, chat, workspace and model are locked. `■ Stop` cancels the active run, terminates its child process tree and keeps partial output in the transcript. The tree is the run's process group on macOS and other Unix systems, the process group plus verified descendant tracking on Linux, and a kill-on-close Windows Job Object assigned before the child runs. On macOS and other Unix systems, descendants that detach into a new process group or session can escape process-group cleanup; Linux tracks verified descendants while the leader lives, bounded to 4,096. Native macOS and Windows process cleanup on real hardware is not covered by the Linux routine suite. The UI unlocks after cancellation. Stop cannot undo edits or shell commands that already completed.

| Route | Ask | Build | Permission boundary |
| --- | --- | --- | --- |
| Pi and Local via Pi | Pi tools `read`, `grep`, `find`, `ls` only | Pi tools `read`, `bash`, `edit`, `write`, `grep`, `find`, `ls` with approve | Commands run with your user privileges in the workspace directory, not an OS sandbox, with no per-tool approval |
| OpenCode | Custom `aero-ask` agent uses default-deny permissions allowing only `read`, `glob`, `grep` and `list`, denies `.env`/`.env.*` reads, preserves explicit user/project/inline denials including `.env.example`, refuses explicit global/project/system `plugin.use` allows before preflight/run, and fails closed if CLI policy preflight cannot verify the expected v2.5.0 shape | After per-message, graph or pin authorization, custom `aero-build` agent runs with auto-approve | Build shell runs with user privileges, not an OS sandbox. Explicit user or project denials remain effective. Ask's read-only allows are followed by replayed user/project/inline denials and never a wildcard allow. Ask's `.env` rules block only the `read` tool, so `glob` and `grep` can still match environment files and return their contents. Model discovery runs outside the project in a temporary working directory with trusted global config and plugins |
| ChatGPT via Codex | Read-only sandbox | `workspace-write` sandbox | Never pauses for approval and can still run commands and change files inside the trusted workspace |

Type in the composer with `Enter` for a new line and `Ctrl/Cmd+Enter` or `Send ▸` to send. `+ New` and `Ctrl/Cmd+N` start a separate chat with its own transcript. `Ctrl/Cmd+1` opens `GRAPH` and `Ctrl/Cmd+2` opens `CHAT`. `Ctrl/Cmd+O` opens a graph file from the Graph tab, and `Ctrl/Cmd+S` saves a copy with Save As.

## Linkboard walkthrough

Linkboard is the sample small, dependency-free Rust URL shortener used in the screenshots and handbook. The built-in starter graph already contains the first pieces.

1. **Open a trusted workspace.** Click the workspace chip and choose `Choose folder…`, or pick a recent folder. Use a folder you trust agents to read and edit. Until a workspace is selected, edits stay in a private local draft. aero remembers the last workspace and active canvas. On `Canvas 1` the starter graph has System **Project guardrails**, Functions **Slug generation** and **Link registry**, an unwired Note **Checks before you finish**, wires from guardrails to both Functions and from Slug generation to Link registry, and a starter build instruction.
2. **Pick a route and apply.** Use `Local via Pi` with a running compatible server, `Configured Pi models`, `OpenCode` or `ChatGPT via Codex`. Choose a concrete vision-capable model for any image or sketch work.
3. **Shape the graph.** Select a node to edit its Title and Description live in the inspector. Add nodes with `+ Function`, `+ System` and `+ Note`. To add a wire, click the output jack on the right of the prerequisite and then the input jack on the left of the dependent. Self-wires, duplicates and cycles are rejected. Select a wire and use `Disconnect wire` or Delete to cut it, which leaves both nodes and their images. Drag nodes to rearrange, drag empty canvas to pan, use the wheel to zoom, and use `Fit`, `Undo` and `Redo` as needed. Select a node and use `+ Attach image…` under Images to add a PNG, JPEG or WebP up to 20 MiB and 40 megapixels. An unwired Note still joins the compiled brief.
4. **Add an input example and a sketch.** Select `Slug generation` and append `Use {{base_url}} as the sample host.` to its Description. Add Function `Search links` with body `Filter saved links by slug. Do not add storage.` and wire **Link registry** to it. Leave the unwired Note in place. Press `B` or `Draw` to add ink, which joins the brief as `drawing.png`, then press `V` or `Done` to leave Draw mode.
5. **Review and authorize the build.** Press `Build graph ▸` (`Ctrl/Cmd+B`). Every node needs a single-line title and non-empty body, and the graph needs at least one Function. **Authorize graph build** opens with `NOT SENT YET` and shows the trusted workspace path, model, scope and node and wire counts, image rows mapped to nodes or marked `Canvas drawing · N strokes`, a source-specific `TOOL CAPABILITY` note, optional `ADDITIONAL INSTRUCTIONS`, and `PROMPT PREVIEW — EXACTLY AS SENT` with `COPY PROMPT`. `Cancel` sends nothing. `Authorize & build ▸` starts one Build run in a new `Graph build · <title>` chat with workspace memory, the compiled brief and any extra instructions, and no prior chat history.
6. **Follow up and pin.** In `CHAT`, ask read-only follow-ups in Ask or switch to Build for workspace edits. Back on `GRAPH`, press `+ Add` in the rail to create a second canvas such as `Scratch`. On `Canvas 1` use `+ Pin`, choose `One Function` and `Link registry`, name it `Register link`, choose Ask and press Enter. Switch to `Scratch` and press `▸` on `Register link`. Because `Slug generation` is an incoming prerequisite with `{{base_url}}`, the panel asks for `base_url` and previews the exact prompt before the read-only run.

## Named canvases, scope and pinned actions

Each workspace owns ordered named canvases and workspace-wide pinned actions. All of it lives in aero's private app-data folder, never in the project folder. The Graph tab rail shows `CANVASES` and `ACTIONS`.

- **Named canvas tabs.** `+ Add` creates a canvas, with `Canvas 1` as the first default. `Rename`, `Duplicate` and `Delete` manage the active canvas. Duplicate copies the whole graph including image bytes and ink into an independent canvas. Pinned actions are not copied. Delete asks for confirmation, removes pins saved on that canvas and refuses to delete the last remaining canvas. The active tab is marked `Active`. Switching canvases flushes the previous autosave first. aero reopens the last workspace on the same active canvas, and a legacy `graph.json` becomes the first canvas in place.
- **Scope.** Function nodes are required work, System nodes are standing guidance, and Notes add context or checks. Wires set prerequisite order. A saved pin targets either `Whole canvas` or `One Function`. `One Function` includes that Function plus every node that reaches it through incoming wires, so all transitive prerequisites are included in dependency order. It excludes downstream nodes, unrelated nodes and their images, the graph build instruction and the canvas drawing. `Whole canvas` includes every node, the graph build instruction when present, and any drawing as `drawing.png` last.
- **Create a pin.** Press `+ Pin` in `ACTIONS`, choose `Whole canvas` or `One Function` and the target Function, type an `Action name`, and choose `Ask (default)` or `Build`. Ask is read-only. Build warns that the action may create, edit and delete files and run tools, and still requires authorization for each run. Enter pins the action and Esc cancels. A pin stores only the source canvas id, an optional Function node id, the name and the access mode, never copied graph data or code.
- **Run from any canvas.** Every pinned action stays visible in `ACTIONS` whichever canvas is active, with its source canvas name and an `ASK` or `BUILD` chip. Clicking or pen-tapping `▸` resolves the pin against the live source canvas graph after flushing pending edits, not the canvas on screen. Editing the source canvas changes the next run. Running opens a dedicated `Action · <name>` or `Action build · <name>` chat with no prior chat history and workspace memory included once. Only the action summary and literal workflow placeholders are saved in that chat's transcript and follow-up history, never the substituted input values. The model's reply may still quote your inputs or other content it sees. aero cannot censor arbitrary model output. If the target Function no longer exists, the row shows `Function missing` and does not run. Deleting the source canvas removes its pins.
- **Inputs with `{{name}}`.** Write `{{name}}` in node titles or descriptions, and in the graph build instruction for a whole-canvas pin, to create a fill-in value. Names use ASCII letters, digits and underscores. Image tokens such as `{{image:1}}` are reserved and stay untouched. For example, with `Use {{base_url}} as the sample host.` in `Slug generation`, pin `Link registry` as `Register link`. Each run asks for `base_url`, rejects blank values and inserts the value literally once without recursive expansion. Input values are sent for that one live run only and are not persisted in the panel, pin, conversation transcript or follow-up history. A model reply may still quote them. If the placeholder-only persisted action entry still exceeds a fresh chat storage budget, aero refuses the run before creating a chat, keeps the draft and inputs and does not echo input values.
- **Ask and Build pins.** An Ask pin with inputs opens a panel headed `RUN SAVED FUNCTION` or `RUN SAVED WORKFLOW` with the source canvas, scope, `INPUTS`, included images, tool permissions and `EXACT PROMPT PREVIEW — AS SENT`, then runs with `Run Ask (read-only) ▸`. An Ask pin with no inputs runs directly from `▸` with no panel. A Build pin always opens the panel and runs only with `Authorize & run Build ▸`, even when it has no inputs. Editing an input invalidates the preview and any prior authorization until preparation finishes. The panel is not persisted, and Cancel or Esc sends nothing. Its transcript note states that input values are not saved and that a model reply may still quote them because aero cannot censor arbitrary model output.

## Chat, memory and isolated proposals

Each chat keeps its own transcript. A normal chat prompt contains workspace memory, compacted recent entries from that chat only (at most the newest 12 entries, 6,000 characters total and 2,000 per entry) and the new message in full. `Edit memory…` in the Chat sidebar edits notes for the current workspace only. Memory is stored privately, never written into workspace files, and is added to future chats, graph builds and pinned action runs in that workspace. It is not shared with other workspaces. Workspace memory is capped at 1 MiB. If a memory save fails, aero keeps that workspace's unsaved draft in memory for the running process. The draft survives closing the memory dialog, other modals, a blocked close and switching workspaces; `Edit memory…` restores the latest text for that workspace, and a successful save or `Discard draft` clears it. A crash, restart or forced quit loses unsaved memory drafts.

Each chat file is capped at 64 MiB of serialized JSON and 65,552 entries. A live reply that reaches the available budget stops early, keeps the partial reply and appends a clear marker: `Stopped early: this chat reached its storage limit, so the rest of the reply was not received. The partial reply above was preserved and will be saved.` An oversized send is refused before sending and preserves the composer draft. When a completed turn no longer fits the active chat, aero writes it atomically to a fresh `(continued)` chat in the same workspace and leaves the earlier chat untouched. The continuation starts with the triggering turn, and prior history stays untouched in the old chat. If the turn is too large even for a fresh chat, adjacent same-kind entries are coalesced without dropping text. If it still cannot fit, nothing is written to existing chats, a complete recovery copy is saved under `recovered-turns/` in private app data, and the unsaved tail is cleared so retry is not blocked.

| Flow | What is sent | History and memory | Effect |
| --- | --- | --- | --- |
| Normal chat Ask or Build | Workspace memory, recent entries from that chat, new message | No other chats | Answer, or workspace edits after Build authorization |
| Graph build | Workspace memory, compiled brief, optional additional instructions, scoped images and drawing | No prior chat history, new dedicated chat | Workspace edits after authorization |
| Pinned action | Workspace memory, compiled Function or whole-canvas workflow, scoped images | No prior chat history, dedicated action chat | Read-only answer, or workspace edits after per-run authorization |
| Dictate Generate | Trimmed reviewed transcript only | Isolated tool-free run in an empty temporary workspace, no audio, graph, chat, memory or project files | Preview, applied only when you press Apply |
| Captured region | One tight crop PNG only, plus optional follow-up text | Isolated tool-free Ask run in an empty temporary workspace, no graph, chat, memory, project files or prior response | Proposal, appended only when you choose Append |

Dictate Generate and captured-region interpretation use a dedicated proposal path. Every adapter disables tools structurally and rejects any reported tool execution. The reply is validated against a strict graph JSON schema and shown for review. Nothing is written to the workspace and no build starts. Route-specific proposal limits are under Provider boundaries above. Normal chat differs by using workspace tools, memory and recent chat history, while graph builds and pinned actions include workspace memory but never inherit other chat history.

## Drawing, pen pressure and captured regions

### Pen, pressure and eraser

Press `B` or `Draw` to enter Draw mode and `V` or `Done` to return to Select. The inspector offers `Pen`, `Eraser` and `Capture` (also `B`, `E` and `R`). Pen colours are Aqua, Lime, Violet, White and Amber. Widths are Fine, Medium and Broad, at 2, 4 and 8 graph units, with Aqua Medium as the default.

Real pen pressure varies stroke width from 25 percent of the selected width at zero force to the full width at full pressure, both on the canvas and in compiled `drawing.png`. Native pen pressure is read from Wayland tablet-v2, X11/XWayland XInput2, macOS tablet events and Windows Ink. Mouse and trackpad input has no pressure sample, so strokes keep the selected constant width and never reuse stale pressure.

Eraser modes are `Whole stroke`, where touching a stroke removes it entirely, and `Cut segment`, where the eraser trims or splits only the ink under its footprint. The eraser footprint stays a 16 screen-pixel radius at every zoom. Right-drag in Draw mode and a tablet eraser tip use the selected mode. Each erase gesture is one Undo step and `Clear ink` is one undoable action. `Ctrl/Cmd+Z` undoes, and `Ctrl/Cmd+Shift+Z` or `Ctrl+Y` redoes.

### Draw a rectangle and double-tap

With `Pen` in Draw mode, draw a closed box around content. aero recognizes a closed, near-axis-aligned rectangle with sides of at least 24 screen pixels and skew within about 12 degrees, with tolerance for pen jitter. A recognized box arms a transient marquee with `Double-tap inside to send`, `Keep as ink` and `Cancel`. Circles, triangles, open shapes, scribbles and tiny boxes stay ordinary ink with no bar. `Keep as ink` keeps the box as regular ink.

`R` or `Capture` enters a precise region drag. Drag a rectangle to see a live preview and draw no ink. Tiny drags are ignored. Release arms the marquee without `Keep as ink`. Esc cancels a drag or marquee, and a drawn box stays as ink. Pressing outside dismisses the marquee and clears any pending first tap without adding ink.

Hovering and single taps never send. Only two short taps inside the marquee, completed 30 to 450 ms apart and within 24 screen pixels of each other, capture once. Slow, held, dragged, far-apart or outside taps never pair, and a third or duplicate event does not fire again.

### Crop, interpretation and append

A successful double tap renders and sends one PNG named `captured-region.png` to the selected vision-capable model. With no selected model the panel shows `NO MODEL` with `Choose model…`. With `Pi default` it shows `VISION MODEL NEEDED` with `Choose vision model…`. Neither sends anything, and the pending crop stays available. Choose a model and the render and request resume.

The submitted crop is the exact highlighted region rendered from graph content, not a desktop screenshot. It is an opaque PNG at 2 pixels per graph unit, capped at 2,400 pixels per side and 4 megapixels, clipped tightly to the region. It includes live node text, wires, embedded images and ink, with no marquee, cursor, inspector or outside content, so overview zoom still produces a crisp crop. When capture fires, the recognized box stroke is removed from saved ink and other strokes remain.

The `Send captured region to model` panel shows `SUBMITTED CROP`, `PNG · … · tight crop, no marquee` and `ONE CROP PNG · ASK · NO TOOLS`. The request carries that one image, a neutral instruction to interpret the drawing as a workflow using only the steps, decisions, constraints, notes and prerequisite order actually drawn, read-only Ask access, no tools and an empty temporary workspace. It contains no prior graph, chat, memory, marquee, project folder paths or previous response. Optional follow-up instructions resend the same crop only.

Statuses include `PROPOSAL READY` with proposed node and wire counts, `SCHEMA FALLBACK` for plain-text or non-schema replies shown as text with nothing applied, `MODEL ERROR`, `RENDER FAILED` with Retry, and `STOPPED`. `Append N nodes to graph` merges only the proposed nodes and wires into the existing graph as one undoable edit, preserves existing nodes, images, ink and build instruction, and starts no build. Graph `Undo` restores the previous graph. If the graph changed while the panel was open, Append is refused and the graph is kept. Retry or Resend reruns the same crop, and Stop keeps partial output.

## Dictate and local Whisper

Open `Dictate` from the Graph toolbar. It works on the current graph, including a pre-workspace local draft, and needs a selected model, so with no model selected aero opens the model picker first. The panel has capture controls, an always-editable transcript and a preview column.

### Capture and audio confidentiality

- `Start mic` is explicit and no recorder opens before you press it. While recording, the panel shows `LISTENING` and a live `INPUT LEVEL` meter. `Stop & transcribe` ends the take, and `Cancel` discards it and deletes the temporary WAV. Capture auto-stops at 3 minutes, and silent or very short takes are rejected with a specific message.
- macOS captures through CoreAudio with the first-use microphone prompt. Windows captures through WASAPI and needs desktop-app microphone access enabled in Settings. Linux uses the first available command on `PATH` among `pw-record`, `parec` and `arecord`. Details are in [SETUP.md](SETUP.md#offline-local-speech).
- `Import WAV…` accepts canonical 16 kHz mono 16-bit PCM WAV only. Convert other files with `ffmpeg -i input -ar 16000 -ac 1 -c:a pcm_s16le output.wav`. Typing or pasting works without a microphone or speech engine.
- Recording and transcription stay on this machine. Audio lives in a private temporary WAV and is deleted on cancel, close or after transcription. Nothing in the speech path uploads audio. Only when you press `Generate graph` does aero send the reviewed transcript to the selected model, so a hosted model receives the transcript under that provider's policies. With Local via Pi the transcript also stays local.

### Local Whisper and model download

`ON-DEVICE · READY` appears when `whisper-cli` and a model are available. aero looks for `whisper-cli` through `AERO_WHISPER_CLI`, packaged locations beside the binary, the Nix build path and `PATH`. The pinned model is Whisper large-v3-turbo Q5_0, 574,041,195 bytes (shown as 574 MB), checked by size and SHA-256. If the engine is present but the model is missing, press `Download model · 574 MB` to fetch it over HTTPS into aero's app-data `models/` folder. The download starts only on that click, is cancellable, verifies exact size and SHA-256 before moving the file into place, and never overwrites a damaged existing file. To repair a damaged file, delete it and press `Recheck`, or set `AERO_WHISPER_MODEL` to a local GGML or GGUF model. The Linux desktop installer does not copy `whisper-cli` or the model, so provide them through `PATH`, `AERO_WHISPER_CLI` or the app-data models folder. The macOS and Windows packagers can bundle the CLI and optionally the pinned model without downloading, as described in [packaging/README.md](packaging/README.md).

### Review, generate, apply and undo

After transcription, correct words and line breaks in the always-editable transcript, or type your own. Press `Generate graph · <model>`. Only the trimmed, reviewed transcript is sent, verbatim in a single JSON-framed string, in a read-only, structurally tool-free proposal run with an empty temporary workspace and no audio, graph, chat, memory, project files or prior response.

Editing the transcript while generation runs cancels immediately so stale results cannot apply. Editing after a preview appears marks it `STALE — REGENERATE` and disables Apply until you regenerate. Nothing changes in your graph before Apply. The preview lists every proposed node's kind, title and body plus proposed connections.

`Append` is the default. It keeps the current graph and adds the proposed nodes and wires, preserving existing nodes, images, ink and build instruction. `Replace` discards the current graph and keeps only the preview's nodes and connections, shows a warning and changes the button to `Replace graph`. Both apply as one undoable edit, so graph `Undo` restores the previous graph. Failures or malformed replies apply nothing and offer `Retry generation`. `Stop generating` keeps the transcript. If the graph changed while Dictate was open, Apply is refused and the graph is kept. Esc cancels active work. With unsaved transcript, audio or preview content, a first Esc arms a discard prompt and a second Esc within 3 seconds closes without applying.

## Autosave, export and private data

aero stores settings, recent workspaces, workspace memory, canvas metadata and graph files, chat transcripts, the local graph draft and the Whisper model in a private app-data folder. The locations are `~/.local/share/aero` or `$XDG_DATA_HOME/aero` on Linux, `~/Library/Application Support/aero` on macOS and `%LOCALAPPDATA%\aero` on Windows. These files are never written into the selected workspace folder. Only authorized Build runs change workspace files, and Pi and OpenCode Build shells can reach beyond that folder. Settings and workspace memory are each capped at 1 MiB. Canvas metadata is capped at 2 MiB with at most 1,024 canvases and 4,096 pinned actions per workspace, and canvas and action names are limited to 80 characters.

Graph edits autosave after a 650 ms debounce into the active canvas file. Switching canvases or workspaces and closing the window flush pending saves. Before a workspace is chosen, edits stay in `draft-graph.json`. A local draft carries into a workspace only when that workspace is untouched (one legacy canvas with no saved graph, pins, memory or conversations) and only while the locked draft bytes still match the copy aero loaded. A newer draft from another window is preserved. `Save As` exports a standalone JSON copy with embedded images and ink to an external path you choose. It does not replace the workspace autosave slot or the local draft file, so reopen the copy to work from it. If the graph, canvas or workspace changes while the Save As dialog is open, the saved copy belongs to the earlier snapshot and the banner says it does not cover the latest edits. `Open` loads a graph JSON file into the active workspace canvas and autosaves it there. `New` replaces the active workspace graph with an empty graph. Both New and Open ask for confirmation before overwriting the autosave slot.

Writes use a unique private temporary file, flush, sync and atomic replacement. If another aero window or process changed or deleted the active canvas or local draft since this document loaded, aero keeps local edits in memory, does not overwrite the winning file and reports a save conflict with the chip `Save conflict — local edits kept · use Save As`. Save As rejects any path inside aero's managed app-data folder except the exact current autosave or local draft slot when the dialog opened under fresh matching authority; aliases, other managed paths and missing managed paths are rejected rather than overwritten or created. Aiming Save As at the exact managed slot under stale authority still checks the same revision and ownership rules and reports the conflict. Use an external destination for a rescue copy. A failed autosave shows `Autosave failed — click to retry`. Closing with unsaved changes that cannot be saved keeps the window open and offers `Save As` for an external rescue copy. Close proceeds only when an external copy of the exact current graph still byte-matches on disk. Later edits or a changed or deleted copy invalidate it. Reopen that rescue copy later because the autosave slot was not updated.

If the replacement reached disk and was verified byte-for-byte but the folder could not be synced, aero reports a durability warning (`Saved with a durability warning` or `Autosaved — durability warning · click to retry`) and keeps the document dirty so retry can finish a durable save. The write is already committed and is not rolled back. Chat and canvas operations that commit with a directory-sync warning likewise say the change is already committed and must not be retried as a fresh create or delete. Malformed settings, chat, canvas metadata or graph files are reported and left byte-for-byte untouched instead of being reset.

## Local limits

Graph files are capped at 128 MiB, 8,192 nodes, 16,384 wires and 4,096 stored images. Titles are limited to 8 KiB, bodies and the build instruction to 1 MiB each, and ink to 4,096 strokes, 32,768 points per stroke and 131,072 points total. Graph size accounting uses canonical compact JSON including the trailing newline. Pretty output falls back to compact JSON when needed, so every accepted graph fits the 128 MiB save limit and can be saved again.

A compiled brief is capped at 8 MiB. Workflow preparation caps selected raw workflow text plus input values at 4 MiB, the expanded prompt at 8 MiB, and placeholders at 256 distinct names of at most 128 bytes each. Images are PNG, JPEG or WebP up to 20 MiB and 40 megapixels each with a plain display file name of at most 255 bytes. One picker selection is capped at 64 files and 64 MiB. One build or action sends at most 16 images and 64 MiB total including the canvas drawing, and OpenCode caps each image at 10 MiB. Build previews run a metadata-only preflight before compile, so over-limit builds are refused before sending with nothing dropped. Captured region PNGs render graph content at 2 pixels per graph unit, capped at 2,400 pixels per side and 4 megapixels, with bounded visible cards, connections, decoded thumbnail pixels, raster work and ink samples. Exact limits, stream and parser caps, and failure behavior are in [docs/security-performance.md](docs/security-performance.md).

See the offline visual handbook at [docs/design.html](docs/design.html) or [docs/design.pdf](docs/design.pdf), the manual acceptance matrix and native-only checklist at [docs/verification.md](docs/verification.md), and the security and measurement notes at [docs/security-performance.md](docs/security-performance.md).

## Verification

Run the routine gate from the repository root.

```sh
nix-shell --run 'cargo check --locked --all-targets && cargo build --release --locked && cargo test --locked'
```

or use `scripts/check-local.sh` (which picks `nix-shell` on NixOS) or `AERO_NO_NIX=1 scripts/check-local.sh` to force native Cargo. Outside Nix the three commands run directly.

```sh
cargo check --locked --all-targets
cargo build --release --locked
cargo test --locked
```

The routine suite uses no external network, real credentials, GUI session, model CLI, microphone, pen or packaging script. It uses synthetic recorder fixtures and parser and protocol tests for hardware paths. The workflow in [`.github/workflows/ci.yml`](.github/workflows/ci.yml) is configured to run the locked check, release build and tests on Ubuntu x86_64, macOS arm64, macOS x86_64 and Windows x86_64 MSVC, with no display, microphone, pen or real model CLI. After those gates the workflow is configured to run disposable packaging smoke checks (Linux install/uninstall, unbundled macOS bundle with ad hoc signing verification, unbundled Windows folder/zip with PE import checks) and the isolated packager fixture suites. It does not run bundled Whisper/model packaging. This guide does not record final test counts or claim hosted CI or native macOS and Windows run results. Cross-target compile or subset harness checks do not replace a native macOS or Windows runtime pass or cover native hardware and the GPUI window.

Opt-in checks are not part of the routine suite and need explicit environment switches plus local tools. They use isolated temporary sandboxes, fake CLIs and loopback mock models where noted.

```sh
AERO_PI_E2E=1 cargo test --locked --test pi_graph -- --ignored --nocapture
AERO_PI_E2E=1 cargo test --locked --test proposal_flow -- --ignored --nocapture
AERO_PI_E2E=1 cargo test --locked --test canvas_workflow -- --ignored --nocapture
AERO_OPENCODE_E2E=1 cargo test --locked -j4 --lib agent::opencode::tests::real_cli_e2e::real_opencode_isolated_policy_regression -- --ignored --nocapture
AERO_SPEECH_GRAPH_E2E=1 nix-shell --run 'cargo test --locked --test speech_graph -- --ignored --nocapture'
AERO_NATIVE_UI_SMOKE=1 python3 tests/native_ui/run_smoke.py --binary target/debug/aero
```

The three `AERO_PI_E2E` tests require the real `pi` CLI on an absolute path and target Linux with Pi 1.10, using a loopback mock model rather than a real provider or GUI. The OpenCode opt-in requires the real `opencode` v2.5.0 CLI on Unix. It spawns the CLI only in a cleared disposable environment with a loopback mock model and checks Ask permission enforcement, explicit denial replay, explicit project/global `plugin.use` allow refusal with marker-plugin positive controls, discovery project-plugin isolation from a temporary cwd with trusted global config/plugins and proposal isolation, Build and tool-free proposal behavior (including the injected loopback proposal check) without using your real OpenCode profile or a hosted provider. Routine OpenCode and Codex tests use fake CLIs. Real Codex and ChatGPT login acceptance remains a manual check. The speech opt-in uses real local `whisper-cli` on synthetic speech with a fake Pi executable and is Linux and Nix oriented. The native window smoke is Linux X11 only and needs a built binary, `Xvfb`, `xauth`, `xdotool`, `libX11.so.6` and Mesa lavapipe. It drives an unmodified 1320x860 window with synthetic pointer input and a fake Pi CLI through one draw, capture marquee, single and double tap, fake PNG proposal, Append, Undo, Redo and two-canvas persistence path. Details and NixOS usage are in [tests/native_ui/README.md](tests/native_ui/README.md). Other window sizes, overview zoom, model picker, Dictate, canvas rename or duplicate or delete, rejection states, real pen pressure, real microphones, real hosted providers, real vision, real Codex and ChatGPT login acceptance, OS permission prompts and bundled/offline speech packaging are manual checks in [docs/verification.md](docs/verification.md). Real OpenCode work through a real account and provider, and GUI OpenCode runs, also remain manual. See [docs/verification.md](docs/verification.md) for the exact opt-in scope, including `AERO_OPENCODE_E2E`.

## Documentation

- [SETUP.md](SETUP.md) native build prerequisites on Linux, macOS and Windows, Nix, runtime requirements, agent CLIs, microphone and Whisper setup.
- [packaging/README.md](packaging/README.md) packaging assets, script variables, Linux install/uninstall layout, macOS bundle and Windows portable package details.
- [docs/design.html](docs/design.html) and [docs/design.pdf](docs/design.pdf) offline visual handbook.
- [docs/verification.md](docs/verification.md) acceptance matrix, focused test filters, opt-in tests including the isolated real OpenCode v2.5.0 permission regression, and native-only checks.
- [docs/security-performance.md](docs/security-performance.md) security guardrails, resource limits, synthetic measurement caveats and reproduction notes.
- [docs/rustsec-audit.md](docs/rustsec-audit.md) RustSec advisory baseline for `Cargo.lock`, reviewed warnings and remediation tracking.
- [tests/native_ui/README.md](tests/native_ui/README.md) opt-in Linux Xvfb window smoke prerequisites, options and tested scope.
- [packaging/THIRD_PARTY_NOTICES.txt](packaging/THIRD_PARTY_NOTICES.txt) third-party notices and license texts for linked components and the optional whisper.cpp runtime.
