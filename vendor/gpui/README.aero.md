# Vendored gpui 0.2.2 (aero compatibility patch)

Source: crates.io `gpui` 0.2.2 (the exact version already pinned in
`Cargo.lock` and used by `gpui-component` 0.5.1).

- crates.io release: <https://crates.io/crates/gpui/0.2.2>
- Archive URL: <https://static.crates.io/crates/gpui/gpui-0.2.2.crate>
- Archive SHA-256:
  `979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707`
- Upstream repository: <https://github.com/zed-industries/zed> (`crates/gpui`)
- License: Apache-2.0 (`LICENSE-APACHE` retained from the archive; copyright
  2022 - 2025 Zed Industries, Inc.)

Only build inputs are kept (`src/`, `resources/`, `build.rs`, `Cargo.toml`,
`LICENSE-APACHE`, `README.md`); the upstream `examples/`, `tests/`, and docs
are omitted from this copy, along with registry metadata files such as
`Cargo.toml.orig`, `Cargo.lock`, and `.cargo_vcs_info.json`.

Changes relative to the crates.io archive are limited to:

- `src/window.rs`: `DispatchEventResult` made public (see below).
- `src/x11_input.rs` and `src/gpui.rs`: add the process-local `x11_input`
  observation hook (see below).
- `src/platform/linux/x11/client.rs`: call the observer immediately before
  and after GPUI delivers each XInput2 pointer event it already selected on
  its own window (button press/release, motion, enter/leave, hierarchy and
  device-changed). No input selection, grab, or event ordering changes.
- `src/taffy.rs`: add explicit `f32` suffixes to the two grid helper literals
  `0.0_f32` and `1.0_f32` (see below). No behavior or numeric value changes.
- `Cargo.toml`: the generated manifest is unchanged except that the
  `[[example]]` and `[[test]]` target entries for the omitted `examples/` and
  `tests/` files were removed. No dependency, feature, package metadata or
  version changes.
- `README.aero.md`: this provenance and patch note, added by aero.
- Omitted files: `examples/`, `tests/`, `docs/`, `Cargo.lock`, and
  `Cargo.toml.orig`; all other retained upstream files match the archive
  byte-for-byte apart from the files listed above and `Cargo.toml`.

## Why

`Window::dispatch_event` is declared `pub` in gpui 0.2.2 but returns
`DispatchEventResult`, which is `pub(crate)`. Rust rejects calling the method
from an external crate with `error: type gpui::window::DispatchEventResult is
private` (even when the return value is discarded). aero's native tablet
adapter needs to dispatch stylus frames as ordinary GPUI mouse events so pen
input reaches the canvas, drawing gestures, selection, and every UI control
(e.g. the Run button), not just a side-channel pressure value.

## Exact patch

`src/window.rs`: change `pub(crate) struct DispatchEventResult` to
`pub struct DispatchEventResult` and document the struct/fields (`gpui` has
`#![deny(missing_docs)]`). No behavior, layout, or API changes otherwise.

`Cargo.toml` (repo root) adds:

```toml
[patch.crates-io]
gpui = { path = "vendor/gpui" }
```

## Second patch: X11 input observation hook

GPUI 0.2.2's X11 backend delivers XInput2 pen events as ordinary mouse events
but drops the pressure valuator and source-device identity. aero's earlier X11
backend used a second connection and atomics, which raced GPUI's own delivery
(release reset pressure before `MouseUp`, eraser metadata arrived after press).

`src/x11_input.rs` defines a small public, process-local hook trait and event
descriptor. GPUI's X11 client invokes `before_event` immediately before
`Window::handle_input` (or the hover/scroll state update) and `after_event`
immediately after for the same XInput2 event; events are only those GPUI
already selected on its own window. aero's `src/tablet/x11.rs` registers the
hook on the foreground thread, so pressure/eraser state is updated
synchronously with the exact event being delivered. No global input selection,
pointer grab, extra event connection, or background thread is added. The
metadata-only connection used to query device axes never selects events.

## Third patch: explicit `f32` grid helper literals

`src/taffy.rs` line 312 (inside `to_grid_repeat`) called
`minmax(length(0.0), fr(1.0))`. Rust inferred those float literals as `f32`
via `float_literal_f32_fallback`, a future-incompatible warning (rustc issue
#154024) that failed strict `-D warnings` builds. Only those two literals were
changed to `0.0_f32` and `1.0_f32`; the helper parameter and result types and
resulting values are unchanged. No lint suppression, dependency, or behavior
change.

Remove these patches and the directory once gpui exposes
`DispatchEventResult`, an equivalent XInput2 observation hook and does not rely
on the fallback literals upstream.
