# aero — build and runtime setup

Project name is **`aero`** (lowercase) in code, UI, state paths and identifiers.
Paths below are relative to the repository root, and the repo can be moved freely.
Related reading: [README.md](README.md) is the product guide, the offline visual handbook is [docs/design.html](docs/design.html) with [docs/design.pdf](docs/design.pdf), [docs/verification.md](docs/verification.md) is the acceptance and test guide, [docs/security-performance.md](docs/security-performance.md) describes guardrails and measured evidence, and [docs/rustsec-audit.md](docs/rustsec-audit.md) records the RustSec advisory baseline. The 14 screenshots in `docs/screens/` keep their existing filenames.

## Requirements

- Rust toolchain with edition 2024 support (`cargo`, `rustc`): Rust 1.85 or
  newer is required by `Cargo.toml`, and the locked dependencies may need a
  newer stable release. CI uses current stable (and on Windows the explicit
  `stable-x86_64-pc-windows-msvc` toolchain) installed through `rustup`.
- On NixOS, use the checked-in [`shell.nix`](shell.nix). It is project-local and
  does not modify global configuration.
- Nix is optional. Linux, macOS and Windows can be built and packaged natively
  with the platform prerequisites below. The CI workflow and both native
  packagers do not require Nix.

| Platform | Native build prerequisites | Native package |
| --- | --- | --- |
| Linux (x86_64) | `pkg-config`, FreeType and xkbcommon development packages, C/C++ toolchain, `cmake`, `clang`, `perl` | `scripts/install-desktop.sh` |
| macOS (arm64 or x86_64) | Full Xcode (Metal shader compiler) + Xcode command line tools, Rust stable | `scripts/package-macos.sh` |
| Windows (x86_64, MSVC) | Visual Studio 2022 Build Tools with C++ and Windows 11 SDK, Rust MSVC toolchain, CMake, NASM (or `AWS_LC_SYS_PREBUILT_NASM=1`) | `scripts/package-windows.ps1` |

### Build and test with Nix

```bash
nix-shell --run 'cargo build'
nix-shell --run 'cargo check'
nix-shell --run 'cargo test'
```

Outside Nix, run the same `cargo` commands after installing the native packages.

`shell.nix` provides the minimal verified set:

- `pkg-config`, `freetype` — `freetype-sys` (via `zed-font-kit`) probes and links
  `freetype2` through pkg-config.
- `libxkbcommon` — the `xkbcommon` crate links `libxkbcommon` and
  `libxkbcommon-x11`. The latter pulls in `libxcb` transitively.
- `cmake`, `clang`, `perl` — C/asm toolchain for `aws-lc-sys`, pulled in by
  `ureq 3` via `rustls`.
- `whisper-cpp` — optional local Whisper CLI. `AERO_WHISPER_CLI_BUILD` bakes
  its Nix-store path into the binary for offline local speech.

A binary built inside `nix-shell` keeps Nix-store RUNPATH entries for its
libraries and, when present at build time, bakes in the `whisper-cpp` store
path for `whisper-cli`. Copying that ELF with `scripts/install-desktop.sh` does
not create a Nix GC root. If those store paths are later garbage-collected, the
installed copy or its baked-in `whisper-cli` can lose dependencies. Keep the
needed store paths alive with a local GC root (no global Nix configuration
change is required) or install a native distro build instead.

`fontconfig` is loaded with `dlopen` (`source-fontconfig-dlopen`), and Wayland
client libraries are loaded at runtime, so neither needs a build-time pkg-config
entry. X11 libraries are not linked directly. `cpal` is a dependency only on
macOS and Windows. Linux microphone capture does not link ALSA.

### Linux without Nix (Debian/Ubuntu)

Install the native prerequisites:

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config cmake clang perl \
  libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libxcb1-dev libxcb-xkb-dev
```

- `pkg-config` + `libfreetype-dev` provide `freetype2` for `zed-font-kit`.
- `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libxcb1-dev` and
  `libxcb-xkb-dev` satisfy the `xkbcommon` crate's `#[link]` dependencies
  (`-lxkbcommon`, `-lxkbcommon-x11`) and the libxcb libraries behind
  `libxkbcommon-x11`.
- `build-essential` supplies the C compiler/linker, used by `aws-lc-sys`
  (via `ureq` -> `rustls`) and `wayland-backend`'s small C log shim when built
  with logging.
- `cmake`, `clang`, `perl` cover the `aws-lc-sys` CMake/assembly fallback and
  match `shell.nix`. `aws-lc-sys` uses its bundled `cc` builder when it can.
- Wayland client libraries (`libwayland-client`), `fontconfig`, and the Vulkan
  loader/ICD are runtime dependencies, not compile-time packages.

Build, test and install the desktop launcher for the current user:

```sh
cargo check --locked
cargo build --release --locked
cargo test --locked
scripts/install-desktop.sh
```

The desktop installer copies `target/release/aero` to `~/.local/bin/aero`,
installs the `.desktop` launcher from `packaging/aero.desktop`, installs the
app icons from `assets/aero.svg` and `assets/aero.png`, and installs
`packaging/THIRD_PARTY_NOTICES.txt` at
`$PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt`. With the default
`PREFIX=$HOME/.local`, the notices file installs at
`~/.local/share/doc/aero/THIRD_PARTY_NOTICES.txt`. No `sudo` is required. Keep
`~/.local/bin` on `PATH`. Details and staging variables are in
[`packaging/README.md`](packaging/README.md). The notices file includes the
linked gpui, GPUI-component and vendored xattr notices and license texts, the
Lucide and Feather notices covering bundled and local `assets/icons/aero-*.svg`
icon geometry, and the optional whisper.cpp MIT license. Location variables
reject parent (`..`) components, and staged `DESTDIR` installs/uninstalls reject
symlink escapes before writing or removing anything. Run the disposable Linux
packaging checks after building with:

