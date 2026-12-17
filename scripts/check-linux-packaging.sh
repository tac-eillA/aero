#!/bin/sh
# Linux packaging smoke and containment checks for install/uninstall-desktop.sh.
# Uses disposable temporary directories only; never touches $HOME or a real prefix.
set -eu
umask 022

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)
INSTALL="$SCRIPT_DIR/install-desktop.sh"
UNINSTALL="$SCRIPT_DIR/uninstall-desktop.sh"
NOTICES_SRC="$REPO_ROOT/packaging/THIRD_PARTY_NOTICES.txt"

if [ "$#" -gt 1 ]; then
  printf 'Usage: %s [BINARY]\n' "$(basename -- "$0")" >&2
  exit 2
fi
BIN=${1:-"$REPO_ROOT/target/release/aero"}
if [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
  printf 'error: release binary not found or not executable: %s\n' "$BIN" >&2
  printf 'Build it with "cargo build --release --locked", or pass a binary path.\n' >&2
  exit 1
fi
case "$BIN" in
  /*) ;;
  *) BIN="$(pwd -P)/$BIN" ;;
esac

unset PREFIX BINDIR DATADIR XDG_DATA_HOME DESTDIR AERO_BIN RELEASE_DIR CARGO_TARGET_DIR

TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/aero-linux-check.XXXXXX")
cleanup() {
  rm -rf -- "$TMP_ROOT"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

expect_fail() {
  desc=$1
  pattern=$2
  shift 2
  if "$@" >"$TMP_ROOT/out.log" 2>"$TMP_ROOT/err.log"; then
    printf 'FAIL: %s: expected failure but command succeeded\n' "$desc" >&2
    sed 's/^/  /' "$TMP_ROOT/out.log" >&2
    exit 1
  fi
  if ! grep -F -- "$pattern" "$TMP_ROOT/err.log" >/dev/null; then
    printf 'FAIL: %s: error did not mention %s\n' "$desc" "$pattern" >&2
    sed 's/^/  /' "$TMP_ROOT/err.log" >&2
    exit 1
  fi
}

assert_file() {
  [ -f "$1" ] || fail "missing expected file: $1"
}

assert_absent() {
  if [ -e "$1" ] || [ -L "$1" ]; then
    fail "path should be absent: $1"
  fi
}

assert_same() {
  cmp -s -- "$1" "$2" || fail "file contents differ: $1 vs $2"
}

assert_contains() {
  file=$1
  needle=$2
  grep -F -- "$needle" "$file" >/dev/null || fail "missing '$needle' in $file"
}

assert_notice_contents() {
  file=$1
  assert_file "$file"
  assert_same "$NOTICES_SRC" "$file"
  assert_contains "$file" "Lucide and Feather icons (bundled gpui-component-assets SVGs and local variants)"
  assert_contains "$file" "assets/icons/aero-keyboard.svg (keyboard)"
  assert_contains "$file" "aero-keyboard.svg as adapted Lucide"
  assert_contains "$file" "Adapt or reproduce Lucide geometry:"
  assert_contains "$file" "gpui-component-assets 0.5.1"
  assert_contains "$file" "icons/folder.svg"
  assert_contains "$file" "icons/eye.svg"
  assert_contains "$file" "ISC License"
  assert_contains "$file" "Copyright (c) 2026 Lucide Icons and Contributors"
  assert_contains "$file" "Feather license text:"
  assert_contains "$file" "Copyright (c) 2013-present Cole Bemis"
  assert_contains "$file" "Copyright (c) 2013-2023 Cole Bemis"
  assert_contains "$file" "xattr 0.2.3 (vendored transitive dependency)"
  assert_contains "$file" "whisper.cpp (whisper-cli and shared libraries)"
}

assert_sentinels() {
  dir=$1
  [ "$(cat -- "$dir/bin/aero")" = "bin-sentinel" ] || fail "victim bin/aero changed"
  [ "$(cat -- "$dir/usr/bin/aero")" = "usr-bin-sentinel" ] || fail "victim usr/bin/aero changed"
  [ "$(cat -- "$dir/share/applications/aero.desktop")" = "desktop-sentinel" ] || fail "victim desktop changed"
  [ "$(cat -- "$dir/share/icons/hicolor/scalable/apps/aero.svg")" = "svg-sentinel" ] || fail "victim svg changed"
  [ "$(cat -- "$dir/share/icons/hicolor/256x256/apps/aero.png")" = "png-sentinel" ] || fail "victim png changed"
  [ "$(cat -- "$dir/share/doc/aero/THIRD_PARTY_NOTICES.txt")" = "notices-sentinel" ] || fail "victim notices changed"
}

# 1. Disposable staged install and uninstall, preserving unrelated files.
stage="$TMP_ROOT/staged"
mkdir -p "$stage/usr/bin" "$stage/usr/share/applications" "$stage/usr/share/doc/aero"
printf 'keep-bin\n' >"$stage/usr/bin/keep"
printf 'keep-desktop\n' >"$stage/usr/share/applications/keep"
printf 'keep-doc\n' >"$stage/usr/share/doc/aero/keep"
DESTDIR="$stage" PREFIX=/usr "$INSTALL" "$BIN" >"$TMP_ROOT/install.log"
assert_file "$stage/usr/bin/aero"
assert_file "$stage/usr/share/applications/aero.desktop"
assert_file "$stage/usr/share/icons/hicolor/scalable/apps/aero.svg"
assert_file "$stage/usr/share/icons/hicolor/256x256/apps/aero.png"
assert_notice_contents "$stage/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ -x "$stage/usr/bin/aero" ] || fail "installed binary is not executable"
assert_same "$BIN" "$stage/usr/bin/aero"
assert_same "$REPO_ROOT/packaging/aero.desktop" "$stage/usr/share/applications/aero.desktop"
assert_same "$REPO_ROOT/assets/aero.svg" "$stage/usr/share/icons/hicolor/scalable/apps/aero.svg"
assert_same "$REPO_ROOT/assets/aero.png" "$stage/usr/share/icons/hicolor/256x256/apps/aero.png"
DESTDIR="$stage" PREFIX=/usr "$INSTALL" "$BIN" >"$TMP_ROOT/install-again.log"
DESTDIR="$stage" PREFIX=/usr "$UNINSTALL" >"$TMP_ROOT/uninstall.log"
assert_absent "$stage/usr/bin/aero"
assert_absent "$stage/usr/share/applications/aero.desktop"
assert_absent "$stage/usr/share/icons/hicolor/scalable/apps/aero.svg"
assert_absent "$stage/usr/share/icons/hicolor/256x256/apps/aero.png"
assert_absent "$stage/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ "$(cat -- "$stage/usr/bin/keep")" = "keep-bin" ] || fail "unrelated bin file changed"
[ "$(cat -- "$stage/usr/share/applications/keep")" = "keep-desktop" ] || fail "unrelated desktop file changed"
[ "$(cat -- "$stage/usr/share/doc/aero/keep")" = "keep-doc" ] || fail "unrelated doc file changed"
[ -d "$stage/usr/share/doc/aero" ] || fail "documentation dir with unrelated file was removed"
[ ! -d "$stage/usr/share/icons/hicolor" ] || fail "empty icon dirs were not pruned"
DESTDIR="$stage" PREFIX=/usr "$UNINSTALL" >"$TMP_ROOT/uninstall-again.log"
[ "$(cat -- "$stage/usr/bin/keep")" = "keep-bin" ] || fail "idempotent uninstall touched unrelated file"
[ "$(cat -- "$stage/usr/share/doc/aero/keep")" = "keep-doc" ] || fail "idempotent uninstall touched unrelated doc file"
printf 'ok: staged install/uninstall with notices and unrelated-file guard\n'

empty_stage="$TMP_ROOT/staged-empty"
DESTDIR="$empty_stage" PREFIX=/usr "$INSTALL" "$BIN" >"$TMP_ROOT/empty-install.log"
DESTDIR="$empty_stage" PREFIX=/usr "$UNINSTALL" >"$TMP_ROOT/empty-uninstall.log"
[ ! -d "$empty_stage/usr/share/doc" ] || fail "empty documentation dirs were not pruned"
printf 'ok: empty documentation directories are pruned on uninstall\n'

# 2. Isolated user prefix without DESTDIR does not write into HOME.
home="$TMP_ROOT/home"
user_prefix="$TMP_ROOT/user-prefix"
user_data="$TMP_ROOT/user-data"
mkdir -p "$home"
HOME="$home" PREFIX="$user_prefix" XDG_DATA_HOME="$user_data" "$INSTALL" "$BIN" >"$TMP_ROOT/user-install.log"
assert_file "$user_prefix/bin/aero"
assert_file "$user_data/applications/aero.desktop"
assert_file "$user_data/icons/hicolor/scalable/apps/aero.svg"
assert_file "$user_data/icons/hicolor/256x256/apps/aero.png"
assert_notice_contents "$user_prefix/share/doc/aero/THIRD_PARTY_NOTICES.txt"
assert_absent "$user_data/doc/aero/THIRD_PARTY_NOTICES.txt"
[ ! -e "$home/.local" ] || fail "install wrote into HOME despite explicit PREFIX/XDG_DATA_HOME"
HOME="$home" PREFIX="$user_prefix" XDG_DATA_HOME="$user_data" "$UNINSTALL" >"$TMP_ROOT/user-uninstall.log"
assert_absent "$user_prefix/bin/aero"
assert_absent "$user_data/applications/aero.desktop"
assert_absent "$user_prefix/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ ! -d "$user_prefix/share/doc" ] || fail "empty user documentation dirs were not pruned"
[ ! -e "$home/.local" ] || fail "uninstall wrote into HOME despite explicit PREFIX/XDG_DATA_HOME"
printf 'ok: isolated user-prefix install/uninstall leaves HOME untouched\n'

# 3. Paths with spaces for staged and isolated install/uninstall.
space_stage="$TMP_ROOT/space stage"
space_home="$TMP_ROOT/space home"
space_prefix="$TMP_ROOT/space prefix"
space_data="$TMP_ROOT/space data"
mkdir -p "$space_stage" "$space_home"
DESTDIR="$space_stage" PREFIX="/opt/aero app" "$INSTALL" "$BIN" >"$TMP_ROOT/space-install.log"
assert_file "$space_stage/opt/aero app/bin/aero"
assert_file "$space_stage/opt/aero app/share/applications/aero.desktop"
assert_file "$space_stage/opt/aero app/share/doc/aero/THIRD_PARTY_NOTICES.txt"
assert_notice_contents "$space_stage/opt/aero app/share/doc/aero/THIRD_PARTY_NOTICES.txt"
DESTDIR="$space_stage" PREFIX="/opt/aero app" "$UNINSTALL" >"$TMP_ROOT/space-uninstall.log"
assert_absent "$space_stage/opt/aero app/bin/aero"
assert_absent "$space_stage/opt/aero app/share/applications/aero.desktop"
assert_absent "$space_stage/opt/aero app/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ ! -d "$space_stage/opt/aero app/share/doc" ] || fail "spaced documentation dirs were not pruned"
HOME="$space_home" PREFIX="$space_prefix" XDG_DATA_HOME="$space_data" "$INSTALL" "$BIN" >"$TMP_ROOT/space-user-install.log"
assert_file "$space_prefix/bin/aero"
assert_file "$space_data/applications/aero.desktop"
assert_notice_contents "$space_prefix/share/doc/aero/THIRD_PARTY_NOTICES.txt"
HOME="$space_home" PREFIX="$space_prefix" XDG_DATA_HOME="$space_data" "$UNINSTALL" >"$TMP_ROOT/space-user-uninstall.log"
assert_absent "$space_prefix/bin/aero"
assert_absent "$space_data/applications/aero.desktop"
assert_absent "$space_prefix/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ ! -e "$space_home/.local" ] || fail "spaced install wrote into HOME"
printf 'ok: staged and user-prefix paths with spaces\n'

# 4. Reject parent (..) components in every staging/location input.
victim="$TMP_ROOT/victim"
mkdir -p \
  "$victim/bin" \
  "$victim/usr/bin" \
  "$victim/share/applications" \
  "$victim/share/icons/hicolor/scalable/apps" \
  "$victim/share/icons/hicolor/256x256/apps" \
  "$victim/share/doc/aero" \
  "$TMP_ROOT/sub"
printf 'bin-sentinel\n' >"$victim/bin/aero"
printf 'usr-bin-sentinel\n' >"$victim/usr/bin/aero"
printf 'desktop-sentinel\n' >"$victim/share/applications/aero.desktop"
printf 'svg-sentinel\n' >"$victim/share/icons/hicolor/scalable/apps/aero.svg"
printf 'png-sentinel\n' >"$victim/share/icons/hicolor/256x256/apps/aero.png"
printf 'notices-sentinel\n' >"$victim/share/doc/aero/THIRD_PARTY_NOTICES.txt"
bad="$TMP_ROOT/sub/../victim"
clean_prefix="$TMP_ROOT/clean-prefix"
clean_data="$TMP_ROOT/clean-data"

expect_fail "install PREFIX with .." "parent" \
  env PREFIX="$bad" XDG_DATA_HOME="$victim/share" "$INSTALL" "$BIN"
assert_sentinels "$victim"
expect_fail "uninstall PREFIX with .." "parent" \
  env PREFIX="$bad" XDG_DATA_HOME="$victim/share" "$UNINSTALL"
assert_sentinels "$victim"

expect_fail "install BINDIR with .." "parent" \
  env PREFIX="$clean_prefix" BINDIR="$bad/bin" DATADIR="$clean_data" "$INSTALL" "$BIN"
assert_sentinels "$victim"
expect_fail "uninstall BINDIR with .." "parent" \
  env PREFIX="$clean_prefix" BINDIR="$bad/bin" DATADIR="$clean_data" "$UNINSTALL"
assert_sentinels "$victim"

expect_fail "install DATADIR with .." "parent" \
  env PREFIX="$clean_prefix" DATADIR="$bad/share" "$INSTALL" "$BIN"
assert_sentinels "$victim"
expect_fail "uninstall DATADIR with .." "parent" \
  env PREFIX="$clean_prefix" DATADIR="$bad/share" "$UNINSTALL"
assert_sentinels "$victim"

expect_fail "install XDG_DATA_HOME with .." "parent" \
  env PREFIX="$clean_prefix" XDG_DATA_HOME="$bad/share" "$INSTALL" "$BIN"
assert_sentinels "$victim"
expect_fail "uninstall XDG_DATA_HOME with .." "parent" \
  env PREFIX="$clean_prefix" XDG_DATA_HOME="$bad/share" "$UNINSTALL"
assert_sentinels "$victim"

expect_fail "install DESTDIR with .." "parent" \
  env DESTDIR="$bad" PREFIX=/usr "$INSTALL" "$BIN"
assert_sentinels "$victim"
expect_fail "uninstall DESTDIR with .." "parent" \
  env DESTDIR="$bad" PREFIX=/usr "$UNINSTALL"
assert_sentinels "$victim"
printf 'ok: parent (..) components rejected for all inputs on install/uninstall\n'

# 5. Symlink escapes inside DESTDIR are rejected before any write or removal.
pkg="$TMP_ROOT/pkg-install-link"
escape="$TMP_ROOT/escape-install-link"
mkdir -p "$pkg" "$escape"
printf 'outside-sentinel\n' >"$escape/sentinel"
ln -s "$escape" "$pkg/usr"
expect_fail "install rejects symlinked DESTDIR intermediate directory" "symlink" \
  env DESTDIR="$pkg" PREFIX=/usr "$INSTALL" "$BIN"
[ "$(cat -- "$escape/sentinel")" = "outside-sentinel" ] || fail "outside sentinel changed"
assert_absent "$escape/bin"
assert_absent "$escape/share"
printf 'ok: install rejects symlinked intermediate directory in DESTDIR\n'

pkg="$TMP_ROOT/pkg-install-file-link"
escape="$TMP_ROOT/escape-install-file-link"
mkdir -p "$pkg/usr/bin" "$escape"
printf 'victim-keep\n' >"$escape/victim"
ln -s "$escape/victim" "$pkg/usr/bin/aero"
expect_fail "install rejects symlinked destination file in DESTDIR" "symlink" \
  env DESTDIR="$pkg" PREFIX=/usr "$INSTALL" "$BIN"
[ "$(cat -- "$escape/victim")" = "victim-keep" ] || fail "destination symlink target changed"
[ -L "$pkg/usr/bin/aero" ] || fail "destination symlink was replaced unexpectedly"
assert_absent "$pkg/usr/share"
printf 'ok: install rejects symlinked destination file in DESTDIR\n'

pkg="$TMP_ROOT/pkg-install-notice-link"
escape="$TMP_ROOT/escape-install-notice-link"
mkdir -p "$pkg/usr/share/doc/aero" "$escape"
printf 'notice-victim\n' >"$escape/victim"
ln -s "$escape/victim" "$pkg/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt"
expect_fail "install rejects symlinked notices destination in DESTDIR" "symlink" \
  env DESTDIR="$pkg" PREFIX=/usr "$INSTALL" "$BIN"
[ "$(cat -- "$escape/victim")" = "notice-victim" ] || fail "notices symlink target changed"
[ -L "$pkg/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt" ] || fail "notices symlink was replaced unexpectedly"
assert_absent "$pkg/usr/bin/aero"
printf 'ok: install rejects symlinked notices destination in DESTDIR\n'

pkg="$TMP_ROOT/pkg-uninstall-link"
escape="$TMP_ROOT/escape-uninstall-link"
mkdir -p "$pkg/usr" "$escape/bin"
printf 'outside-bin\n' >"$escape/bin/aero"
ln -s "$escape/bin" "$pkg/usr/bin"
expect_fail "uninstall rejects symlinked DESTDIR intermediate directory" "symlink" \
  env DESTDIR="$pkg" PREFIX=/usr "$UNINSTALL"
[ "$(cat -- "$escape/bin/aero")" = "outside-bin" ] || fail "outside bin was removed or changed"
printf 'ok: uninstall rejects symlinked intermediate directory in DESTDIR\n'

pkg="$TMP_ROOT/pkg-uninstall-partial"
escape="$TMP_ROOT/escape-uninstall-partial"
mkdir -p "$pkg/usr/bin" "$escape/share/applications" "$escape/share/icons/hicolor/scalable/apps" "$escape/share/icons/hicolor/256x256/apps" "$escape/share/doc/aero"
printf 'inside-safe-bin\n' >"$pkg/usr/bin/aero"
printf 'outside-desktop\n' >"$escape/share/applications/aero.desktop"
printf 'outside-svg\n' >"$escape/share/icons/hicolor/scalable/apps/aero.svg"
printf 'outside-png\n' >"$escape/share/icons/hicolor/256x256/apps/aero.png"
printf 'outside-notices\n' >"$escape/share/doc/aero/THIRD_PARTY_NOTICES.txt"
ln -s "$escape/share" "$pkg/usr/share"
expect_fail "uninstall rejects symlinked share before partial removal" "symlink" \
  env DESTDIR="$pkg" PREFIX=/usr "$UNINSTALL"
[ -f "$pkg/usr/bin/aero" ] || fail "uninstall partially removed safe binary before preflight failure"
[ "$(cat -- "$escape/share/applications/aero.desktop")" = "outside-desktop" ] || fail "outside desktop removed"
[ "$(cat -- "$escape/share/icons/hicolor/scalable/apps/aero.svg")" = "outside-svg" ] || fail "outside svg removed"
[ "$(cat -- "$escape/share/icons/hicolor/256x256/apps/aero.png")" = "outside-png" ] || fail "outside png removed"
[ "$(cat -- "$escape/share/doc/aero/THIRD_PARTY_NOTICES.txt")" = "outside-notices" ] || fail "outside notices removed"
printf 'ok: uninstall preflights all staged paths before removing anything\n'

pkg="$TMP_ROOT/pkg-uninstall-final-link"
escape="$TMP_ROOT/escape-uninstall-final-link"
mkdir -p \
  "$pkg/usr/bin" \
  "$pkg/usr/share/applications" \
  "$pkg/usr/share/icons/hicolor/scalable/apps" \
  "$pkg/usr/share/icons/hicolor/256x256/apps" \
  "$pkg/usr/share/doc/aero" \
  "$escape"
printf 'victim-keep\n' >"$escape/victim"
printf 'keep\n' >"$pkg/usr/bin/keep"
printf 'launcher\n' >"$pkg/usr/share/applications/aero.desktop"
printf 'svg\n' >"$pkg/usr/share/icons/hicolor/scalable/apps/aero.svg"
printf 'png\n' >"$pkg/usr/share/icons/hicolor/256x256/apps/aero.png"
printf 'keep-doc\n' >"$pkg/usr/share/doc/aero/keep"
ln -s "$escape/victim" "$pkg/usr/bin/aero"
ln -s "$escape/victim" "$pkg/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt"
DESTDIR="$pkg" PREFIX=/usr "$UNINSTALL" >"$TMP_ROOT/uninstall-link.log"
[ "$(cat -- "$escape/victim")" = "victim-keep" ] || fail "uninstall followed final symlink"
assert_absent "$pkg/usr/bin/aero"
assert_absent "$pkg/usr/share/applications/aero.desktop"
assert_absent "$pkg/usr/share/doc/aero/THIRD_PARTY_NOTICES.txt"
[ "$(cat -- "$pkg/usr/bin/keep")" = "keep" ] || fail "uninstall touched unrelated file"
[ "$(cat -- "$pkg/usr/share/doc/aero/keep")" = "keep-doc" ] || fail "uninstall touched unrelated doc file"
printf 'ok: uninstall unlinks final destination symlinks without touching their targets\n'

printf 'Linux packaging checks passed.\n'
