# aero desktop packaging

Assets and native packaging for **aero** on Linux, macOS and Windows. The
packaging scripts are Nix-free: they consume an already-built release binary
from `target/release/aero` (or `aero.exe`). Native build prerequisites are in
[`SETUP.md`](../SETUP.md).

| Path | Purpose |
| --- | --- |
| `assets/aero.svg` | Master vector app icon. |
| `assets/aero.png` | 256x256 RGBA PNG rendered from `assets/aero.svg`. |
| `packaging/aero.desktop` | Freedesktop launcher with `Name=aero`, `Exec=aero`, `Icon=aero` and `StartupWMClass=aero`. |
| `packaging/macos/Info.plist` | macOS bundle metadata: `dev.aero.app`, `aero`, `aero.icns`, microphone usage description, app category and `NSPrincipalClass`. |
| `packaging/macos/aero.entitlements` | Hardened-runtime audio input entitlement (`com.apple.security.device.audio-input`). |
| `packaging/THIRD_PARTY_NOTICES.txt` | Third-party notices and license texts for linked gpui, GPUI-component and vendored xattr, Lucide and Feather icon geometry (including bundled assets and local variants), plus the MIT license for an optionally bundled `whisper.cpp` runtime. |
| `scripts/package-macos.sh` | Builds `dist/aero.app`, its `.icns` from `assets/aero.png`, optional bundled `whisper-cli` + dylibs, optional pinned model, and ad hoc signs it. |
| `scripts/package-windows.ps1` | Builds a portable Windows app directory and `.zip`, with optional bundled `whisper-cli.exe` + allowlisted whisper/ggml CPU DLLs and optional pinned model. |
| `scripts/install-desktop.sh` | Idempotent user-local Linux installer for the release binary, icons, launcher and third-party notices. |
| `scripts/uninstall-desktop.sh` | Idempotent remover for exactly those installed Linux files, including the managed notices file. |
| `scripts/check-linux-packaging.sh` | Disposable Linux smoke and staging containment checks for both desktop scripts, including notice placement, contents and preservation of unrelated files. |

## Linux desktop integration

Build the release binary with your native prerequisites from
[`SETUP.md`](../SETUP.md) (or inside `nix-shell`):

```sh
cargo build --release --locked
scripts/install-desktop.sh
```

Regenerate the PNG after editing the SVG:

```sh
rsvg-convert -w 256 -h 256 -o assets/aero.png assets/aero.svg
```

The installer looks for `target/release/aero`. You can also pass the executable
path or set `AERO_BIN`. No `sudo` is used. The default installed layout is:

```text
~/.local/bin/aero
${XDG_DATA_HOME:-~/.local/share}/applications/aero.desktop
${XDG_DATA_HOME:-~/.local/share}/icons/hicolor/scalable/apps/aero.svg
${XDG_DATA_HOME:-~/.local/share}/icons/hicolor/256x256/apps/aero.png
${PREFIX}/share/doc/aero/THIRD_PARTY_NOTICES.txt
```

With the default `PREFIX=$HOME/.local`, the notices file is installed at
`~/.local/share/doc/aero/THIRD_PARTY_NOTICES.txt`. The notices path follows
`PREFIX` (and `DESTDIR` when staging), independent of `DATADIR` and
`XDG_DATA_HOME`; a `PREFIX=/usr` install places it at
`/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt`.

Keep the binary directory on `PATH` so `Exec=aero` can launch the app. Remove
the installed binary, launcher, icons and notices with:

```sh
scripts/uninstall-desktop.sh
```

Uninstall removes only those five files and prunes empty launcher, icon and
documentation directories with `rmdir`, leaving unrelated files untouched.
Both scripts accept `--help`.

If the release binary was built in `nix-shell`, the installed copy keeps its
Nix-store RUNPATH entries and the compile-time `AERO_WHISPER_CLI_BUILD` path to
`whisper-cli`. The desktop scripts do not create a Nix GC root; if those store
paths are later garbage-collected, the copied ELF or baked-in Whisper CLI can
lose dependencies. Keep the needed store paths alive locally (for example with
a local GC root) or use a native distro build. No global Nix configuration is
changed.

### Linux variables

Use the same location variables for install and uninstall.