```sh
scripts/check-linux-packaging.sh
```

### macOS

GPUI 0.2.2 compiles its Metal shaders during `cargo build` by running
`xcrun -sdk macosx metal` and `xcrun -sdk macosx metallib` from `build.rs`.
Those tools ship with full **Xcode**, not with the standalone Command Line
Tools. `bindgen` also needs the Xcode-provided `libclang`. No Homebrew
packages are required to build aero itself.

1. Install Xcode, launch it once so it installs its macOS components, and make
   sure `xcode-select` points at it (for example
   `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`).
2. Install the Rust stable toolchain through `rustup`.
3. Verify the toolchain:

   ```sh
   xcodebuild -version
   xcrun --find metal
   xcrun --find metallib
   ```

Build, test and package the app bundle:

```sh
cargo check --locked
cargo build --release --locked
cargo test --locked
scripts/package-macos.sh
```

`scripts/package-macos.sh` creates `dist/aero.app` with `Info.plist` (bundle
id `dev.aero.app`, executable `aero`, microphone usage description, app
category and `NSPrincipalClass`), an `aero.icns` generated from
`assets/aero.png`, an ad hoc code signature with the hardened runtime and the
`com.apple.security.device.audio-input` entitlement from
`packaging/macos/aero.entitlements` (required for microphone capture under the
hardened runtime), and `Contents/Resources/THIRD_PARTY_NOTICES.txt`. Set
`CODESIGN_IDENTITY` to use a local signing identity. The script does not
notarize. The bundle layout, environment variables and optional Whisper
bundling are documented in [`packaging/README.md`](packaging/README.md).

### Windows (MSVC)

Windows builds use the MSVC target (`x86_64-pc-windows-msvc`). With `rustup`:

```powershell
rustup default stable-x86_64-pc-windows-msvc
```

Install **Visual Studio 2022 Build Tools** with the **Desktop development with
C++** workload (MSVC compiler/linker and the Windows 11 SDK). The build also
needs:

- **CMake** on `PATH` (or the Visual Studio CMake component): fallback builder
  for `aws-lc-sys` when its `cc` builder is unavailable.
- **NASM** on `PATH` for `aws-lc-sys`'s x86-64 assembly. Alternatively leave
  NASM unset and set `AWS_LC_SYS_PREBUILT_NASM=1` to allow the crate's bundled
  prebuilt NASM objects (the non-FIPS default here).
- **Windows SDK `rc.exe`** (installed with the SDK) for `gpui`'s embedded
  manifest. GPUI 0.2.2's default `windows-manifest` feature compiles
  `resources/windows/gpui.rc` and `gpui.manifest.xml` through `embed-resource`
  in debug and release builds. The manifest sets PerMonitorV2 DPI awareness
  and the Common Controls v6 dependency.
- **Windows SDK `fxc.exe`** for release builds: GPUI's `build.rs` compiles its
  HLSL shaders with `fxc.exe` when `debug_assertions` is off. It searches
  `PATH` first and then
  `C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\fxc.exe`. If
  your SDK has a different version, set `GPUI_FXC_PATH` to the full path of
  your `x64\fxc.exe`. Debug builds (`cargo build`, `cargo test`) do not invoke
  `fxc.exe`.

