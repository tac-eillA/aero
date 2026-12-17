#!/bin/sh
# Install aero's user-local desktop integration without privileged operations.
# Owned files: the aero binary, its two icons, its .desktop launcher, and its
# third-party notices.
set -eu
umask 022

PROG=$(basename -- "$0")

usage() {
  cat <<EOF
Usage: $PROG [BINARY]

Install aero into a user-local prefix (default: \$HOME/.local):
  BINDIR/aero
  DATADIR/applications/aero.desktop
  DATADIR/icons/hicolor/scalable/apps/aero.svg
  DATADIR/icons/hicolor/256x256/apps/aero.png
  PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt

BINARY is the built release executable. If omitted, AERO_BIN is used, or the
script looks for target/release/aero.
(RELEASE_DIR overrides target/release; CARGO_TARGET_DIR is also honoured.)

Environment:
  PREFIX          Install prefix (default: \$HOME/.local)
  BINDIR          Binary directory (default: \$PREFIX/bin)
  DATADIR         Data directory (default: \$XDG_DATA_HOME or \$PREFIX/share)
  XDG_DATA_HOME   Data directory when DATADIR is unset
  DESTDIR         Optional staging root prepended to every installed path
  AERO_BIN        Release executable to install (positional BINARY wins)
  RELEASE_DIR     Directory containing the release build

Examples:
  cargo build --release && scripts/install-desktop.sh
  scripts/install-desktop.sh target/release/aero
  DESTDIR="\$PWD/pkg" PREFIX=/usr scripts/install-desktop.sh target/release/aero
  DESTDIR="\$PWD/pkg" PREFIX=/usr scripts/uninstall-desktop.sh

No sudo is used. Relative PREFIX, BINDIR, DATADIR and XDG_DATA_HOME values are
rejected, as are all parent (..) path components in every location variable.
DESTDIR may be relative or absolute and is stripped of trailing slashes.
Existing symlinks in staged destination paths are rejected, so with DESTDIR set
nothing is written outside the staging root.
EOF
}

die() {
  printf '%s: error: %s\n' "$PROG" "$*" >&2
  exit 1
}

reject_parent_components() {
  # reject_parent_components LABEL PATH -> exit if any component is '..'
  label=$1
  path=$2
  case "/$path/" in
    */../*)
      printf '%s: error: %s must not contain parent (..) path components: %s\n' "$PROG" "$label" "$path" >&2
      exit 2
      ;;
  esac
}

clean_abs() {
  # clean_abs LABEL PATH -> normalized absolute path, or exit with an error
  label=$1
  path=$2
  case "$path" in
    /*) ;;
    *) printf '%s: error: %s must be an absolute path: %s\n' "$PROG" "$label" "$path" >&2; exit 2 ;;
  esac
  reject_parent_components "$label" "$path"
  while [ "$path" != "/" ] && [ "${path%/}" != "$path" ]; do
    path=${path%/}
  done
  printf '%s' "$path"
}

clean_destdir() {
  # DESTDIR is a staging prefix, not an install location, so relative is fine.
  path=${1:-}
  [ -n "$path" ] || return 0
  reject_parent_components DESTDIR "$path"
  while [ "$path" != "/" ] && [ "${path%/}" != "$path" ]; do
    path=${path%/}
  done
  [ "$path" = "/" ] && path=""
  printf '%s' "$path"
}

check_staged_path() {
  # Fail if any existing component of REL under DESTDIR_ROOT is a symlink.
  label=$1
  rel=$2
  cur=$DESTDIR_ROOT
  rest=$rel
  while [ -n "$rest" ]; do
    case "$rest" in
      /*) rest=${rest#/}; continue ;;
    esac
    case "$rest" in
      */*) comp=${rest%%/*}; rest=${rest#*/} ;;
      *) comp=$rest; rest="" ;;
    esac
    [ -n "$comp" ] || continue
    cur="$cur/$comp"
    if [ -L "$cur" ]; then
      die "$label escapes DESTDIR via symlink: $cur"
    fi
  done
}

case "${1:-}" in
  -h|--help)
    usage
    exit 0
    ;;
esac
if [ "$#" -gt 1 ]; then
  usage >&2
  exit 2
fi

# Resolve the repository and inputs this script is allowed to install.
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)
SVG_SRC="$REPO_ROOT/assets/aero.svg"
PNG_SRC="$REPO_ROOT/assets/aero.png"
DESKTOP_SRC="$REPO_ROOT/packaging/aero.desktop"
NOTICES_SRC="$REPO_ROOT/packaging/THIRD_PARTY_NOTICES.txt"

BIN_SRC=${1:-${AERO_BIN:-}}
if [ -z "$BIN_SRC" ]; then
  if [ -n "${RELEASE_DIR:-}" ]; then
    RELEASE_DIR=${RELEASE_DIR%/}
  elif [ -n "${CARGO_TARGET_DIR:-}" ]; then
    RELEASE_DIR="${CARGO_TARGET_DIR%/}/release"
  else
    RELEASE_DIR="$REPO_ROOT/target/release"
  fi
  if [ -f "$RELEASE_DIR/aero" ] && [ -x "$RELEASE_DIR/aero" ]; then
    BIN_SRC="$RELEASE_DIR/aero"
  else
    printf '%s: error: no executable release binary found in %s\n' "$PROG" "$RELEASE_DIR" >&2
    printf 'Build it with "cargo build --release", or pass the binary explicitly:\n' >&2
    printf '  %s /path/to/aero\n' "$PROG" >&2
    exit 1
  fi
fi