| Variable | Default | Notes |
| --- | --- | --- |
| `PREFIX` | `$HOME/.local` | Must be absolute; no `..` components. |
| `BINDIR` | `$PREFIX/bin` | Overrides the binary directory; no `..` components. |
| `DATADIR` | `$XDG_DATA_HOME` or `$PREFIX/share` | Must be absolute; no `..` components. |
| `XDG_DATA_HOME` | unset | Used when `DATADIR` is unset; must be absolute with no `..` components. |
| `DESTDIR` | empty | Staging root prepended to every destination path; relative or absolute, no `..` components. |
| `AERO_BIN` | unset | Installer only. Release executable to install. |
| `RELEASE_DIR` | `target/release` | Installer only. Directory containing `aero`. |

Invalid configuration, a missing or non-executable binary, and extra arguments
exit non-zero before anything is written. `CARGO_TARGET_DIR` is honoured when
`RELEASE_DIR` is unset. Every location variable rejects parent (`..`) path
components. With `DESTDIR` set, existing symlink components in staged
destination paths are rejected, so install writes nothing outside the staging
root and uninstall preflights all paths before removing anything. Uninstall
only unlinks a final file symlink without following it and still leaves
unrelated files untouched.

### Linux staging and temporary installs

Pass the same variables to install and uninstall:

```sh
# Package-style staging under ./pkg
DESTDIR="$PWD/pkg" PREFIX=/usr scripts/install-desktop.sh target/release/aero
DESTDIR="$PWD/pkg" PREFIX=/usr scripts/uninstall-desktop.sh

# Isolated prefix and data directory, no writes to $HOME
PREFIX=/tmp/aero-prefix XDG_DATA_HOME=/tmp/aero-data \
  scripts/install-desktop.sh target/release/aero
PREFIX=/tmp/aero-prefix XDG_DATA_HOME=/tmp/aero-data \
  scripts/uninstall-desktop.sh
```

Run the disposable smoke and containment checks (staged install/uninstall,
notices contents and placement, unrelated-file guard, spaces in prefix and
staging paths, parent-component and `DESTDIR` symlink rejection) after
building:

```sh
scripts/check-linux-packaging.sh target/release/aero
```