The packaged app and `aero.exe` dynamically link the MSVC runtime, so the
target PC needs the matching **Microsoft Visual C++ 2015–2022 Redistributable
(x64)** installed before launch: [official x64 installer](https://aka.ms/vs/17/release/vc_redist.x64.exe)
([Microsoft documentation](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist)).
Install it on the target machine yourself. The packager does not copy MSVC
runtime DLLs or bundle/run an installer. The same prerequisite applies to an
MSVC-built `whisper-cli.exe`.

Build, test and create the portable package in PowerShell:

```powershell
cargo check --locked
cargo build --release --locked
cargo test --locked
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1
```

To create the package without bundling speech (for example in CI or on a
headless build machine), run:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 -BundleWhisper 0
```

Output is `dist\aero-<version>-windows-x64\` (portable app directory) and
`dist\aero-<version>-windows-x64.zip`. The script stages in a unique temporary
sibling, validates the staged tree and zip, and only then replaces the previous
package. On error the previous package stays intact and temporary paths are
removed. It bundles only allowlisted `whisper`/`ggml` CPU DLLs (never arbitrary
DLLs or system locations) and inspects `aero.exe` imports to report the VC++
runtime prerequisite. Parameters, optional `whisper-cli.exe` bundling and
offline model handling are in
[`packaging/README.md`](packaging/README.md). The package is not code-signed,
so SmartScreen may warn on downloaded builds.

### Runtime on Linux (Wayland or X11)

- A running Wayland compositor (`WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` set) or
  an X11/XWayland display (`DISPLAY` set). Normal desktop sessions provide
  these. GPUI 0.2.2 is built with both its `wayland` and `x11` features, and
  aero links `libxkbcommon`/`libxkbcommon-x11` at build time, so the matching
  runtime libraries must be installed in either session:
  - Wayland: `libwayland-client` (`libwayland-client0` on Debian/Ubuntu).
  - X11/XWayland: an X server or XWayland (`xwayland`), `libxkbcommon0`,
    `libxkbcommon-x11-0`, `libxcb1`, `libxcb-xkb1` (also needed under
    Wayland because of the X11 keyboard backend).
- System Vulkan loader (`libvulkan1`) and a working Vulkan ICD: Mesa's RADV
  (AMD), ANV (Intel) or `lavapipe` software fallback from `mesa-vulkan-drivers`,
  or the vendor driver's Vulkan ICD (for example NVIDIA's). Without a working
  ICD, GPUI cannot create its renderer.
- `fontconfig` (`libfontconfig1`) and at least one installed sans-serif font
  (for example `fonts-dejavu-core`) for UI text and graph capture.
- `xdg-desktop-portal` plus a portal backend matching the desktop (for example
  `xdg-desktop-portal-gtk`, `-gnome`, `-kde` or `-wlr`) and a D-Bus session
  bus (`DBUS_SESSION_BUS_ADDRESS`) for native file dialogs via `rfd` (XDG
  portal + Wayland backend, no GTK build dependency).
- Microphone capture uses `pw-record` (PipeWire), `parec` (PulseAudio) or
  `arecord` (ALSA) from `PATH`. See
  [Offline local speech](#offline-local-speech).
- Built in `nix-shell`, the binary has Nix-store library runpaths (RUNPATH) for
  `freetype`, `xkbcommon`, `xcb` and glibc, so it can be launched directly after
  leaving the shell without `LD_LIBRARY_PATH` or other wrapper settings.
  On other distributions, make sure the runtime libraries above are installed or
  use the development packages from your package manager.

On Debian/Ubuntu, a typical Wayland desktop runtime set (replace the portal
backend with the one for your desktop if different) is:

```sh
sudo apt-get install -y \
  libfreetype6 libfontconfig1 fonts-dejavu-core \
  libxkbcommon0 libxkbcommon-x11-0 libxcb1 libxcb-xkb1 \
  libwayland-client0 libvulkan1 mesa-vulkan-drivers \
  xdg-desktop-portal xdg-desktop-portal-gtk \
  pipewire-bin
```

X11 sessions under a Wayland compositor additionally need `xwayland` (or a
native Xorg session). `vulkaninfo --summary` from `vulkan-tools` is a quick way
to confirm the loader sees an ICD.

On X11/XWayland, pen pressure and eraser annotation observe the XInput2 events
GPUI already selected on its own window through the vendored GPUI `x11_input`
foreground hook. There is no second input connection, background input thread,
global input selection or pointer grab. A separate metadata-only X11 connection
only queries device type and pressure-axis metadata and never selects events.
The opt-in private-Xvfb hook test command and its exact coverage are listed in
[`docs/verification.md`](docs/verification.md).

From a non-graphical/agent shell, inherit or export the session values first:

```bash
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
# For an X11 or XWayland session, set DISPLAY instead of (or alongside) the above:
# export DISPLAY="${DISPLAY:-:0}"
```

Then launch:

```bash
nix-shell --run 'cargo run'
# or run the built binary directly, without the dev shell:
./target/debug/aero
```

Without Nix, launch `./target/release/aero` or the installed `aero` from a
Wayland session.

### Runtime on macOS and Windows

- **macOS:** launch `dist/aero.app` (or `open dist/aero.app`). GPUI uses Metal,
  so no Vulkan, Wayland or X11 packages are needed. The app is ad hoc signed with
  the hardened runtime and audio-input entitlement, not notarized. Builds
  downloaded from the internet may need Finder's **Open** on first launch.
- **Windows:** launch `aero.exe` from the portable folder or the extracted zip.
  GPUI renders with Direct3D 11, and the target Windows 10/11 x64 PC must have
  the matching **Microsoft Visual C++ 2015–2022 Redistributable (x64)**
  installed ([official x64 installer](https://aka.ms/vs/17/release/vc_redist.x64.exe)).
  The package does not ship or install MSVC runtime DLLs. Bundled
  `whisper-cli.exe` uses only allowlisted `whisper`/`ggml` CPU DLLs copied into
  `whisper\`. GPU backends and other third-party DLLs are not bundled.
- State, settings and models are stored under the per-user local app-data
  directory: `~/.local/share/aero` (or `$XDG_DATA_HOME/aero`) on Linux,
  `~/Library/Application Support/aero` on macOS, and `%LOCALAPPDATA%\aero` on
  Windows.

## Cargo package

`Cargo.toml` defines package/binary `aero` (edition 2024, `publish = false`,
no license field asserted by the manifest). Dev and test profiles use `debug = 0`
to keep build artifacts small and fast.

Direct dependencies:

| Crate | Requirement | Purpose |
|---|---|---|
| `gpui` | `0.2.2` | UI runtime (default features: `font-kit`, `wayland`, `x11`, `windows-manifest`) |
| `gpui-component` | `0.5.1` | Widgets including `InputState`. Version 0.5.x is the line compatible with crates.io `gpui 0.2.2` |
| `gpui-component-assets` | `0.5.1` | Bundled component SVG assets served alongside Aero's local icon set |
| `serde` | `1` + `derive` | Serialization for agent/state models |
| `serde_json` | `1` | JSON persistence and Pi RPC/API payloads |
| `anyhow` | `1` | Error handling |
| `sha2` | `0.10` | SHA-256 verification for the Whisper model and image cache keys |
| `uuid` | `1` + `v4`, `serde` | Entity/session identifiers |
| `image` | `0.25`, no default, `png`, `jpeg`, `webp` | Image attachments |
| `tiny-skia` | `0.11` | Pure-Rust graph region capture rasterizer |
| `fontdb`, `ttf-parser` | `0.23`, `0.25` | System sans-serif font discovery and glyph outlines for captured region text |
| `rfd` | `0.18` | Native file dialogs (XDG portal + Wayland defaults) |
| `tempfile` | `3` | Temporary files |
| `dirs` | `7` | User config/data directories |
| `dunce` | `1` | Canonical paths without Windows UNC prefixes |
| `base64` | `0.23` | Encoding for attachment/RPC data |
| `libc` | `0.2` (Unix only) | Low-level platform calls |
| `ureq` | `3` + `json` | HTTP client (rustls/aws-lc-rs, gzip, charset) |
| `rubato` | `5.1.0`, no default features | Band-limited resampling for native microphone capture |
| `cpal` | `0.18.2` (macOS/Windows only) | Native CoreAudio / WASAPI microphone capture |
| `wayland-client`, `wayland-backend`, `wayland-protocols` | `0.31` / `0.3` / `0.31.2` (Linux only) | Native Wayland tablet-v2 pressure adapter |
| `x11rb` | `0.13` + `xinput` (Linux only) | Metadata-only X11 query connection for the X11/XWayland pen hook (pure Rust and never selects input events) |
| `raw-window-handle` | `0.6` (Linux, Windows, macOS) | Native surface/window handles for platform input adapters |
| `windows`, `windows-sys` | `0.61` (Windows only) | Windows Ink pointer, window subclass and path APIs |
| `objc2`, `objc2-app-kit`, `block2` | `0.6` / `0.3` / `0.6` (macOS only) | Native macOS tablet event monitor |

Exact resolved versions are pinned in `Cargo.lock`.

## Vendored patch: `xattr 0.2.3`

`gpui 0.2.2 -> gpui_http_client 0.2.2 -> zed-async-tar 0.5.0-zed -> xattr 0.2.3`
fails to compile with `libc >= 0.2.190` on Linux because `libc::ENOATTR` was
removed (it is an alias for `ENODATA`). `vendor/xattr/` contains crates.io
`xattr 0.2.3` with a one-line Linux/Android fix in `src/sys/mod.rs`. Upstream is
MIT OR Apache-2.0. License texts are kept alongside the source, and provenance
and patch details are in [`vendor/xattr/README.aero.md`](vendor/xattr/README.aero.md).

It is wired in through:

```toml
[patch.crates-io]
xattr = { path = "vendor/xattr" }
```

Keep `vendor/xattr/` while using gpui 0.2.2 and libc 0.2.190+.

## Vendored patch: `gpui 0.2.2`

`vendor/gpui/` is crates.io `gpui 0.2.2` with three minimal changes. First, `Window::dispatch_event` is public but returns the crate-private `DispatchEventResult`, so external crates cannot call it. Making that struct public lets the native tablet adapters dispatch pen frames as ordinary GPUI mouse events to the whole app. Second, `src/x11_input.rs` adds a process-local `x11_input` observation hook and `src/platform/linux/x11/client.rs` invokes it immediately before and after GPUI delivers each XInput2 pointer event it already selected on its own window (button, motion, enter/leave, hierarchy, device-changed). The hook adds no input selection, pointer grab, extra input connection or background thread, and changes no input ordering or behavior otherwise. aero's X11 backend uses it synchronously on the foreground thread, while the metadata-only X11 connection never selects events. Third, `src/taffy.rs` spells the grid helper literals as `length(0.0_f32)` and `fr(1.0_f32)` so the inferred `f32` types are explicit, avoiding Rust's future-incompatible float literal fallback warning without changing values or layout behavior. Upstream license files, provenance and the exact patches are in [`vendor/gpui/README.aero.md`](vendor/gpui/README.aero.md). It is wired in through `gpui = { path = "vendor/gpui" }` under `[patch.crates-io]` in `Cargo.toml`. Keep `vendor/gpui/` while using gpui 0.2.2.

## GPUI 0.2.2 / gpui-component 0.5.1 notes

```rust
use gpui::*;
use gpui_component::{Root, input::{Input, InputState}, *};
use gpui_component_assets::Assets;

fn main() {
    let app = Application::new().with_assets(Assets);
    app.run(|cx| {
        gpui_component::init(cx); // before creating any gpui-component widget
        cx.spawn(async move |cx| {
            cx.open_window(WindowOptions::default(), |window, cx| {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("…"));
                let view = cx.new(|_| MyView { input });
                cx.new(|_| Root::new(view, window, cx)) // top level must be a Root
            })?;
            Ok::<_, anyhow::Error>(())
        })
        .detach();
    });
}
```

- `cx.open_window(...)` returns `anyhow::Result`. Call `cx.quit()` to leave the
  platform loop.
- gpui-component 0.5.1 ships no bundled icons by default. `aero` registers
  `icons::AeroAssets` through `Application::new().with_assets(...)`.
  `AeroAssets` serves the local `assets/icons/aero-*.svg` glyphs alongside
  every bundled `gpui_component_assets::Assets` icon without path collisions.
  See [Icon attribution and notices](packaging/README.md#icon-attribution-and-notices)
  and `packaging/THIRD_PARTY_NOTICES.txt` for the Lucide and Feather
  attribution covering bundled and local icon geometry.
- `rfd 0.18` uses XDG Desktop Portal on Linux by default (`gtk3`/`gtk4` are
  opt-in and not enabled).
- Platform build requirements come from GPUI 0.2.2's `build.rs` and its
  dependencies. On macOS, `xcrun -sdk macosx metal`/`metallib` come from full
  Xcode. On Windows, `rc.exe` is needed for the embedded manifest and `fxc.exe`
  for release HLSL shaders. The `windows-manifest` default feature is what embeds the DPI
  and Common Controls v6 manifest, so do not disable default features on
  Windows.

## Continuous integration

[`.github/workflows/ci.yml`](.github/workflows/ci.yml) is configured for
pushes, pull requests, manual dispatches and a weekly schedule. This section
describes the workflow configuration and does not record hosted CI results,
final test counts or native macOS and Windows runtime passes.

| Job | Runner | Notes |
| --- | --- | --- |
| `audit` | `ubuntu-latest` | Downloads the official cargo-audit 0.23.0 release, verifies its pinned SHA-256, and audits `Cargo.lock` with default behavior: vulnerabilities fail, warnings are printed transparently. Runs on every trigger including the weekly schedule. |
| `linux-x86_64` | `ubuntu-latest` | Installs the Linux build packages listed above. |
| `macos-arm64` | `macos-15` | Verifies `uname -m` is arm64, Xcode and `xcrun metal`/`metallib`. |
| `macos-x86_64` | `macos-15-intel` | Verifies `uname -m` is x86_64, Xcode and `xcrun metal`/`metallib`. |
| `windows-x86_64-msvc` | `windows-latest` | Explicit `stable-x86_64-pc-windows-msvc`, locates the SDK's x64 `fxc.exe` and exports `GPUI_FXC_PATH`. |

The native matrix is skipped on scheduled runs (the schedule only refreshes the
RustSec audit) and is configured to run all four native builds, tests and smoke
gates on push, pull request and workflow dispatch. Each native job runs, locked:

```sh
cargo check --locked --all-targets
cargo build --release --locked
cargo test --locked
```

The release build is deliberate: GPUI 0.2.2 compiles HLSL shaders with `fxc.exe`
only for release on Windows, and macOS release builds compile the Metal shaders
and ship the binary the packager uses. On Windows, `AWS_LC_SYS_PREBUILT_NASM=1`
lets `aws-lc-sys` use its bundled prebuilt NASM objects if NASM is absent.

Third-party actions are pinned to verified full commit IDs:
`actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09` (v5.1.0) and
`actions/cache/restore`/`actions/cache/save`
`@0400d5f644dc74513175e3cd8d07132dd4860809` (v4.2.4). Native jobs cache only the
downloaded Cargo registry/git sources (not `target/`) with a key derived from
`Cargo.lock` and runner OS/architecture. Pull-request jobs restore caches but
never save them, while pushes and manual runs save on a cache miss, avoiding
untrusted PR cache writes. The workflow otherwise uses `rustup`, apt, `xcrun`
and the runner's PowerShell. It has no publish, release, upload or deployment
steps and needs no external account or signing certificate.

The RustSec audit uses cargo-audit 0.23.0 with no global warning exemptions:
the baseline has zero known vulnerability advisories and 16 reviewed
unmaintained-package warnings with no fixed releases. Those warnings are
recorded with dependency paths and remediation tracking in
[`docs/rustsec-audit.md`](docs/rustsec-audit.md). `cargo fmt --check` is not a
CI gate because the existing source tree is not uniformly rustfmt-clean.

After the release build and tests, each native job runs a disposable smoke gate
in a temporary output directory and removes it afterwards:

- **Linux:** `scripts/check-linux-packaging.sh target/release/aero` verifies
  staged install/uninstall, notices placement and contents, unrelated-file
  preservation, parent-component rejection and symlink containment in
  `DESTDIR`.
- **macOS:** `AERO_BUNDLE_WHISPER=0 DIST_DIR=<temp> scripts/package-macos.sh
  target/release/aero` builds the bundle, checks its expected files and runs
  `codesign --verify --deep --strict` on the ad hoc signed `.app`.
- **Windows:** `powershell -ExecutionPolicy Bypass -File
  scripts\package-windows.ps1 -BundleWhisper 0 -OutDir <temp>` builds the
  portable directory and zip, verifies their exact contents, and parses
  `aero.exe`'s PE imports for the release VC++ runtime
  (`VCRUNTIME140*.dll`) while rejecting debug CRT imports (including
  `ucrtbased.dll`). The packager itself fails if `aero.exe` imports cannot be
  inspected or if debug runtime libraries appear in any import closure.
- **Packager fixtures:** Linux runs `bash scripts/test-package-macos.sh`,
  which exercises mocked macOS packager cases including the model SHA-256
  fail-closed case. The Windows job runs `tests/package-windows.Tests.ps1` in
  two separate required steps, once with `pwsh` (PowerShell 7) and once with
  Windows PowerShell 5.1 (`powershell`), using synthetic PE files and mocked
  tools. A local non-Windows fixture run can only use PowerShell 7 (`pwsh`),
  not Windows PowerShell 5.1. These mocked fixture suites are not native
  macOS or Windows package or runtime passes.

The workflow does not upload the smoke packages and does not exercise a real
microphone, audio hardware, a display session, a real pen, a real provider or
bundled Whisper/model packaging. Cross-target compile or subset harness checks
do not replace a native macOS or Windows runtime pass.

### Local verification gate (NixOS and native)

[`scripts/check-local.sh`](scripts/check-local.sh) runs the same locked gate
locally: `cargo check --locked --all-targets`, `cargo build --release --locked`
and `cargo test --locked`. On NixOS it uses `nix-shell` automatically. Elsewhere
(or with `AERO_NO_NIX=1`) it runs `cargo` directly:

```sh
scripts/check-local.sh

