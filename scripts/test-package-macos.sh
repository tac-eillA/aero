#!/usr/bin/env bash
# Isolated regression tests for scripts/package-macos.sh.
#
# Runs the real packager against temporary fake Mach-O metadata and mock
# otool/install_name_tool/codesign/uname tools, so it works on non-macOS hosts
# without touching the network, user profiles, installed tools or repository
# outputs. On macOS it still uses mocks so the cases are deterministic.
set -euo pipefail

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)
PACKAGER="$REPO_ROOT/scripts/package-macos.sh"

BASE_PATH=${PATH:-/usr/bin:/bin}
REAL_MV=$(command -v mv) || { echo "mv not found" >&2; exit 1; }
WORK=$(mktemp -d "${TMPDIR:-/tmp}/aero-package-macos-test.XXXXXX")
cleanup() {
  rm -rf "$WORK"
}
trap cleanup EXIT

MOCK_BIN="$WORK/mock tools"
mkdir -p "$MOCK_BIN"
SIGN_LOG="$WORK/codesign.log"
FAKE_HOME="$WORK/home"
FAKE_AERO="$WORK/Fake Aero/bin/aero"
FAKE_ICNS="$WORK/fake icon.icns"
mkdir -p "$FAKE_HOME" "$(dirname -- "$FAKE_AERO")"
printf '#!/bin/sh\nexit 0\n' > "$FAKE_AERO"
chmod 0755 "$FAKE_AERO"
printf 'fake icns\n' > "$FAKE_ICNS"

cat > "$MOCK_BIN/uname" <<'MOCK'
#!/bin/sh
if [ "${1:-}" = "-s" ]; then
  printf 'Darwin\n'
  exit 0
fi
exec /usr/bin/uname "$@"
MOCK

cat > "$MOCK_BIN/plutil" <<'MOCK'
#!/bin/sh
exit 0
MOCK

cat > "$MOCK_BIN/mv" <<MOCK
#!/bin/sh
set -eu
if [ -n "\${MOCK_FAIL_MV_SRC:-}" ] && [ "\${1:-}" = "\$MOCK_FAIL_MV_SRC" ]; then
  printf 'mock mv: injected failure moving %s to %s\n' "\${1:-}" "\${2:-}" >&2
  exit 1
fi
if [ -n "\${MOCK_FAIL_MV_DEST:-}" ] && [ "\${2:-}" = "\$MOCK_FAIL_MV_DEST" ]; then
  if [ "\${MOCK_FAIL_MV_ONCE:-0}" = "1" ]; then
    marker="\${MOCK_FAIL_MV_MARKER:?}"
    if [ ! -e "\$marker" ]; then
      : > "\$marker"
      printf 'mock mv: injected failure moving %s to %s\n' "\${1:-}" "\${2:-}" >&2
      exit 1
    fi
  else
    printf 'mock mv: injected failure moving %s to %s\n' "\${1:-}" "\${2:-}" >&2
    exit 1
  fi
fi
exec "$REAL_MV" "\$@"
MOCK

cat > "$MOCK_BIN/otool" <<'MOCK'
#!/bin/sh
set -eu
if [ "${1:-}" = "-L" ]; then
  file=$2
  [ -f "$file" ] || exit 1
  printf '%s:\n' "$file"
  ids=$(grep -a '^#ID ' "$file" || true)
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    id=${line#????}
    printf '\t%s (compatibility version 1.0.0, current version 1.0.0)\n' "$id"
  done <<EOF
$ids
EOF
  deps=$(grep -a '^#DEP ' "$file" || true)
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    dep=${line#?????}
    printf '\t%s (compatibility version 1.0.0, current version 1.0.0)\n' "$dep"
  done <<EOF
$deps
EOF
  exit 0
fi
if [ "${1:-}" = "-l" ]; then
  file=$2
  [ -f "$file" ] || exit 1
  rpaths=$(grep -a '^#RPATH ' "$file" || true)
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    rp=${line#???????}
    printf '          cmd LC_RPATH\n      cmdsize 32\n         path %s (offset 12)\n' "$rp"
  done <<EOF
$rpaths
EOF
  exit 0
fi
exit 1
MOCK

cat > "$MOCK_BIN/install_name_tool" <<'MOCK'
#!/bin/sh
set -eu
write_back() {
  file=$1
  tmp_file=$2
  cat "$tmp_file" > "$file"
  rm -f "$tmp_file"
}
case "${1:-}" in
  -change)
    old=$2
    new=$3
    file=$4
    tmp_file="${file}.mocktmp.$$"
    awk -v old="$old" -v new="$new" '
      index($0, "#DEP ") == 1 && substr($0, 6) == old { print "#DEP " new; next }
      { print }
    ' "$file" > "$tmp_file"
    write_back "$file" "$tmp_file"
    ;;
  -id)
    new=$2
    file=$3
    tmp_file="${file}.mocktmp.$$"
    awk -v new="$new" '
      BEGIN { done = 0; line = 0 }
      {
        line++
        if (index($0, "#ID ") == 1) { print "#ID " new; done = 1; next }
        print
        if (!done && line == 1) { print "#ID " new; done = 1 }
      }
      END { if (!done) print "#ID " new }
    ' "$file" > "$tmp_file"
    write_back "$file" "$tmp_file"
    ;;
  -delete_rpath)
    rp=$2
    file=$3
    tmp_file="${file}.mocktmp.$$"
    awk -v rp="$rp" '
      index($0, "#RPATH ") == 1 && substr($0, 8) == rp { next }
      { print }
    ' "$file" > "$tmp_file"
    write_back "$file" "$tmp_file"
    ;;
  *)
    echo "mock install_name_tool: unsupported args: $*" >&2
    exit 1
    ;;