# Resolve install locations. Everything defaults to the calling user's prefix.
if [ -z "${PREFIX:-}" ]; then
  [ -n "${HOME:-}" ] || die "HOME is unset; set PREFIX or HOME"
  PREFIX="$HOME/.local"
fi
PREFIX_DIR=$(clean_abs PREFIX "$PREFIX")
if [ "$PREFIX_DIR" = "/" ]; then
  DEFAULT_BIN="/bin"
  DEFAULT_DATA="/share"
else
  DEFAULT_BIN="$PREFIX_DIR/bin"
  DEFAULT_DATA="$PREFIX_DIR/share"
fi

if [ -n "${BINDIR:-}" ]; then
  BIN_DIR=$(clean_abs BINDIR "$BINDIR")
else
  BIN_DIR="$DEFAULT_BIN"
fi
if [ -n "${DATADIR:-}" ]; then
  DATA_DIR=$(clean_abs DATADIR "$DATADIR")
elif [ -n "${XDG_DATA_HOME:-}" ]; then
  DATA_DIR=$(clean_abs XDG_DATA_HOME "$XDG_DATA_HOME")
else
  DATA_DIR="$DEFAULT_DATA"
fi
DESTDIR_CLEAN=$(clean_destdir "${DESTDIR:-}")
BIN_REL="${BIN_DIR#/}/aero"
SVG_REL="${DATA_DIR#/}/icons/hicolor/scalable/apps/aero.svg"
PNG_REL="${DATA_DIR#/}/icons/hicolor/256x256/apps/aero.png"
DESKTOP_REL="${DATA_DIR#/}/applications/aero.desktop"
NOTICES_REL="${PREFIX_DIR#/}/share/doc/aero/THIRD_PARTY_NOTICES.txt"

# Preflight before touching any destination.
command -v install >/dev/null 2>&1 || die "the 'install' command is required"
[ -f "$BIN_SRC" ] || die "binary not found: $BIN_SRC"
[ -x "$BIN_SRC" ] || die "binary is not executable: $BIN_SRC"
[ -f "$SVG_SRC" ] || die "missing icon source: $SVG_SRC"
[ -f "$PNG_SRC" ] || die "missing icon source: $PNG_SRC"
[ -f "$DESKTOP_SRC" ] || die "missing launcher source: $DESKTOP_SRC"
[ -f "$NOTICES_SRC" ] || die "missing notices source: $NOTICES_SRC"

# Resolve the staging root and reject any symlink component in destinations
# before creating directories or writing files.
DESTDIR_ROOT=""
if [ -n "$DESTDIR_CLEAN" ]; then
  if [ -e "$DESTDIR_CLEAN" ] || [ -L "$DESTDIR_CLEAN" ]; then
    [ -d "$DESTDIR_CLEAN" ] || die "DESTDIR is not a directory: $DESTDIR_CLEAN"
  else
    install -d -m 0755 -- "$DESTDIR_CLEAN"
  fi
  DESTDIR_ROOT=$(CDPATH='' cd -- "$DESTDIR_CLEAN" && pwd -P)
  [ "$DESTDIR_ROOT" != "/" ] || die "DESTDIR must not resolve to the filesystem root"
  check_staged_path "binary destination" "$BIN_REL"
  check_staged_path "launcher destination" "$DESKTOP_REL"
  check_staged_path "SVG icon destination" "$SVG_REL"
  check_staged_path "PNG icon destination" "$PNG_REL"
  check_staged_path "notices destination" "$NOTICES_REL"
fi

BIN_DEST="${DESTDIR_ROOT}${BIN_DIR%/}/aero"
SVG_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/scalable/apps/aero.svg"
PNG_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/256x256/apps/aero.png"
DESKTOP_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/applications/aero.desktop"
NOTICES_DEST="${DESTDIR_ROOT}${PREFIX_DIR%/}/share/doc/aero/THIRD_PARTY_NOTICES.txt"

# Create only the directories owned by this integration.
install -d -m 0755 -- \
  "$(dirname -- "$BIN_DEST")" \
  "$(dirname -- "$SVG_DEST")" \
  "$(dirname -- "$PNG_DEST")" \
  "$(dirname -- "$DESKTOP_DEST")" \
  "$(dirname -- "$NOTICES_DEST")"

if [ -e "$BIN_DEST" ] && [ "$BIN_SRC" -ef "$BIN_DEST" ]; then
  printf '  keeping  %s (already the source binary)\n' "$BIN_DEST"
else
  install -m 0755 -- "$BIN_SRC" "$BIN_DEST"
fi
install -m 0644 -- "$SVG_SRC" "$SVG_DEST"
install -m 0644 -- "$PNG_SRC" "$PNG_DEST"
install -m 0644 -- "$DESKTOP_SRC" "$DESKTOP_DEST"
install -m 0644 -- "$NOTICES_SRC" "$NOTICES_DEST"

printf 'Installed aero desktop integration:\n'
printf '  binary   %s -> %s\n' "$BIN_SRC" "$BIN_DEST"
printf '  icon     %s\n' "$SVG_DEST"
printf '  icon     %s\n' "$PNG_DEST"
printf '  launcher %s\n' "$DESKTOP_DEST"
printf '  notices  %s\n' "$NOTICES_DEST"

if [ -n "$DESTDIR_CLEAN" ]; then
  printf 'Staged under DESTDIR=%s; nothing was written outside the staging root.\n' "$DESTDIR_CLEAN"
else
  case ":${PATH:-}:" in
    *":$BIN_DIR:"*) ;;
    *) printf 'Note: %s is not on PATH; add it so Exec=aero can find the app.\n' "$BIN_DIR" ;;
  esac
  printf 'The launcher may take a moment to appear in desktop menus.\n'
fi