# Equivalent NixOS command:
nix-shell --run 'cargo check --locked --all-targets && cargo build --release --locked && cargo test --locked'
```

Set `CARGO_TARGET_DIR` to redirect build output if you do not want artifacts in
`target/`. This gate does not replace the platform-specific packaging checks
(run the packager for your OS after it passes).

## Native packaging scripts

See [`packaging/README.md`](packaging/README.md) for full details, layouts and
variables. In short:

- **Linux:** `cargo build --release --locked && scripts/install-desktop.sh`
  installs `~/.local/bin/aero`, the `.desktop` launcher, icons from
  `assets/aero.svg` and `assets/aero.png`, and
  `$PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt` (default
  `~/.local/share/doc/aero/THIRD_PARTY_NOTICES.txt`). Speech
  runtime discovery uses `whisper-cli` from `PATH`/`AERO_WHISPER_CLI` plus
  `pw-record`/`parec`/`arecord` for the microphone.
- **macOS:** `AERO_BUNDLE_WHISPER=auto scripts/package-macos.sh` builds
  `dist/aero.app`, generating `aero.icns` from `assets/aero.png`, bundling
  `whisper-cli` with its non-system dylibs and required `ggml` dynamic backend
  modules into `Contents/Helpers` when available, then validating and signing
  with the hardened runtime, audio-input entitlement and ad hoc identity by
  default. `AERO_BUNDLE_WHISPER=0` skips all Whisper resolution and inspection
  (used by the unbundled CI smoke build).
- **Windows:** `powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1`
  builds `dist\aero-<version>-windows-x64\` and its `.zip` from the release
  executable (built with `GPUI_FXC_PATH` set if needed), bundling
  `whisper-cli.exe` with allowlisted `whisper`/`ggml` CPU DLLs into `whisper\`
  when available. Add `-BundleWhisper 0` to skip speech bundling (CI/headless).
  Target PCs need the Microsoft Visual C++ 2015–2022 Redistributable (x64)
  ([official installer](https://aka.ms/vs/17/release/vc_redist.x64.exe)). MSVC
  runtime DLLs are not copied into the package.
- All three packagers distribute `packaging/THIRD_PARTY_NOTICES.txt`. The Linux
  installer places it at `$PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt`. The
  macOS packager places it at
  `dist/aero.app/Contents/Resources/THIRD_PARTY_NOTICES.txt` and appends
  `packaging/macos/GGML_LICENSE.txt` when it bundles Whisper with ggml. The
  Windows packager places it at the package root as `THIRD_PARTY_NOTICES.txt`.
  The notices cover the linked gpui, GPUI-component and vendored xattr
  components, bundled and local Lucide and Feather icon geometry and the
  optional whisper.cpp MIT license. The macOS and Windows packagers can
  optionally bundle the pinned Whisper model with `AERO_BUNDLE_MODEL` /
  `-WhisperModel` after checking its exact size and SHA-256. They never
  download the CLI or model.
- App icon sources are `assets/aero.svg` (master vector) and `assets/aero.png`
  (256x256 RGBA rendered from the master, used by the Linux installer and
  macOS `.icns` generation). The local UI glyphs under `assets/icons/aero-*.svg`
  are compiled into the binary and never installed as launcher icons.

## Agent CLI prerequisites: Pi, OpenCode, Codex

aero does not bundle agent CLIs. It launches `pi`, `opencode` or `codex` from
the `PATH` inherited by the GUI process, so install each CLI where the desktop
session can see it, or start aero from a terminal that has the right `PATH`.
On macOS, apps launched from Finder/Dock do not read shell startup files
(`~/.zshrc`, Homebrew/nvm `PATH` additions). Symlink CLIs into a directory on
the GUI `PATH` or set `PATH` for the GUI session. On Windows, add the CLI
directory to the user `PATH` and sign out/in (or launch from a new terminal).
On Linux, the desktop launcher inherits the session environment. `~/.local/bin`
is normally on `PATH`.

- **Pi:** install Node.js/npm, then
  `npm install -g @earendil-works/pi-coding-agent` (or your preferred Pi
  installation) and verify `pi --version` works. Configure Pi's provider/models
  and credentials as usual (Pi stores configuration under `~/.pi`). **Local via
  Pi** needs an OpenAI-compatible server such as Ollama or llama.cpp reachable
  at a base URL ending in `/v1` (default `http://127.0.0.1:11434/v1`), and no
  cloud credentials are needed for a local server. Enter the key's environment
  variable NAME, never the key itself. A newly entered name must be defined and
  non-empty in aero's environment. Blank is allowed for unauthenticated
  servers. A previously saved ordinary name is preserved if the variable is
  absent at a later launch. Secret-shaped names (common prefixed tokens, long
  32/40/64-character hex-like tokens, and convincingly token-like base64
  strings) are rejected even if equal to a previously stored value, and
  validation errors never echo the submitted text. Local discovery requests
  time out after 10 seconds, image-capability probes time out after 3 seconds,
  and at most four live local probe workers run including detached DNS or
  connect workers. Image builds need a vision-capable model. aero does not read
  or copy Pi credential values, auth files or literal keys. Only for a verified
  loopback image-capability upgrade on a Configured Pi model does it parse
  `models.json` provider and model metadata (including `baseUrl`, `api`,
  `compat`, context and token limits, reasoning/name and whether `apiKey` is a
  single `$NAME` reference) to probe the loopback endpoint's live `/models`
  response for image input, and write non-secret provider and model metadata
  plus that `$NAME` reference or a dummy local key to a session-only
  `models.json`. It never copies literal keys, credential headers or `!command`
  values.