esac
MOCK

cat > "$MOCK_BIN/codesign" <<'MOCK'
#!/bin/sh
set -eu
log=${MOCK_LOG:?MOCK_LOG not set}
verify=0
deep=0
sign=""
opts=""
ent=""
target=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --force) shift ;;
    --sign) sign=$2; shift 2 ;;
    --options) opts=$2; shift 2 ;;
    --entitlements) ent=$2; shift 2 ;;
    --verify) verify=1; shift ;;
    --deep) deep=1; shift ;;
    --strict) shift ;;
    --timestamp=*) shift ;;
    -*) shift ;;
    *) target=$1; shift ;;
  esac
done
[ -n "$target" ] || { echo "mock codesign: missing target" >&2; exit 1; }
[ -e "$target" ] || { echo "mock codesign: no such target: $target" >&2; exit 1; }
if [ "$verify" = "1" ]; then
  printf 'VERIFY|%s|deep=%s\n' "$target" "$deep" >> "$log"
  grep -Fq "SIGN|$target|" "$log" || { echo "mock codesign: unsigned: $target" >&2; exit 1; }
  if [ "$deep" = "1" ] && [ -d "$target/Contents/Helpers" ]; then
    for f in "$target"/Contents/Helpers/*; do
      [ -f "$f" ] || continue
      grep -Fq "SIGN|$f|" "$log" || { echo "mock codesign: unsigned nested file: $f" >&2; exit 1; }
    done
  fi
  exit 0
fi
[ -n "$sign" ] || { echo "mock codesign: missing --sign" >&2; exit 1; }
if [ -n "$ent" ]; then
  [ -f "$ent" ] || { echo "mock codesign: missing entitlements: $ent" >&2; exit 1; }
fi
printf 'SIGN|%s|identity=%s|options=%s|entitlements=%s\n' "$target" "$sign" "$opts" "$ent" >> "$log"
MOCK

chmod 0755 "$MOCK_BIN"/*

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

assert_contains() {
  file=$1
  needle=$2
  grep -Fq -- "$needle" "$file" || fail "expected '$needle' in $file: $(cat "$file")"
}

assert_not_contains() {
  file=$1
  needle=$2
  if grep -Fq -- "$needle" "$file"; then
    fail "did not expect '$needle' in $file"
  fi
}

run_pkg() {
  log=$1
  dist=$2
  shift 2
  pkg=${TEST_PACKAGER:-$PACKAGER}
  : > "$SIGN_LOG"
  env -i \
    PATH="$MOCK_BIN:$BASE_PATH" \
    LC_ALL=C \
    MOCK_LOG="$SIGN_LOG" \
    HOME="$FAKE_HOME" \
    TMPDIR="$WORK" \
    DIST_DIR="$dist" \
    AERO_BIN="$FAKE_AERO" \
    AERO_ICNS="$FAKE_ICNS" \
    "$@" \
    "$pkg" > "$log" 2>&1
}

make_lib() {
  file=$1
  shift
  mkdir -p "$(dirname -- "$file")"
  {
    printf 'mock mach-o binary\n'
    for dep in "$@"; do
      printf '#DEP %s\n' "$dep"
    done
  } > "$file"
  chmod 0755 "$file"
}

add_lib_id() {
  file=$1
  id=$2
  printf '#ID %s\n' "$id" >> "$file"
}

add_lib_rpath() {
  file=$1
  rpath=$2
  printf '#RPATH %s\n' "$rpath" >> "$file"
}

make_helper() {
  file=$1
  mode=$2
  shift 2
  mkdir -p "$(dirname -- "$file")"
  {
    printf '#!/bin/sh\n'
    for dep in "$@"; do
      printf '#DEP %s\n' "$dep"
    done
    cat <<'BODY'
case " $* " in
  *" --help "*)
    if grep -q '^#MOCK_HELP_FAIL$' "$0" 2>/dev/null; then
      echo 'mock usage failure' >&2
      exit 3
    fi
    echo 'usage: whisper-cli [options]' >&2
    exit 0
    ;;
esac
if [ "${DYLD_PRINT_LIBRARIES:-}" = "1" ]; then
  if grep -q '^#MOCK_PROBE_NO_CPU$' "$0" 2>/dev/null; then
    echo 'mock probe without CPU backend' >&2
    exit 1
  fi
  d=${0%/*}
  for f in "$d"/libggml-cpu*.so "$d"/libggml-cpu*.dylib; do
    if [ -f "$f" ]; then
      printf 'dyld[1]: %s\n' "$f" >&2
      exit 1
    fi
  done
fi
exit 1
BODY
    case "$mode" in
      help_fail) printf '#MOCK_HELP_FAIL\n' ;;
      probe_no_cpu) printf '#MOCK_PROBE_NO_CPU\n' ;;
    esac
  } > "$file"
  chmod 0755 "$file"
}

check_bundle_metadata() {
  app=$1
  helpers="$app/Contents/Helpers"
  for f in "$helpers"/*; do
    [ -f "$f" ] || continue
    if grep -a '^#RPATH ' "$f" >/dev/null 2>&1; then
      fail "bundled $(basename -- "$f") still has LC_RPATH metadata"
    fi
    deps=$(grep -a '^#DEP ' "$f" || true)
    while IFS= read -r line; do
      [ -n "$line" ] || continue
      dep=${line#?????}
      case "$dep" in
        /usr/lib/*|/System/Library/*|/Library/Apple/*) ;;
        @loader_path/*)
          sibling=${dep#@loader_path/}
          [ -f "$helpers/$sibling" ] || fail "$(basename -- "$f") references missing sibling '$sibling'"
          ;;
        *) fail "bundled $(basename -- "$f") retains non-local dependency '$dep'" ;;
      esac
    done <<EOF
$deps
EOF
  done
}

check_signing() {
  expected_entitlements=${1:-"$REPO_ROOT/packaging/macos/aero.entitlements"}
  grep -q '^VERIFY|.*|deep=1$' "$SIGN_LOG" || fail "expected final deep codesign verification"
  last_sign=$(grep '^SIGN|' "$SIGN_LOG" | tail -n 1)
  case "$last_sign" in
    *"/aero.app|identity=-|options=runtime|entitlements=$expected_entitlements")
      ;;
    *) fail "unexpected final app signing record: $last_sign" ;;
  esac
  app_line=$(grep -nF "/aero.app|identity=" "$SIGN_LOG" | tail -n 1 | cut -d: -f1)
  [ -n "$app_line" ] || fail "missing app sign record"
  nested_after=$( { grep -n '^SIGN|.*Contents/Helpers/.*|' "$SIGN_LOG" || true; } | awk -F: -v app="$app_line" '$1 >= app { print }')
  [ -z "$nested_after" ] || fail "nested helper/library was not signed before the app"
}

check_no_swap_leftovers() {
  dist=$1
  for leftover in "$dist"/.aero-app*; do
    if [ -e "$leftover" ] || [ -L "$leftover" ]; then
      fail "unexpected staging or backup path left behind: $leftover"
    fi
  done
}

file_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    fail "neither sha256sum nor shasum is available for fixture hashes"
  fi
}

make_model_fixture_packager() {
  dest=$1
  model_bytes=$2
  model_sha=$3
  mkdir -p "$dest/scripts" "$dest/packaging/macos"
  cp "$PACKAGER" "$dest/scripts/package-macos.sh"
  cp "$REPO_ROOT/packaging/macos/Info.plist" "$dest/packaging/macos/Info.plist"
  cp "$REPO_ROOT/packaging/macos/aero.entitlements" "$dest/packaging/macos/aero.entitlements"
  cp "$REPO_ROOT/packaging/THIRD_PARTY_NOTICES.txt" "$dest/packaging/THIRD_PARTY_NOTICES.txt"
  awk -v bytes="$model_bytes" -v sha="$model_sha" '
    $0 == "MODEL_BYTES=574041195" {
      print "MODEL_BYTES=" bytes
      bytes_seen++
      next
    }
    $0 == "MODEL_SHA256=\"394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2\"" {
      print "MODEL_SHA256=\"" sha "\""
      sha_seen++
      next
    }
    { print }
    END {
      if (bytes_seen != 1 || sha_seen != 1) {
        printf "expected exactly one pinned model constant in packager\n" > "/dev/stderr"
        exit 1
      }
    }
  ' "$PACKAGER" > "$dest/scripts/package-macos.sh"
  chmod 0755 "$dest/scripts/package-macos.sh"
}

# ---------------------------------------------------------------------------
# 1. AERO_BUNDLE_WHISPER=0 skips Whisper completely, even with a bogus
#    AERO_WHISPER_CLI and a broken whisper-cli on PATH.
# ---------------------------------------------------------------------------
case0="$WORK/case 1 unbundled"
mkdir -p "$case0/broken bin"
printf '#!/bin/sh\nexit 99\n' > "$case0/broken bin/whisper-cli"
chmod 0755 "$case0/broken bin/whisper-cli"
dist0="$case0/Output Dir"
run_pkg "$case0.log" "$dist0" \
  AERO_BUNDLE_WHISPER=0 \
  AERO_WHISPER_CLI="$case0/broken bin/whisper-cli" \
  "PATH=$case0/broken bin:$MOCK_BIN:$BASE_PATH" \
  || fail "unbundled packaging failed: $(cat "$case0.log")"
[ -x "$dist0/aero.app/Contents/MacOS/aero" ] || fail "unbundled app missing"
[ ! -e "$dist0/aero.app/Contents/Helpers/whisper-cli" ] || fail "unbundled package unexpectedly contains whisper-cli"
assert_contains "$case0.log" "whisper-cli not bundled"
assert_not_contains "$SIGN_LOG" "whisper-cli"
notices0="$dist0/aero.app/Contents/Resources/THIRD_PARTY_NOTICES.txt"
assert_contains "$notices0" "aero's own source and Cargo.toml do not assert a license"
assert_contains "$notices0" "gpui 0.2.2 (linked UI framework)"
assert_contains "$notices0" "Copyright 2022 - 2025 Zed Industries, Inc."
assert_contains "$notices0" "https://static.crates.io/crates/gpui/gpui-0.2.2.crate"
assert_contains "$notices0" "979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707"
assert_contains "$notices0" "GPUI-component 0.5.1 (gpui-component and gpui-component-assets; linked UI components and assets)"
assert_contains "$notices0" "Copyright 2024 - 2025 Longbridge <https://longbridge.com>"
assert_contains "$notices0" "xattr 0.2.3 (vendored transitive dependency)"
assert_contains "$notices0" "Copyright (c) 2015 Steven Allen"
assert_contains "$notices0" "Apache License"
assert_contains "$notices0" "whisper.cpp (whisper-cli and shared libraries)"
check_signing
echo "ok 1: AERO_BUNDLE_WHISPER=0 skips Whisper and still signs the app"

# ---------------------------------------------------------------------------
# 2. Dynamic ggml backends (Homebrew-style GGML_BACKEND_DL), paths with spaces,
#    absolute + @rpath dependencies, modules with their own dependencies,
#    LC_RPATH stripping, path-neutralization, notices and signing.
# ---------------------------------------------------------------------------
case1="$WORK/case 2 dynamic api"
root1="$case1/Application Support/Whisper Home"
cli1="$root1/bin/whisper-cli"
lib1="$root1/libexec"
mod1="$root1/libexec ggml"
vendor1="$root1/vendor lib"
make_helper "$cli1" normal \
  "$lib1/libwhisper.1.dylib" \
  "/usr/lib/libSystem.B.dylib"
add_lib_rpath "$cli1" "/opt/homebrew/Cellar/whisper.cpp/1.9.6/libexec"
add_lib_rpath "$cli1" "$lib1"

make_lib "$lib1/libwhisper.1.dylib" \
  "@rpath/libggml.0.dylib" \
  "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib1/libwhisper.1.dylib" "@rpath/libwhisper.1.dylib"
add_lib_rpath "$lib1/libwhisper.1.dylib" "$lib1"
add_lib_rpath "$lib1/libwhisper.1.dylib" "/opt/homebrew/Cellar/ggml/1.2.0/libexec"

make_lib "$lib1/libggml.0.dylib" \
  "@rpath/libggml-base.0.dylib" \
  "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib1/libggml.0.dylib" "@rpath/libggml.0.dylib"
add_lib_rpath "$lib1/libggml.0.dylib" "$lib1"
printf '%s\n' "$mod1" >> "$lib1/libggml.0.dylib"

make_lib "$lib1/libggml-base.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib1/libggml-base.0.dylib" "@rpath/libggml-base.0.dylib"

make_lib "$mod1/libggml-cpu-demo.so" \
  "@rpath/libggml-base.0.dylib" \
  "$vendor1/libextra.dylib" \
  "/usr/lib/libSystem.B.dylib"
add_lib_id "$mod1/libggml-cpu-demo.so" "@rpath/libggml-cpu-demo.so"
add_lib_rpath "$mod1/libggml-cpu-demo.so" "$lib1"

make_lib "$mod1/libggml-metal.so" \
  "@rpath/libggml-base.0.dylib" \
  "/System/Library/Frameworks/Metal.framework/Versions/A/Metal"
add_lib_rpath "$mod1/libggml-metal.so" "$lib1"

make_lib "$mod1/libggml-blas.dylib" \
  "/System/Library/Frameworks/Accelerate.framework/Versions/A/Accelerate"
add_lib_id "$mod1/libggml-blas.dylib" "@rpath/libggml-blas.dylib"

make_lib "$vendor1/libextra.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$vendor1/libextra.dylib" "@rpath/libextra.dylib"

dist1="$case1/Output Dir"
run_pkg "$case1.log" "$dist1" \
  AERO_BUNDLE_WHISPER=1 \
  AERO_WHISPER_CLI="$cli1" \
  || fail "dynamic Whisper packaging failed: $(cat "$case1.log")"
app1="$dist1/aero.app"
for name in whisper-cli libwhisper.1.dylib libggml.0.dylib libggml-base.0.dylib \
    libggml-cpu-demo.so libggml-metal.so libggml-blas.dylib libextra.dylib; do
  [ -f "$app1/Contents/Helpers/$name" ] || fail "missing bundled file: $name"
done
check_bundle_metadata "$app1"
for name in whisper-cli libwhisper.1.dylib libggml.0.dylib libggml-base.0.dylib \
    libggml-cpu-demo.so libggml-metal.so libggml-blas.dylib libextra.dylib; do
  grep -Fq "Contents/Helpers/$name|" "$SIGN_LOG" || fail "$name was not signed"
  grep -Fq "VERIFY|" "$SIGN_LOG" || fail "missing codesign verification"
done
check_signing
assert_contains "$app1/Contents/Resources/THIRD_PARTY_NOTICES.txt" "https://github.com/ggml-org/ggml"
assert_contains "$app1/Contents/Resources/THIRD_PARTY_NOTICES.txt" "ggml is distributed under the MIT License"
assert_contains "$app1/Contents/Resources/THIRD_PARTY_NOTICES.txt" "whisper.cpp (whisper-cli and shared libraries)"
assert_contains "$case1.log" "ggml backend module"
if printf '%s' "$(strings -a "$app1/Contents/Helpers/libggml.0.dylib")" | grep -F "$mod1" >/dev/null; then
  fail "baked GGML_BACKEND_DIR path was not neutralized"
fi
if grep -aFq '/opt/homebrew/' "$app1/Contents/Helpers/whisper-cli" || \
   grep -aFq '/opt/homebrew/' "$app1/Contents/Helpers/libwhisper.1.dylib"; then
  fail "Homebrew runtime path remained in bundled helper metadata"
fi
echo "ok 2: dynamic ggml modules, spaces in paths, @rpath, relocation, signing and probe"

# ---------------------------------------------------------------------------
# 3. Self-contained whisper-cli (only system dylibs) is accepted and bundled.
# ---------------------------------------------------------------------------
case2="$WORK/case 3 static"
cli2="$case2/bin dir/whisper-cli"
make_helper "$cli2" normal "/usr/lib/libSystem.B.dylib" "/System/Library/Frameworks/Foundation.framework/Versions/C/Foundation"
dist2="$case2/Output Dir"
run_pkg "$case2.log" "$dist2" \
  AERO_BUNDLE_WHISPER=1 \
  AERO_WHISPER_CLI="$cli2" \
  || fail "static Whisper packaging failed: $(cat "$case2.log")"
app2="$dist2/aero.app"
[ -f "$app2/Contents/Helpers/whisper-cli" ] || fail "static helper missing"
[ "$(find "$app2/Contents/Helpers" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ')" = "1" ] || fail "static helper unexpectedly bundled extra files"
check_bundle_metadata "$app2"
check_signing
assert_contains "$case2.log" "self-contained"
echo "ok 3: self-contained whisper-cli accepted without external modules"

# ---------------------------------------------------------------------------
# 4. Missing non-system dependency fails instead of silently emitting a helper.
# ---------------------------------------------------------------------------
case3="$WORK/case 4 missing"
cli3="$case3/bin/whisper-cli"
make_helper "$cli3" normal "/usr/lib/libSystem.B.dylib" "$case3/missing dir/libmissing.dylib"
dist3="$case3/Output Dir"
if run_pkg "$case3.log" "$dist3" AERO_BUNDLE_WHISPER=1 AERO_WHISPER_CLI="$cli3"; then
  fail "missing dependency unexpectedly succeeded"
fi
assert_contains "$case3.log" "missing non-system dependency"
assert_contains "$case3.log" "libmissing.dylib"
[ ! -e "$dist3/aero.app" ] || fail "failed package left aero.app behind"
echo "ok 4: missing non-system dependency fails clearly"

# ---------------------------------------------------------------------------
# 5. Basename collision between two different libraries fails.
# ---------------------------------------------------------------------------
case4="$WORK/case 5 collision"
cli4="$case4/bin/whisper-cli"
make_lib "$case4/first dir/libdup.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$case4/first dir/libdup.dylib" "@rpath/libdup.dylib"
make_lib "$case4/second dir/libdup.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$case4/second dir/libdup.dylib" "@rpath/libdup.dylib"
make_helper "$cli4" normal \
  "/usr/lib/libSystem.B.dylib" \
  "$case4/first dir/libdup.dylib" \
  "$case4/second dir/libdup.dylib"
dist4="$case4/Output Dir"
if run_pkg "$case4.log" "$dist4" AERO_BUNDLE_WHISPER=1 AERO_WHISPER_CLI="$cli4"; then
  fail "basename collision unexpectedly succeeded"
fi
assert_contains "$case4.log" "basename collision"
assert_contains "$case4.log" "libdup.dylib"
[ ! -e "$dist4/aero.app" ] || fail "collision package left aero.app behind"
echo "ok 5: dylib basename collision fails clearly"

# ---------------------------------------------------------------------------
# 6. Dynamic ggml build with no discoverable backend modules fails instead of
#    emitting a helper that cannot load CPU.
# ---------------------------------------------------------------------------
case5="$WORK/case 6 no modules"
cli5="$case5/bin/whisper-cli"
make_helper "$cli5" normal "$case5/lib/libggml.0.dylib" "/usr/lib/libSystem.B.dylib"
make_lib "$case5/lib/libggml.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$case5/lib/libggml.0.dylib" "@rpath/libggml.0.dylib"
dist5="$case5/Output Dir"
if run_pkg "$case5.log" "$dist5" AERO_BUNDLE_WHISPER=1 AERO_WHISPER_CLI="$cli5"; then
  fail "dynamic build without modules unexpectedly succeeded"
fi
assert_contains "$case5.log" "runtime-loaded ggml backends"
assert_contains "$case5.log" "no ggml backend module directory with a CPU module was found"
[ ! -e "$dist5/aero.app" ] || fail "broken dynamic package left aero.app behind"
echo "ok 6: dynamic ggml build without modules fails closed"

# ---------------------------------------------------------------------------
# 7. Capability validation catches a helper that does not load the bundled CPU
#    module during the runtime probe.
# ---------------------------------------------------------------------------
case6="$WORK/case 7 capability"
root6="$case6/Whisper Home"
cli6="$root6/bin/whisper-cli"
lib6="$root6/lib"
mod6="$root6/libexec"
make_helper "$cli6" probe_no_cpu "$lib6/libwhisper.1.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_rpath "$cli6" "$lib6"
make_lib "$lib6/libwhisper.1.dylib" "@rpath/libggml.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib6/libwhisper.1.dylib" "@rpath/libwhisper.1.dylib"
add_lib_rpath "$lib6/libwhisper.1.dylib" "$lib6"
make_lib "$lib6/libggml.0.dylib" "@rpath/libggml-base.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib6/libggml.0.dylib" "@rpath/libggml.0.dylib"
add_lib_rpath "$lib6/libggml.0.dylib" "$lib6"
printf '%s\n' "$mod6" >> "$lib6/libggml.0.dylib"
make_lib "$lib6/libggml-base.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_id "$lib6/libggml-base.0.dylib" "@rpath/libggml-base.0.dylib"
make_lib "$mod6/libggml-cpu-demo.so" "@rpath/libggml-base.0.dylib" "/usr/lib/libSystem.B.dylib"
add_lib_rpath "$mod6/libggml-cpu-demo.so" "$lib6"
dist6="$case6/Output Dir"
if run_pkg "$case6.log" "$dist6" AERO_BUNDLE_WHISPER=1 AERO_WHISPER_CLI="$cli6"; then
  fail "helper failing the CPU capability probe unexpectedly succeeded"
fi
assert_contains "$case6.log" "capability probe did not load a bundled ggml CPU backend module"
[ ! -e "$dist6/aero.app" ] || fail "capability failure left aero.app behind"
echo "ok 7: capability probe rejects a helper that does not load bundled CPU"

# ---------------------------------------------------------------------------
# 8. --help failure is caught as capability validation too.
# ---------------------------------------------------------------------------
case7="$WORK/case 8 help failure"
cli7="$case7/bin/whisper-cli"
make_helper "$cli7" help_fail "/usr/lib/libSystem.B.dylib"
dist7="$case7/Output Dir"
if run_pkg "$case7.log" "$dist7" AERO_BUNDLE_WHISPER=1 AERO_WHISPER_CLI="$cli7"; then
  fail "helper failing --help unexpectedly succeeded"
fi
assert_contains "$case7.log" "capability check (--help exited non-zero)"
[ ! -e "$dist7/aero.app" ] || fail "help failure left aero.app behind"
echo "ok 8: --help capability validation failure is reported"

# ---------------------------------------------------------------------------
# 9. Replacing an existing aero.app preserves unrelated DIST_DIR folders,
#    files and symlinks and leaves no hidden staging or backup directories.
# ---------------------------------------------------------------------------
case8="$WORK/case 9 preserve unrelated"
dist8="$case8/Output Dir"
mkdir -p "$dist8/aero.app/Contents" "$dist8/keep folder" "$case8/outside"
printf 'old bundle\n' > "$dist8/aero.app/Contents/old.txt"
ln -s "$case8/outside" "$dist8/aero.app/Contents/old-link"
printf 'keep file\n' > "$dist8/keep folder/note.txt"
printf 'outside target\n' > "$case8/outside/target.txt"
ln -s "$case8/outside" "$dist8/unrelated-link"
ln -s "$case8/outside/target.txt" "$dist8/keep folder/file-link"
run_pkg "$case8.log" "$dist8" AERO_BUNDLE_WHISPER=0 \
  || fail "replacing package failed: $(cat "$case8.log")"
app8="$dist8/aero.app"
[ -x "$app8/Contents/MacOS/aero" ] || fail "replacement app missing executable"
[ ! -e "$app8/Contents/old.txt" ] || fail "old bundle content was not replaced"
[ "$(cat "$dist8/keep folder/note.txt")" = "keep file" ] || fail "unrelated folder content changed"
[ "$(cat "$case8/outside/target.txt")" = "outside target" ] || fail "outside target changed"
[ -L "$dist8/unrelated-link" ] || fail "unrelated symlink was replaced"
[ "$(readlink "$dist8/unrelated-link")" = "$case8/outside" ] || fail "unrelated symlink target changed"
[ -L "$dist8/keep folder/file-link" ] || fail "unrelated nested symlink was replaced"
[ "$(cat "$dist8/keep folder/file-link")" = "outside target" ] || fail "unrelated nested symlink was followed or broken"
check_no_swap_leftovers "$dist8"
check_signing
echo "ok 9: replacement preserves unrelated entries and symlinks"

# ---------------------------------------------------------------------------
# 10. A failed final move rolls back the previous bundle and preserves
#     unrelated DIST_DIR entries and symlinks.
# ---------------------------------------------------------------------------
case9="$WORK/case 10 rollback"
dist9="$case9/Output Dir"
mkdir -p "$dist9/aero.app/Contents" "$dist9/keep folder" "$case9/outside"
printf 'previous bundle\n' > "$dist9/aero.app/Contents/marker.txt"
printf 'keep\n' > "$dist9/keep folder/note.txt"
printf 'outside\n' > "$case9/outside/target.txt"
ln -s "$case9/outside" "$dist9/unrelated-link"
if run_pkg "$case9.log" "$dist9" AERO_BUNDLE_WHISPER=0 \
    MOCK_FAIL_MV_DEST="$dist9/aero.app" \
    MOCK_FAIL_MV_ONCE=1 \
    MOCK_FAIL_MV_MARKER="$case9/mv-failed"; then
  fail "injected final move failure unexpectedly succeeded"
fi
[ -e "$case9/mv-failed" ] || fail "injected final move failure was not triggered"
assert_contains "$case9.log" "failed to install the packaged bundle"
[ -f "$dist9/aero.app/Contents/marker.txt" ] || fail "rollback did not restore previous bundle"
[ "$(cat "$dist9/aero.app/Contents/marker.txt")" = "previous bundle" ] || fail "restored bundle content changed"
[ ! -e "$dist9/aero.app/Contents/MacOS/aero" ] || fail "failed move left new bundle in place"
[ "$(cat "$dist9/keep folder/note.txt")" = "keep" ] || fail "unrelated folder changed after rollback"
[ -L "$dist9/unrelated-link" ] || fail "unrelated symlink changed after rollback"
[ "$(readlink "$dist9/unrelated-link")" = "$case9/outside" ] || fail "unrelated symlink target changed after rollback"
[ "$(cat "$case9/outside/target.txt")" = "outside" ] || fail "outside target changed after rollback"
check_no_swap_leftovers "$dist9"
echo "ok 10: failed final move rolls back the previous bundle"

# ---------------------------------------------------------------------------
# 11. Failure moving the previous bundle aside leaves it and unrelated entries
#     untouched with no hidden staging or backup directories left behind.
# ---------------------------------------------------------------------------
case10="$WORK/case 11 backup failure"
dist10="$case10/Output Dir"
mkdir -p "$dist10/aero.app/Contents" "$dist10/keep"
printf 'still here\n' > "$dist10/aero.app/Contents/marker.txt"
printf 'keep\n' > "$dist10/keep/note.txt"
ln -s "$case10/keep" "$dist10/unrelated-link"
if run_pkg "$case10.log" "$dist10" AERO_BUNDLE_WHISPER=0 \
    MOCK_FAIL_MV_SRC="$dist10/aero.app"; then
  fail "injected backup move failure unexpectedly succeeded"
fi
assert_contains "$case10.log" "failed to move the previous bundle aside"
[ "$(cat "$dist10/aero.app/Contents/marker.txt")" = "still here" ] || fail "backup failure damaged previous bundle"
[ ! -e "$dist10/aero.app/Contents/MacOS/aero" ] || fail "backup failure installed new bundle"
[ "$(cat "$dist10/keep/note.txt")" = "keep" ] || fail "backup failure changed unrelated folder"
[ -L "$dist10/unrelated-link" ] || fail "backup failure changed unrelated symlink"
check_no_swap_leftovers "$dist10"
echo "ok 11: failed backup move leaves the previous bundle intact"

# ---------------------------------------------------------------------------
# 12. An existing aero.app symlink is rolled back on failure and replaced on
#     success without touching its target.
# ---------------------------------------------------------------------------
case11="$WORK/case 12 symlink destination"
dist11="$case11/Output Dir"
mkdir -p "$dist11" "$case11/old target"
printf 'target data\n' > "$case11/old target/data.txt"
ln -s "$case11/old target" "$dist11/aero.app"
if run_pkg "$case11.log" "$dist11" AERO_BUNDLE_WHISPER=0 \
    MOCK_FAIL_MV_DEST="$dist11/aero.app" \
    MOCK_FAIL_MV_ONCE=1 \
    MOCK_FAIL_MV_MARKER="$case11/mv-failed"; then
  fail "injected symlink replacement failure unexpectedly succeeded"
fi
[ -L "$dist11/aero.app" ] || fail "rollback did not restore aero.app symlink"
[ "$(readlink "$dist11/aero.app")" = "$case11/old target" ] || fail "restored symlink target changed"
[ "$(cat "$case11/old target/data.txt")" = "target data" ] || fail "symlink target changed on rollback"
check_no_swap_leftovers "$dist11"
run_pkg "$case11.log" "$dist11" AERO_BUNDLE_WHISPER=0 \
  || fail "symlink replacement package failed: $(cat "$case11.log")"
if [ -L "$dist11/aero.app" ] || [ ! -d "$dist11/aero.app" ]; then
  fail "successful package did not replace aero.app symlink with a directory"
fi
[ -x "$dist11/aero.app/Contents/MacOS/aero" ] || fail "symlink replacement app missing executable"
[ "$(cat "$case11/old target/data.txt")" = "target data" ] || fail "symlink target was modified or removed"
check_no_swap_leftovers "$dist11"
echo "ok 12: aero.app symlink target is preserved across rollback and replacement"

# ---------------------------------------------------------------------------
# 13. If restoring the previous bundle also fails, its hidden backup is kept
#     and reported instead of being deleted.
# ---------------------------------------------------------------------------
case12="$WORK/case 13 rollback failure"
dist12="$case12/Output Dir"
mkdir -p "$dist12/aero.app/Contents" "$dist12/keep"
printf 'must survive\n' > "$dist12/aero.app/Contents/marker.txt"
printf 'keep\n' > "$dist12/keep/note.txt"
if run_pkg "$case12.log" "$dist12" AERO_BUNDLE_WHISPER=0 \
    MOCK_FAIL_MV_DEST="$dist12/aero.app"; then
  fail "injected swap and rollback failures unexpectedly succeeded"
fi
assert_contains "$case12.log" "previous bundle preserved at"
[ ! -e "$dist12/aero.app" ] || fail "failed rollback unexpectedly left aero.app in place"
backup_found=0
for backup_dir in "$dist12"/.aero-app-backup.*; do
  if [ ! -d "$backup_dir/aero.app/Contents" ]; then continue; fi
  [ "$(cat "$backup_dir/aero.app/Contents/marker.txt")" = "must survive" ] \
    || fail "preserved backup bundle content changed"
  backup_found=$((backup_found + 1))
done
[ "$backup_found" = "1" ] || fail "failed rollback did not preserve exactly one backup bundle"
[ "$(cat "$dist12/keep/note.txt")" = "keep" ] || fail "rollback failure changed unrelated folder"
for leftover in "$dist12"/.aero-app.*; do
  if [ -e "$leftover" ] || [ -L "$leftover" ]; then
    fail "failed rollback left staging path behind: $leftover"
  fi
done
echo "ok 13: failed rollback preserves and reports the previous bundle backup"

# ---------------------------------------------------------------------------
# 14. AERO_BUNDLE_MODEL fails closed when neither shasum nor sha256sum exists
#     instead of skipping SHA-256 verification.
# ---------------------------------------------------------------------------
case13="$WORK/case 14 model without sha tools"
model13="$case13/model.bin"
mkdir -p "$case13"
dd if=/dev/null of="$model13" bs=1 seek=574041195 2>/dev/null
[ "$(wc -c < "$model13" | tr -d '[:space:]')" = "574041195" ] || fail "could not create sparse pinned-size model fixture"
no_sha_bin="$WORK/no-sha-bin"
mkdir -p "$no_sha_bin"
for tool in bash sh env awk basename cat chmod cp dirname grep mkdir mktemp mv rm sed tr uname wc; do
  tool_path=$(command -v "$tool" 2>/dev/null || true)
  [ -n "$tool_path" ] && ln -sf "$tool_path" "$no_sha_bin/$tool"
done
[ ! -e "$no_sha_bin/shasum" ] && [ ! -e "$no_sha_bin/sha256sum" ] \
  || fail "no-sha PATH unexpectedly contains a SHA-256 tool"
dist13="$case13/Output Dir"
if run_pkg "$case13.log" "$dist13" AERO_BUNDLE_WHISPER=0 \
    AERO_BUNDLE_MODEL="$model13" \
    "PATH=$MOCK_BIN:$no_sha_bin"; then
  fail "model packaging without shasum/sha256sum unexpectedly succeeded"
fi
assert_contains "$case13.log" "no shasum or sha256sum found"
assert_contains "$case13.log" "cannot verify SHA-256 of AERO_BUNDLE_MODEL"
[ ! -e "$dist13/aero.app" ] || fail "model verification failure left aero.app behind"
check_no_swap_leftovers "$dist13"
echo "ok 14: model SHA-256 verification fails closed without shasum or sha256sum"

# ---------------------------------------------------------------------------
# 15. A tiny pinned-model fixture succeeds against an isolated copy of the
#     packager that differs only in the model length and SHA-256 constants.
# ---------------------------------------------------------------------------
case14="$WORK/case 15 model success fixture"
mkdir -p "$case14"
model14="$case14/model.bin"
printf 'tiny aero model fixture 0001\n' > "$model14"
model14_size=$(wc -c < "$model14" | tr -d '[:space:]')
model14_sha=$(file_sha256 "$model14")
prod_sha_before=$(file_sha256 "$PACKAGER")
grep -Fxq 'MODEL_BYTES=574041195' "$PACKAGER" || fail "production MODEL_BYTES constant missing before fixture copy"
grep -Fxq 'MODEL_SHA256="394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"' "$PACKAGER" \
  || fail "production MODEL_SHA256 constant missing before fixture copy"
make_model_fixture_packager "$case14/package copy" "$model14_size" "$model14_sha"
[ "$(file_sha256 "$PACKAGER")" = "$prod_sha_before" ] || fail "model fixture copy changed production packager"
grep -Fxq 'MODEL_BYTES=574041195' "$PACKAGER" || fail "production MODEL_BYTES constant changed by fixture copy"
grep -Fxq 'MODEL_SHA256="394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"' "$PACKAGER" \
  || fail "production MODEL_SHA256 constant changed by fixture copy"
[ "$(file_sha256 "$case14/package copy/scripts/package-macos.sh")" != "$prod_sha_before" ] \
  || fail "isolated packager copy did not replace the model constants"
dist14="$case14/Output Dir"
TEST_PACKAGER="$case14/package copy/scripts/package-macos.sh" \
  run_pkg "$case14.log" "$dist14" \
    AERO_BUNDLE_WHISPER=0 \
    AERO_BUNDLE_MODEL="$model14" \
    AERO_VERSION=1.2.3 \
  || fail "tiny fixture model packaging failed: $(cat "$case14.log")"
bundled_model14="$dist14/aero.app/Contents/Resources/models/ggml-large-v3-turbo-q5_0.bin"
[ -f "$bundled_model14" ] || fail "tiny fixture model was not bundled"
[ "$(file_sha256 "$bundled_model14")" = "$model14_sha" ] || fail "bundled tiny fixture model hash changed"
assert_contains "$case14.log" "model    ggml-large-v3-turbo-q5_0.bin bundled in Contents/Resources/models"
check_signing "$case14/package copy/packaging/macos/aero.entitlements"
check_no_swap_leftovers "$dist14"
echo "ok 15: tiny pinned-model fixture bundles and signs successfully"

# ---------------------------------------------------------------------------
# 16. A same-length tiny model fixture with the wrong SHA-256 is rejected and
#     leaves no bundle or staging leftovers behind.
# ---------------------------------------------------------------------------
case15="$WORK/case 16 model mismatch fixture"
mkdir -p "$case15"
model15_good="$case15/good.bin"
model15_bad="$case15/bad.bin"
printf 'tiny aero model fixture 0001\n' > "$model15_good"
printf 'tiny aero model fixture 0002\n' > "$model15_bad"
[ "$(wc -c < "$model15_good" | tr -d '[:space:]')" = "$(wc -c < "$model15_bad" | tr -d '[:space:]')" ] \
  || fail "model mismatch fixtures must have equal length"
model15_size=$(wc -c < "$model15_good" | tr -d '[:space:]')
model15_good_sha=$(file_sha256 "$model15_good")
model15_bad_sha=$(file_sha256 "$model15_bad")
make_model_fixture_packager "$case15/package copy" "$model15_size" "$model15_good_sha"
dist15="$case15/Output Dir"
if TEST_PACKAGER="$case15/package copy/scripts/package-macos.sh" \
    run_pkg "$case15.log" "$dist15" \
      AERO_BUNDLE_WHISPER=0 \
      AERO_BUNDLE_MODEL="$model15_bad" \
      AERO_VERSION=1.2.3; then
  fail "tiny fixture model SHA-256 mismatch unexpectedly succeeded"
fi
assert_contains "$case15.log" "AERO_BUNDLE_MODEL failed SHA-256 verification"
assert_contains "$case15.log" "expected $model15_good_sha"
assert_contains "$case15.log" "got $model15_bad_sha"
[ ! -e "$dist15/aero.app" ] || fail "model mismatch failure left aero.app behind"
check_no_swap_leftovers "$dist15"
[ "$(file_sha256 "$PACKAGER")" = "$prod_sha_before" ] || fail "model fixture tests changed production packager"
grep -Fxq 'MODEL_BYTES=574041195' "$PACKAGER" || fail "production MODEL_BYTES constant changed during fixture tests"
grep -Fxq 'MODEL_SHA256="394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"' "$PACKAGER" \
  || fail "production MODEL_SHA256 constant changed during fixture tests"
echo "ok 16: tiny pinned-model fixture SHA-256 mismatch fails closed"

echo "All package-macos.sh regression cases passed."
