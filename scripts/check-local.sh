#!/bin/sh
# Local verification gate matching CI: locked check, release build and tests.
# On NixOS (or any host with nix-shell and shell.nix) it runs inside the
# project shell; elsewhere, or with AERO_NO_NIX=1, it runs cargo directly.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
cd "$SCRIPT_DIR/.."

GATE='cargo check --locked --all-targets && cargo build --release --locked && cargo test --locked'

if [ "${AERO_NO_NIX:-0}" != "1" ] && [ -z "${IN_NIX_SHELL:-}" ] && [ -f shell.nix ] && command -v nix-shell >/dev/null 2>&1; then
  exec nix-shell --run "$GATE"
fi

cargo check --locked --all-targets
cargo build --release --locked
cargo test --locked