Linux microphone capture uses `pw-record` (PipeWire), `parec` (PulseAudio) or
`arecord` (ALSA) from `PATH`. Local speech also needs `whisper-cli` on `PATH`
or `AERO_WHISPER_CLI`; see [`SETUP.md`](../SETUP.md#offline-local-speech).
Runtime prerequisites for Wayland/X11, Vulkan, fonts and native file-dialog
portals are listed under
[Runtime on Linux (Wayland or X11)](../SETUP.md#runtime-on-linux-wayland-or-x11).

## macOS `.app` bundle

Run on macOS after building a native release binary:

```sh
cargo build --release --locked
scripts/package-macos.sh
```

Output: `dist/aero.app`

```text
dist/aero.app/Contents/Info.plist
dist/aero.app/Contents/PkgInfo
dist/aero.app/Contents/MacOS/aero
dist/aero.app/Contents/Resources/aero.icns
dist/aero.app/Contents/Resources/THIRD_PARTY_NOTICES.txt
dist/aero.app/Contents/Helpers/whisper-cli          # when bundled
dist/aero.app/Contents/Helpers/*.dylib              # when bundled
dist/aero.app/Contents/Helpers/libggml-*            # ggml backend modules when bundled
dist/aero.app/Contents/Resources/models/ggml-large-v3-turbo-q5_0.bin  # when bundled
```

Requirements: macOS with full Xcode (GPUI 0.2.2 compiles Metal shaders with
`xcrun metal`/`metallib`) and the Xcode command line tools used by the script
(`codesign`, `iconutil`, `install_name_tool`, `otool`, `plutil`, `sips`). The
script packages the host architecture (arm64 or x86_64); CI builds and tests
both native macOS architectures.

`Info.plist` is generated from `packaging/macos/Info.plist` with the version
from `Cargo.toml` substituted for `@VERSION@`. It sets:

- `CFBundleIdentifier` = `dev.aero.app`, `CFBundleExecutable` = `aero`,
  `CFBundlePackageType` = `APPL`, `CFBundleIconFile` = `aero.icns`
- `LSApplicationCategoryType` = `public.app-category.developer-tools`
- `NSPrincipalClass` = `NSApplication`, `LSMinimumSystemVersion` = `10.15.7`
- `NSMicrophoneUsageDescription` so macOS can ask for microphone access for
  local dictation

The icon is a real `.icns` built with `sips` and `iconutil` from
`assets/aero.png` (the 512/1024 entries are upscaled from the 256x256 master).
Pass `AERO_ICNS` to use a prebuilt icon instead.

After all files are copied and relocated, every nested `whisper-cli`, dylib and
ggml backend module is signed and verified first, then the app is signed with
the hardened runtime, the `packaging/macos/aero.entitlements` file
(`com.apple.security.device.audio-input`) and an ad hoc identity (`codesign
--force --options runtime --entitlements ... --sign -`). The script verifies
nested items with `codesign --verify --strict` and the bundle with
`codesign --verify --deep --strict`. No Developer ID, notarization or network
access is used. A downloaded ad hoc signed app is not notarized and may need
Finder's **Open** (right-click) on first launch. Set `CODESIGN_IDENTITY` to
sign with a local identity instead of `-`.

At the final swap, the new bundle is staged inside `DIST_DIR`, any existing
`aero.app` (including a symlink) is moved into a hidden backup directory there,
and the new bundle is moved into place. If the swap fails, the previous bundle
is restored; on success the backup is removed. Unrelated folders, files and
symlinks in `DIST_DIR` are never removed or followed.

| Variable | Default | Notes |
| --- | --- | --- |
| `DIST_DIR` | `<repo>/dist` | Output directory; an existing `aero.app` is backed up and replaced from the same-filesystem staging directory, with rollback on failure. |
| `AERO_BIN` | unset | Release executable to bundle; positional `BINARY` wins. |
| `RELEASE_DIR` | `target/release` | Directory containing `aero`. |
| `CARGO_TARGET_DIR` | unset | Used as `<dir>/release` when `RELEASE_DIR` is unset. |
| `AERO_VERSION` | `Cargo.toml` version | Substituted for `@VERSION@` in `Info.plist`. |
| `AERO_ICNS` | generated from `assets/aero.png` | Optional prebuilt `.icns`. |
| `AERO_BUNDLE_WHISPER` | `auto` | `auto` bundles `whisper-cli` when found, `1` requires it, `0` skips all Whisper resolution/inspection and tools. |
| `AERO_WHISPER_CLI` | `whisper-cli` on `PATH` | `whisper-cli` to bundle. |
| `AERO_GGML_BACKEND_DIR` | autodetected | Optional override directory containing `ggml` dynamic backend modules (`libggml-*.so`/`.dylib`) for `GGML_BACKEND_DL` builds. |
| `AERO_BUNDLE_MODEL` | unset | Optional pinned model file to bundle (size and SHA-256 checked; fails closed if neither `shasum` nor `sha256sum` is available). |
| `CODESIGN_IDENTITY` | `-` | Passed to `codesign --sign`; the app is signed with the hardened runtime and audio-input entitlement. |

### Bundling whisper.cpp on macOS

With `AERO_BUNDLE_WHISPER=auto` (the default), the script uses
`AERO_WHISPER_CLI` or `whisper-cli` from `PATH` (for example from
`brew install whisper-cpp`) and copies it to `Contents/Helpers/whisper-cli`,
which the app's runtime discovery checks. `AERO_BUNDLE_WHISPER=0` skips all
Whisper resolution and inspection: it does not read `AERO_WHISPER_CLI` or
`PATH`, does not invoke `otool`/`install_name_tool`/`strings`, and leaves
`whisper-cli` out of the bundle, so CI smoke builds work without a local
Whisper installation.

For a bundled helper the script builds and verifies a closed offline runtime;
it never silently emits a helper with unresolved or runtime-missing libraries:

- `otool -L` dependencies are parsed preserving spaces in absolute and
  `@rpath`/`@loader_path`/`@executable_path` paths. Every non-system dylib is
  copied to `Contents/Helpers/` and the referencing file is rewritten with
  `install_name_tool` to `@loader_path/<basename>`. Unresolved non-system
  dependencies and basename collisions between different source libraries are
  hard errors. System libraries (`/usr/lib`, `/System/Library`,
  `/Library/Apple`) are not copied.
- Homebrew's `whisper-cpp` links a shared `ggml` built with
  `GGML_BACKEND_DL=ON`/`GGML_BACKEND_DIR=.../libexec`; it loads
  `libggml-{cpu,metal,blas}*.so`/`.dylib` backend modules at runtime rather
  than through `otool -L`. The script detects that shared `ggml` without a
  linked `libggml-cpu*` dylib, locates the backend module directory (from
  embedded `GGML_BACKEND_DIR` strings, `LC_RPATH`, the sibling `libexec`
  layout, or `AERO_GGML_BACKEND_DIR`), requires a CPU module, copies every
  `libggml-*` module beside the helper, and resolves the modules' own
  non-system dependencies the same way. If no module directory with a CPU
  module is found, packaging fails instead of producing a broken helper.
- All `LC_RPATH` entries are deleted after relocation, and the baked
  build-machine `GGML_BACKEND_DIR` path is neutralized so the loader cannot
  silently prefer Homebrew's `libexec` over the bundled modules. The final
  graph is checked again: only system deps or `@loader_path/<sibling>` inside
  `Contents/Helpers` are allowed, and no `LC_RPATH` may remain. Nested files
  are then signed, the app is signed, and a capability check runs the signed
  helper (`--help`) plus a clean-environment probe whose
  `DYLD_PRINT_LIBRARIES` trace must show the bundled `libggml-cpu*` module
  loading from `Contents/Helpers` (not the original build path).
- A statically linked, self-contained `whisper-cli` with only system dylibs is
  accepted as-is. For a reproducible static fallback (CPU-only, no external
  modules):

  ```sh
  git clone --branch v1.9.6 --depth 1 https://github.com/ggml-org/whisper.cpp
  cmake -S whisper.cpp -B whisper.cpp/build-static \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=OFF \
    -DGGML_BACKEND_DL=OFF \
    -DGGML_METAL=OFF \
    -DGGML_BLAS=OFF \
    -DGGML_OPENMP=OFF \
    -DGGML_NATIVE=OFF \
    -DWHISPER_BUILD_TESTS=OFF \
    -DWHISPER_BUILD_SERVER=OFF
  cmake --build whisper.cpp/build-static --target whisper-cli --config Release -j
  AERO_WHISPER_CLI="$PWD/whisper.cpp/build-static/bin/whisper-cli" \
    scripts/package-macos.sh
  ```

  Verify with `otool -L` that the binary references only `/usr/lib` and
  `/System/Library` libraries; the packager also verifies this and checks the
  signed helper before emitting the app.

`Contents/Resources/THIRD_PARTY_NOTICES.txt` carries the notices and license
texts for linked gpui 0.2.2 (Apache-2.0, vendored compatibility patch) and
GPUI-component 0.5.1 (Apache-2.0, including `gpui-component-assets`), Lucide
(ISC and Feather-derived MIT) and Feather (MIT) icon geometry in the bundled
assets and local icon variants, the vendored xattr 0.2.3 transitive
dependency (MIT OR Apache-2.0), and the whisper.cpp MIT notice; when Whisper is bundled the packager appends
`packaging/macos/GGML_LICENSE.txt` for ggml (including its dynamic backend
modules). Review the licenses of any other bundled dylibs before
redistributing.

`AERO_BUNDLE_MODEL` optionally copies the pinned
`ggml-large-v3-turbo-q5_0.bin` (574,041,195 bytes, SHA-256
`394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2`) to
`Contents/Resources/models/`. The script does not download it. Size and SHA-256
are always verified; if neither `shasum` nor `sha256sum` is available the
packager fails closed instead of skipping verification. Without the bundled
model, aero keeps state and downloads the model under
`~/Library/Application Support/aero/models/`.

## Windows portable app directory and zip

Run in PowerShell after building the release executable with the MSVC
toolchain. Release builds compile GPUI's HLSL shaders with `fxc.exe` from the
Windows 11 SDK; if it is not on `PATH` and not in GPUI's hard-coded SDK path,
set `GPUI_FXC_PATH` to your `x64\fxc.exe` (see [`SETUP.md`](../SETUP.md#windows-msvc)):

```powershell
cargo build --release --locked
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1
```

`pwsh -File scripts\package-windows.ps1` works too. For a headless/CI package
without speech bundling, run:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 -BundleWhisper 0
```

Output:

```text
dist\aero-0.1.0-windows-x64\
  aero.exe
  THIRD_PARTY_NOTICES.txt
  whisper\whisper-cli.exe                         # when bundled
  whisper\*.dll                                   # allowlisted CPU DLLs, when bundled
  models\ggml-large-v3-turbo-q5_0.bin             # when -WhisperModel is supplied
dist\aero-0.1.0-windows-x64.zip
```

**Runtime prerequisite.** `aero.exe` (and any MSVC-built `whisper-cli.exe`)
dynamically links the MSVC runtime (`VCRUNTIME140*.dll` / `MSVCP140*.dll`).
The target Windows 10/11 x64 PC must have the matching **Microsoft Visual C++
2015–2022 Redistributable (x64)** installed before launch:
[official x64 installer](https://aka.ms/vs/17/release/vc_redist.x64.exe)
([Microsoft documentation](https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist)).
The packager does not copy MSVC runtime DLLs, bundle an installer, or run any
global installer; it inspects `aero.exe`'s PE imports, reports this prerequisite
when the release runtime imports are present, fails if those imports cannot be
inspected, and rejects debug MSVC runtime libraries (including
`ucrtbased.dll`, `concrt140d.dll` and `vccorlib140d.dll`) in `aero.exe` and in
every allowlisted Whisper DLL import closure before classifying imports as
Windows system DLLs.

The script builds in a unique temporary sibling directory and zip inside
`DIST_DIR` (default `<repo>\dist`), validates the staged tree and zip payload,
and only then replaces the previous package folder and zip. On any error the
previous package stays intact and only paths created by that run are removed.
Windows system directories and reparse points are excluded, and PE import DLL
names are checked against path traversal. It needs Windows PowerShell 5.1 or
later; no code-signing certificate is used, so a downloaded exe may show a
SmartScreen prompt.

| Parameter | Environment fallback | Default | Notes |
| --- | --- | --- | --- |
| `-Binary` (positional) | `AERO_BIN` | `target\release\aero.exe` | Release exe; `RELEASE_DIR` and `CARGO_TARGET_DIR` are honoured. |
| `-OutDir` | `DIST_DIR` | `<repo>\dist` | Output directory. |
| `-Version` | `AERO_VERSION` | `Cargo.toml` version | Used in the folder and zip names. |
| `-Arch` | unset | `x64` | Architecture label for file names. |
| `-WhisperCli` | `AERO_WHISPER_CLI` | `whisper-cli.exe` on `PATH` | Installed CLI to bundle. |
| `-WhisperLibDir` | unset | unset | Extra directory searched for allowlisted whisper/ggml CPU DLLs (never bulk-copied). |
| `-BundleWhisper` | `AERO_BUNDLE_WHISPER` | `auto` | `auto` bundles when found, `1` requires it, `0` skips all Whisper CLI/library resolution and validation (including nonexistent `-WhisperCli` or `AERO_WHISPER_CLI`) and omits `whisper\`. |
| `-WhisperModel` | `AERO_BUNDLE_MODEL` | unset | Optional pinned model file to copy into `models\`. |

Example with an explicit Whisper runtime and offline model:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1 `
  -WhisperCli C:\tools\whisper.cpp\whisper-cli.exe `
  -WhisperModel C:\models\ggml-large-v3-turbo-q5_0.bin `
  -OutDir C:\tmp\aero-dist
```

### Bundling whisper.cpp on Windows

The runtime looks for `whisper-cli.exe` beside `aero.exe`, in `bin\`,
`resources\` or `whisper\`. The packager places it in `whisper\` with only the
allowlisted `whisper`/`ggml` CPU runtime DLLs it needs, which Windows loads
from the executable's own directory.

The packager parses the PE imports (including delay imports) of
`whisper-cli.exe` and every copied DLL, and recursively resolves dependencies.
Only these DLL basenames are allowed:

- `whisper.dll`, `ggml.dll`, `ggml-base.dll`, `ggml-cpu.dll`, `ggml-blas.dll`
- `ggml-cpu-*.dll` CPU backend/ISA variants (for example `ggml-cpu-avx2.dll`)

Search order is `-WhisperLibDir` first, then the directory containing
`whisper-cli.exe`, unless that directory is a Windows system directory or a
reparse point. Reparse-point DLLs are skipped. Unrelated or non-allowlisted
DLLs in those directories (including GPU backends such as `ggml-vulkan.dll`
and arbitrary files) are not copied. Allowlisted CPU backend DLLs present in
the search directories are also included as a fallback for backends that ggml
loads dynamically without listing them in an import table, and their imports
are validated too. Any other non-system, non-VC-runtime import fails packaging
rather than copying an unexpected DLL. Debug MSVC runtime imports (for example
`ucrtbased.dll`, `vcruntime140d.dll`, `msvcp140d.dll`, `concrt140d.dll`,
`vccorlib140d.dll` or `mfc140ud.dll`) are rejected explicitly before the
Windows system list is consulted, including in
the recursive allowlisted DLL closure; `ucrtbased.dll` is not treated as a
system DLL.

Windows system DLLs and Microsoft Visual C++ runtime DLLs
(`vcruntime140*.dll`, `msvcp140*.dll`, and similar) are never copied. An
MSVC-built `whisper-cli.exe` has the same **Microsoft Visual C++ 2015–2022
Redistributable (x64)** prerequisite as `aero.exe` above; install
Microsoft's official redistributable rather than copying runtime DLLs. A
statically linked `whisper-cli.exe` needs no DLLs. GPU backends
(CUDA/Vulkan/etc.) and other third-party DLLs such as OpenBLAS are not
bundled automatically; use a CPU build or provision unsupported DLLs yourself
outside this packager.

Focused packaging tests use mocked tools and synthetic fixtures in temporary
directories and never touch repository `dist` output. They cover the Windows
uninspectable-PE/debug-runtime rejections (`ucrtbased.dll` in `aero.exe` and
nested imports, `concrt140d.dll` and `vccorlib140d.dll`), `-BundleWhisper 0`
skipping nonexistent Whisper paths, and injected
move/swap failures that preserve the previous package directory and zip with
no stray staging output. Pinned-model success and SHA-256 mismatch are tested
against isolated temporary packager copies that replace only the pinned
length/hash with tiny fixtures, leaving production constants untouched; no
real model is fetched or distributed. The macOS suite also covers swap
rollback and the model SHA-256 fail-closed case:

```sh
bash scripts/test-package-macos.sh
```

CI runs the Windows suite with both `pwsh` (PowerShell 7) and Windows
PowerShell 5.1:

```powershell
pwsh -NoProfile -NonInteractive -File tests\package-windows.Tests.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File tests\package-windows.Tests.ps1
```

`tests/package-windows.Tests.ps1` requires PowerShell 5.1 or later and avoids
PowerShell 7-only syntax and APIs.

`-WhisperModel` copies the pinned model to `models\` only after checking the
exact size and SHA-256 listed above. Without it, copy the model to
`%LOCALAPPDATA%\aero\models\ggml-large-v3-turbo-q5_0.bin` for an offline
target (or let aero download it). State, settings and models live under
`%LOCALAPPDATA%\aero\` on Windows.

## Icon attribution and notices

`assets/icons/aero-*.svg` contains Aero's local glyphs; the 24 remaining icon
mappings come from `gpui-component-assets` 0.5.1, whose bundled SVGs carry
Lucide class names. To avoid under-attributing the local set,
`packaging/THIRD_PARTY_NOTICES.txt` covers all local SVG files under
`assets/icons/` conservatively under the Lucide and Feather notices, and
identifies the known correspondences: `aero-link` and `aero-paperclip`
reproduce Feather geometry; `aero-download`, `aero-image`, `aero-lock`,
`aero-mic`, `aero-save` and `aero-trash` adapt or reproduce Feather/Lucide
geometry; and `aero-eraser`, `aero-file-plus`, `aero-history` and
`aero-keyboard` adapt Lucide geometry. The notice includes the complete Lucide
ISC/Feather-derived MIT and Feather MIT license texts, with upstream source
and license URLs.

## Third-party speech runtime and licenses

The packagers never download `whisper-cli` or a model. They only bundle a
locally installed `whisper-cli` when one is found or passed explicitly, and
`packaging/THIRD_PARTY_NOTICES.txt` (including the linked gpui, GPUI-component
and vendored xattr notices and license texts, the Lucide and Feather icon
notices, plus the whisper.cpp MIT license) is copied into every macOS and
Windows package and installed by the Linux desktop installer at
`$PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt`. Review that notice and the
licenses of any bundled dylibs, DLLs or the optional Whisper model before
redistributing a package. aero's own `Cargo.toml` does not assert a license;
these notices do not impose a license on aero or your own project.
