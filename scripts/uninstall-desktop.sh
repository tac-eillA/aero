#!/bin/sh
# Remove exactly the files installed by install-desktop.sh, plus empty icon,
# launcher and documentation dirs. No privileged operations and no recursive
# deletion.
set -eu
umask 022

PROG=$(basename -- "$0")

usage() {
  cat <<EOF
Usage: $PROG

Remove aero's user-local desktop integration:
  BINDIR/aero
  DATADIR/applications/aero.desktop
  DATADIR/icons/hicolor/scalable/apps/aero.svg
  DATADIR/icons/hicolor/256x256/apps/aero.png
  PREFIX/share/doc/aero/THIRD_PARTY_NOTICES.txt

Environment (use the same values as install-desktop.sh):
  PREFIX          Install prefix (default: \$HOME/.local)
  BINDIR          Binary directory (default: \$PREFIX/bin)
  DATADIR         Data directory (default: \$XDG_DATA_HOME or \$PREFIX/share)
  XDG_DATA_HOME   Data directory when DATADIR is unset
  DESTDIR         Optional staging root prepended to every removed path
                  (no .. components; existing staged symlink dirs are rejected)

Examples:
  scripts/uninstall-desktop.sh
  DESTDIR="\$PWD/pkg" PREFIX=/usr scripts/uninstall-desktop.sh

Only the five named files are removed. Empty launcher, icon and documentation
directories are pruned with rmdir; non-empty directories and unrelated files
are untouched. No sudo is used.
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

check_staged_parents() {
  # Validate ancestor directories of REL, allowing REL itself to be a symlink
  # so uninstall can remove the link without touching its target.
  label=$1
  rel=$2
  case "$rel" in
    */*) parent_rel=${rel%/*} ;;
    *) parent_rel="" ;;
  esac
  [ -n "$parent_rel" ] || return 0
  check_staged_path "$label" "$parent_rel"
}

case "${1:-}" in
  -h|--help)
    usage
    exit 0
    ;;
esac
if [ "$#" -gt 0 ]; then
  usage >&2
  exit 2
fi

# Resolve destinations with the same rules as install-desktop.sh.
if [ -z "${PREFIX:-}" ]; then
  if [ -z "${HOME:-}" ]; then
    printf '%s: error: HOME is unset; set PREFIX or HOME\n' "$PROG" >&2
    exit 1
  fi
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
DOCS_REL="${PREFIX_DIR#/}/share/doc/aero"

DESTDIR_ROOT=""
if [ -n "$DESTDIR_CLEAN" ]; then
  if [ -e "$DESTDIR_CLEAN" ] || [ -L "$DESTDIR_CLEAN" ]; then
    [ -d "$DESTDIR_CLEAN" ] || die "DESTDIR is not a directory: $DESTDIR_CLEAN"
    DESTDIR_ROOT=$(CDPATH='' cd -- "$DESTDIR_CLEAN" && pwd -P)
    [ "$DESTDIR_ROOT" != "/" ] || die "DESTDIR must not resolve to the filesystem root"
  else
    DESTDIR_ROOT="$DESTDIR_CLEAN"
  fi
fi

BIN_DEST="${DESTDIR_ROOT}${BIN_DIR%/}/aero"
SVG_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/scalable/apps/aero.svg"
PNG_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/256x256/apps/aero.png"
DESKTOP_DEST="${DESTDIR_ROOT}${DATA_DIR%/}/applications/aero.desktop"
NOTICES_DEST="${DESTDIR_ROOT}${PREFIX_DIR%/}/share/doc/aero/THIRD_PARTY_NOTICES.txt"

remove_file() {
  path=$1
  if [ -e "$path" ] || [ -L "$path" ]; then
    rm -f -- "$path"
    printf '  removed  %s\n' "$path"
  else
    printf '  absent   %s\n' "$path"
  fi
}

prune_empty_dir() {
  path=$1
  [ -d "$path" ] || return 0
  if rmdir -- "$path" 2>/dev/null; then
    printf '  rmdir    %s\n' "$path"
  fi
}

command -v rm >/dev/null 2>&1 || {
  printf '%s: error: the rm command is required\n' "$PROG" >&2
  exit 1
}

# Preflight every staged path before removing anything. Final file symlinks are
# safe to unlink, but ancestor directory symlinks inside DESTDIR are rejected.
if [ -n "$DESTDIR_ROOT" ]; then
  check_staged_parents "binary" "$BIN_REL"
  check_staged_parents "launcher" "$DESKTOP_REL"
  check_staged_parents "SVG icon" "$SVG_REL"
  check_staged_parents "PNG icon" "$PNG_REL"
  check_staged_parents "notices" "$NOTICES_REL"
  check_staged_path "applications directory" "${DATA_DIR#/}/applications"
  check_staged_path "SVG icon directory" "${DATA_DIR#/}/icons/hicolor/scalable/apps"
  check_staged_path "scalable icon directory" "${DATA_DIR#/}/icons/hicolor/scalable"
  check_staged_path "PNG icon directory" "${DATA_DIR#/}/icons/hicolor/256x256/apps"
  check_staged_path "256x256 icon directory" "${DATA_DIR#/}/icons/hicolor/256x256"
  check_staged_path "hicolor icon directory" "${DATA_DIR#/}/icons/hicolor"
  check_staged_path "documentation directory" "$DOCS_REL"
  check_staged_path "share/doc directory" "${PREFIX_DIR#/}/share/doc"
fi

printf 'Removing aero desktop integration:\n'
remove_file "$BIN_DEST"
remove_file "$SVG_DEST"
remove_file "$PNG_DEST"
remove_file "$DESKTOP_DEST"
remove_file "$NOTICES_DEST"

# Prune only directories that are now empty; rmdir never removes other files.
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/applications"
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/scalable/apps"
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/scalable"
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/256x256/apps"
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor/256x256"
prune_empty_dir "${DESTDIR_ROOT}${DATA_DIR%/}/icons/hicolor"
prune_empty_dir "${DESTDIR_ROOT}${PREFIX_DIR%/}/share/doc/aero"
prune_empty_dir "${DESTDIR_ROOT}${PREFIX_DIR%/}/share/doc"

printf 'Uninstall complete.\n'
