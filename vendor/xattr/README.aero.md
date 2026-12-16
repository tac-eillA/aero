# Vendored `xattr` 0.2.3 (patched)

## Provenance and license

- Upstream crate: `xattr` 0.2.3 from crates.io
  (<https://crates.io/crates/xattr/0.2.3>, repository
  <https://github.com/Stebalien/xattr>, author Steven Allen).
- Crate archive checksum (sha256):
  `6d1526bbe5aaeb5eb06885f4d987bcdfa5e23187055de9b83fe00156a821fabc`
- License: MIT OR Apache-2.0, as declared by upstream. The unmodified license
  texts are retained in `LICENSE-MIT` and `LICENSE-APACHE`.
- The vendored source is the crates.io archive; the only source change is the
  Linux/Android `ENOATTR` handling in `src/sys/mod.rs` plus documentation
  (`README.aero.md`, and the comment referencing it).

## Patch

`gpui 0.2.2 -> gpui_http_client 0.2.2 -> zed-async-tar 0.5.0-zed -> xattr 0.2.3`
requires `xattr ^0.2`. `xattr 0.2.3` references `libc::ENOATTR` on Linux, but
`libc` 0.2.190+ removed that deprecated alias (it equals `ENODATA`), so the build
fails with `E0425: cannot find value ENOATTR in crate libc`.

The patch makes `ENOATTR` resolve to `libc::ENODATA` on Linux/Android while all
other platforms keep `libc::ENOATTR`.

Wired in through `[patch.crates-io]` in `Cargo.toml`:

```toml
[patch.crates-io]
xattr = { path = "vendor/xattr" }
```

Keep this directory while the project depends on gpui 0.2.2 and libc >= 0.2.190.