- **OpenCode:** install the official `opencode` CLI v2.5.0 using its platform
  instructions, sign in with `opencode auth login` or configure providers, and
  verify `opencode --version` prints a supported v2.5.0 form such as
  `opencode v2.5.0` or `2.5.0` on `PATH`.
  aero accepts only this exact version and contract. Before discovery, an
  Ask permission preflight or any Ask, Build or proposal run, aero runs
  `opencode --version` with a 30 second timeout in fresh private temporary
  working and config directories. That probe removes `OPENCODE_CONFIG`,
  isolates global config, disables project and Claude config loading, disables
  model fetch and autoupdate, and applies protective policies with default tool
  deny plus plugin, skill, MCP, web search and permission-save denies. Empty, malformed or any
  other version output fails closed before anything launches. Model discovery
  runs `opencode models --standalone` in a temporary working directory outside
  the project, so project config and plugins are not evaluated, but it still
  uses trusted global OpenCode config, auth and global plugins. aero uses the
  installed CLI and its configured providers, and image attachments are capped
  at 10 MiB each. Ask uses an explicit default-deny `aero-ask` policy. Because
  OpenCode evaluates rules last-match-wins, the agent's `*:* deny` follows
  top-level user/project/inline rules and is followed by allows only for
  `read`, `glob`, `grep` and `list` (where OpenCode supports it). It denies
  `.env` and `.env.*` reads through the `read` tool while keeping
  `.env.example` readable unless explicitly denied. The `.env` rules block only
  the `read` tool. `glob` and `grep` remain available as read-only workspace
  search and can still match environment files and return their contents. Ask
  also denies MCP, mutating, automation, session/worktree, plugin, custom and
  other tools, and its top-level policies deny MCP, skills, plugins, web search,
  permission saving and all tools by default before allowing the read-only
  four. OpenCode v2.5.0 orders system, global, explicit `OPENCODE_CONFIG` and
  project/ancestor policy documents ahead of aero's inline `plugin.use * deny`,
  so before launching Ask's preflight or run (after the isolated version
  probe) aero inspects those `opencode.json`/`opencode.jsonc` documents,
  including `experimental.policies`, for any `plugin.use` allow (or
  `integration.use` `plugin:` allow). If a global, project, system or explicit
  config grants plugin use, or a config cannot be safely verified (symlink,
  non-regular or oversized file, invalid JSON/JSONC or malformed policy shape),
  Ask refuses before launching its preflight or run. Only config documents are
  inspected; auth/data files are not read and config values are not copied or
  exposed. Then an `opencode debug agents --standalone` preflight with the same
  merged configuration and protective policies, including `plugin.use` deny,
  checks the expected v2.5.0 effective permission shape, captures merged
  user/project/inline non-allow rules, replays them after Ask's read-only
  allows with `ask` treated as `deny`, and fails closed if the CLI's effective
  permission shape cannot be verified. Ask never passes `--auto`. Build runs
  only after the user authorizes each Build message, graph build or pinned
  Build action, then uses custom `aero-build` with `--auto`, preserves
  explicit user or project denials, and runs the shell with user privileges
  outside an OS sandbox. The opt-in isolated real-CLI regression is in
  [`docs/verification.md`](docs/verification.md).
- **Codex:** install the official Codex CLI using its platform instructions,
  run `codex login` with a ChatGPT subscription account, and confirm
  `codex login status` reports `Logged in using ChatGPT`. aero rejects
  API-key-only Codex logins and strips API-key, token, organization, project and
  endpoint override variables from Codex runs. It does not fall back to
  API-key authentication. `CODEX_HOME` is resolved once to an absolute path
  (relative values from aero's working directory) and used consistently for
  the child CLI, cached model fallback and proposal preflight. A proposal run
  shares that one resolution between the global-instructions guard and the
  child. The `models_cache.json` fallback is read-only and only accepts a
  regular file of at most 2 MiB opened without following symlinks or reparse
  points. Symlinks, FIFOs, other non-regular files and oversized files are
  ignored, with cancellation and a 2 second timeout. Routine Codex tests use a
  fake CLI only, and real login acceptance is manual.

**Proposal runs.** Dictate Generate and captured-region interpretation use the
structurally tool-free proposal path with route-specific limits. Pi adds its
model identity and temporary working directory to the minimal prompt and reads
configured provider auth and model metadata. For a verified loopback
image-capability upgrade it also parses `models.json` provider and model
metadata and a `$NAME` key reference without copying credentials into session
configs or errors. OpenCode proposal mode excludes project and global
configuration, so providers defined only there are unavailable and marker
plugins are not evaluated even with external `plugin.use` allow policies, and
may still use OpenCode's normal authentication and database. With Codex, aero resolves
`CODEX_HOME` once per proposal run to an absolute path, shares that path between
the guard and the child CLI, and checks file metadata only for
`$CODEX_HOME/AGENTS.md` and `AGENTS.override.md`. It refuses proposals if either
instruction file exists, cannot be checked, or no Codex home can be determined.
Codex CLI 0.175 has no supported per-run switch to suppress those files while
preserving normal ChatGPT sign-in. Choose Local via Pi, Configured Pi models or
OpenCode for such proposals. No deletion is required, and ordinary Codex Ask
and Build are unaffected.

**Diagnostics and redaction.** aero redacts known credential values and
recognizable credential shapes — Authorization/API-key/Cookie headers, inline
credential JSON fields, Bearer/Basic tokens, sensitive query parameters and URL
passwords — from its own error, status and tool-detail events, captured stderr
snippets and local model HTTP error snippets. Assistant response text is passed
through unchanged and is not redacted, so model output may contain anything the
provider or model prints and can quote values it was sent. Redaction is
best-effort and shape or name based. It cannot recognize arbitrary or unknown
secret values, credentials under non-credential-looking names or headers,
values split across lines, fields or chunks, encoded or obfuscated forms, or
values supplied in prompts, which are sent to the provider as entered.

The opt-in end-to-end tests (`tests/pi_graph.rs`, `tests/proposal_flow.rs`,
`tests/canvas_workflow.rs`, `tests/speech_graph.rs`), the isolated real OpenCode
regression and the native UI smoke are ignored or standalone by default and
need explicit environment switches plus local tools. The OpenCode regression
command is
`AERO_OPENCODE_E2E=1 cargo test --locked -j4 --lib agent::opencode::tests::real_cli_e2e::real_opencode_isolated_policy_regression -- --ignored --nocapture`.
Routine OpenCode and Codex adapter tests use fake CLIs. The OpenCode adapter
enforces the exact v2.5.0 version gate before discovery, preflight or any run.
See the Verification sections of [`README.md`](README.md) and
[`docs/verification.md`](docs/verification.md).

## Offline local speech

Dictation works offline once the microphone backend, `whisper-cli` and a Whisper
model are present. Nothing is uploaded by the speech engine. The only network
access is the explicit in-app model download/provisioning step (HTTPS to the
pinned model URL with SHA-256 verification).

### Microphone capture

- **Linux:** aero runs the first available command-line recorder on `PATH`:
  `pw-record` (PipeWire, for example the `pipewire-bin` package on Debian/Ubuntu),
  `parec` (PulseAudio or pipewire-pulse, `pulseaudio-utils`), or `arecord` (ALSA,
  `alsa-utils`). Install at least one and make sure a default input device
  exists. No ALSA development headers are needed to build aero.
- **macOS:** aero captures from the default input device natively through
  CoreAudio (`cpal`), so no external recorder is needed. The app bundle's
  `Info.plist` includes `NSMicrophoneUsageDescription`. On first use allow
  microphone access, or enable aero under **System Settings > Privacy &
  Security > Microphone** and restart the app.
- **Windows:** aero captures from the default input device natively through
  WASAPI (`cpal`), so no external recorder is needed. Enable microphone access
  under **Settings > Privacy & security > Microphone**, including **Let desktop
  apps access your microphone**.
- Recorded audio is converted to a canonical 16 kHz mono 16-bit PCM WAV. Files
  imported for transcription must already be in that format. One way to convert
  is `ffmpeg -i input -ar 16000 -ac 1 -c:a pcm_s16le output.wav`.

### whisper-cli

`whisper-cli` (or `whisper-cli.exe` on Windows) is resolved in this order:

1. `AERO_WHISPER_CLI` environment override (must be executable).
2. Packaged locations: next to the app binary, in `bin/`, `resources/` or
   `whisper/` beside it, and on macOS also `Contents/Helpers/`,
   `Contents/Resources/` and `Contents/Resources/bin/`.
3. The Nix-store path captured at build time from `shell.nix`
   (`AERO_WHISPER_CLI_BUILD`), if that file still exists.
4. Executable `PATH` entries.
5. Nix profile/system locations and a fallback `/nix/store` scan on NixOS.

Install or provide it in whatever way fits the platform:

- **Linux:** install `whisper-cpp` from your distribution/Nix if available, or
  build `whisper-cli` from upstream whisper.cpp and put it on `PATH` (for
  example `~/.local/bin/whisper-cli`) or point `AERO_WHISPER_CLI` at it. The
  Linux desktop installer does not copy `whisper-cli`. It is discovered from
  `PATH`/`AERO_WHISPER_CLI` (or a copy placed under the binary's directories).
- **macOS:** `brew install whisper-cpp` provides `whisper-cli` on `PATH`.
  `scripts/package-macos.sh` bundles it, its non-system dylibs and any required
  `ggml` runtime backend modules (Homebrew's `GGML_BACKEND_DL` layout, located
  beside the package or via `AERO_GGML_BACKEND_DIR`) into `Contents/Helpers/`
  automatically when found (or pass `AERO_WHISPER_CLI`). It fails closed on
  missing modules/dependencies or basename collisions and validates the
  signed helper before emitting the app. A static whisper.cpp build with only
  system dylibs is also accepted. Use `AERO_BUNDLE_WHISPER=0` to skip Whisper
  bundling and rely on `PATH`/`AERO_WHISPER_CLI` at runtime. Exact relocation,
  verification and static-build steps are in
  [`packaging/README.md`](packaging/README.md#bundling-whispercpp-on-macos).
- **Windows:** use a prebuilt whisper.cpp Windows release or build it with
  CMake, which provides `whisper-cli.exe` (plus any DLLs it needs). Put it on
  `PATH`, pass `-WhisperCli`/`AERO_WHISPER_CLI` to the packager, or copy
  `whisper-cli.exe` and its DLLs into a `whisper\` folder beside `aero.exe`.
  The packager copies only allowlisted `whisper`/`ggml` CPU runtime DLLs and
  never arbitrary sibling DLLs. GPU backends and other third-party DLLs are not
  bundled automatically. An MSVC-built `whisper-cli.exe` needs the same
  Microsoft Visual C++ 2015–2022 Redistributable (x64) as `aero.exe` (see
  [Windows runtime](#runtime-on-macos-and-windows)).

whisper.cpp is MIT licensed. `packaging/THIRD_PARTY_NOTICES.txt` carries its
license along with the linked third-party and icon notices. It is installed by
`scripts/install-desktop.sh` at `$PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt`
and copied into the macOS and Windows packages by their packagers.

### Whisper model

The pinned model is **Whisper large-v3-turbo Q5_0**, file
`ggml-large-v3-turbo-q5_0.bin` (574,041,195 bytes, SHA-256
`394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2`). It is not
bundled by default.

- In the app, provisioning downloads the pinned file to `<local app data>/aero/models/`
  over HTTPS and verifies its size and SHA-256 before moving it into place:
  - Linux: `${XDG_DATA_HOME:-~/.local/share}/aero/models/`
  - macOS: `~/Library/Application Support/aero/models/`
  - Windows: `%LOCALAPPDATA%\aero\models\`
- For a fully offline machine, copy `ggml-large-v3-turbo-q5_0.bin` into that
  models directory ahead of time, or package it with `AERO_BUNDLE_MODEL`
  (macOS, placed in `Contents/Resources/models/`) or `-WhisperModel` (Windows,
  placed in `models\`). Both packagers verify the exact size and SHA-256 before
  copying and never download the model.
- To use a different local GGML/GGUF model, set `AERO_WHISPER_MODEL` to its
  path. When set, the pinned default model is neither required nor downloaded,
  the override must point to a readable, non-empty regular file.

### Speech environment variables

| Variable | Used by | Purpose |
| --- | --- | --- |
| `AERO_WHISPER_CLI` | aero, packagers | Override the `whisper-cli` executable (and the CLI the packagers bundle). |
| `AERO_WHISPER_MODEL` | aero | Use a custom local Whisper model instead of the pinned default. |
| `AERO_BUNDLE_WHISPER` | packagers | `auto`, `1` (require) or `0` (skip) when bundling `whisper-cli`. On macOS `0` skips all Whisper inspection. |
| `AERO_GGML_BACKEND_DIR` | macOS packager | Optional directory of `ggml` dynamic backend modules (`libggml-*.so`/`.dylib`) when bundling a `GGML_BACKEND_DL` whisper-cli. |
| `AERO_BUNDLE_MODEL` | packagers | Optional path to the pinned model to copy into the package. |
| `AERO_WHISPER_CLI_BUILD` | `shell.nix` build | Compile-time Nix-store path for `whisper-cli`, read by `option_env!` in `src/speech.rs`. |
