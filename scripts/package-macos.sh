#!/usr/bin/env bash
# Build dist/aero.app from a release binary on macOS.
# Optionally bundles an installed whisper-cli (with non-system dylibs and any
# required ggml dynamic backend modules) into Contents/Helpers and, when
# explicitly requested, the pinned Whisper model.
set -euo pipefail
umask 022

PROG=$(basename -- "$0")

usage() {
  cat <<EOF
Usage: $PROG [-h|--help] [BINARY]

Build a native macOS app bundle (dist/aero.app by default) from BINARY,
AERO_BIN, or target/release/aero (RELEASE_DIR and CARGO_TARGET_DIR are
honoured when neither BINARY nor AERO_BIN is set).

The bundle contains:
  aero.app/Contents/MacOS/aero
  aero.app/Contents/Info.plist
  aero.app/Contents/Resources/aero.icns
  aero.app/Contents/Resources/THIRD_PARTY_NOTICES.txt
  aero.app/Contents/Helpers/whisper-cli   (when bundled)
  aero.app/Contents/Helpers/*.dylib       (when bundled)
  aero.app/Contents/Helpers/libggml-*     (ggml backend modules when bundled)
  aero.app/Contents/Resources/models/ggml-large-v3-turbo-q5_0.bin
                                          (when AERO_BUNDLE_MODEL is set)

Environment:
  DIST_DIR             Output directory (default: <repo>/dist)
  AERO_BIN             Release executable to bundle (BINARY wins)
  RELEASE_DIR          Directory containing the release build
  CARGO_TARGET_DIR     Used as <dir>/release when RELEASE_DIR is unset
  AERO_VERSION         Bundle version (default: version in Cargo.toml)
  AERO_ICNS            Prebuilt .icns (default: built from assets/aero.png)
  AERO_BUNDLE_WHISPER  auto (default), 1 (require), or 0 (do not bundle)
  AERO_WHISPER_CLI     whisper-cli to bundle (default: whisper-cli on PATH)
  AERO_GGML_BACKEND_DIR
                       Optional override for the directory containing ggml
                       dynamic backend modules (libggml-*.so/.dylib)
  AERO_BUNDLE_MODEL    Optional pinned ggml-large-v3-turbo-q5_0.bin to bundle
  CODESIGN_IDENTITY    codesign identity (default: - for ad hoc signing)

Requires macOS with full Xcode (the Metal compiler is needed to build aero)
and the Xcode command line tools (codesign, iconutil, install_name_tool,
otool, plutil, sips, strings). AERO_BUNDLE_WHISPER=0 skips all Whisper
inspection and bundling. The app is signed with the hardened runtime and the
com.apple.security.device.audio-input entitlement. No notarization or Apple
Developer account is used.
EOF
}

die() {
  printf '%s: error: %s\n' "$PROG" "$*" >&2
  exit 1
}

say() {
  printf '%s: %s\n' "$PROG" "$*"
}

case "${1:-}" in
  -h|--help)
    usage
    exit 0
    ;;
  --)
    shift
    ;;
  -?*)
    printf '%s: error: unknown option: %s\n' "$PROG" "$1" >&2
    usage >&2
    exit 2
    ;;
esac
if [ "$#" -gt 1 ]; then
  usage >&2
  exit 2
fi

[ "$(uname -s)" = "Darwin" ] || die "this packager must run on macOS"

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/.." && pwd -P)

# Resolve the release binary the same way install-desktop.sh does.
BIN_SRC=${1:-${AERO_BIN:-}}
if [ -z "$BIN_SRC" ]; then
  if [ -n "${RELEASE_DIR:-}" ]; then
    RELEASE_DIR=${RELEASE_DIR%/}
  elif [ -n "${CARGO_TARGET_DIR:-}" ]; then
    RELEASE_DIR="${CARGO_TARGET_DIR%/}/release"
  else
    RELEASE_DIR="$REPO_ROOT/target/release"
  fi
  BIN_SRC="$RELEASE_DIR/aero"
fi
[ -f "$BIN_SRC" ] || die "binary not found: $BIN_SRC (build it with 'cargo build --release --locked')"
[ -x "$BIN_SRC" ] || die "binary is not executable: $BIN_SRC"
BIN_DIR=$(CDPATH='' cd -- "$(dirname -- "$BIN_SRC")" && pwd -P)
BIN_SRC="$BIN_DIR/$(basename -- "$BIN_SRC")"

# Version and output directory.
if [ -z "${AERO_VERSION:-}" ]; then
  AERO_VERSION=$(awk -F'"' '/^version[[:space:]]*=/{ print $2; exit }' "$REPO_ROOT/Cargo.toml")
fi
[ -n "$AERO_VERSION" ] || die "could not determine the version from Cargo.toml; set AERO_VERSION"
case "$AERO_VERSION" in
  *[!0-9A-Za-z._+-]*) die "invalid version string: $AERO_VERSION" ;;
esac

DIST_DIR=${DIST_DIR:-"$REPO_ROOT/dist"}
[ -n "$DIST_DIR" ] || die "DIST_DIR is empty"
case "$DIST_DIR" in
  /*) ;;
  *) DIST_DIR="$(pwd -P)/$DIST_DIR" ;;
esac
mkdir -p "$DIST_DIR"
DIST_DIR=$(CDPATH='' cd -- "$DIST_DIR" && pwd -P)
[ "$DIST_DIR" != "/" ] || die "DIST_DIR must not be the filesystem root"

# Preflight commands.
for tool in codesign cp mkdir mktemp mv rm sed; do
  command -v "$tool" >/dev/null 2>&1 || die "required command not found: $tool"
done

PLIST_SRC="$REPO_ROOT/packaging/macos/Info.plist"
ENTITLEMENTS_SRC="$REPO_ROOT/packaging/macos/aero.entitlements"
NOTICES_SRC="$REPO_ROOT/packaging/THIRD_PARTY_NOTICES.txt"
GGML_NOTICE_SRC="$REPO_ROOT/packaging/macos/GGML_LICENSE.txt"
PNG_SRC="$REPO_ROOT/assets/aero.png"
[ -f "$PLIST_SRC" ] || die "missing Info.plist template: $PLIST_SRC"
[ -f "$ENTITLEMENTS_SRC" ] || die "missing entitlements file: $ENTITLEMENTS_SRC"
[ -f "$NOTICES_SRC" ] || die "missing notices file: $NOTICES_SRC"

if [ -n "${AERO_ICNS:-}" ]; then
  [ -f "$AERO_ICNS" ] || die "AERO_ICNS is not a file: $AERO_ICNS"
else
  [ -f "$PNG_SRC" ] || die "missing icon source: $PNG_SRC"
  for tool in sips iconutil; do
    command -v "$tool" >/dev/null 2>&1 || die "required command not found: $tool (install Xcode command line tools)"
  done
fi

BUNDLE_WHISPER=${AERO_BUNDLE_WHISPER:-auto}
case "$BUNDLE_WHISPER" in
  auto|1|true|0|false) ;;
  *) die "AERO_BUNDLE_WHISPER must be auto, 1 or 0 (got: $BUNDLE_WHISPER)" ;;
esac

resolve_link() {
  # resolve_link PATH -> absolute path with symlinks resolved (bounded)
  local p i d t
  p=$1
  i=0
  while [ -L "$p" ]; do
    d=$(CDPATH='' cd -- "$(dirname -- "$p")" && pwd -P) || return 1
    t=$(readlink "$p") || return 1
    case "$t" in
      /*) p=$t ;;
      *) p="$d/$t" ;;
    esac
    i=$((i + 1))
    if [ "$i" -ge 40 ]; then
      printf '%s: error: too many symbolic links resolving %s\n' "$PROG" "$1" >&2
      return 1
    fi
  done
  d=$(CDPATH='' cd -- "$(dirname -- "$p")" && pwd -P) || return 1
  printf '%s/%s\n' "$d" "$(basename -- "$p")"
}

WHISPER_SRC=""
if [ "$BUNDLE_WHISPER" = "0" ] || [ "$BUNDLE_WHISPER" = "false" ]; then
  # Unbundled smoke builds (CI) must not inspect PATH or AERO_WHISPER_CLI,
  # nor require otool/install_name_tool/strings.
  :
else
  if [ -n "${AERO_WHISPER_CLI:-}" ]; then
    [ -f "$AERO_WHISPER_CLI" ] && [ -x "$AERO_WHISPER_CLI" ] || die "AERO_WHISPER_CLI is not an executable file: $AERO_WHISPER_CLI"
    WHISPER_SRC="$AERO_WHISPER_CLI"
  fi
  if [ -z "$WHISPER_SRC" ]; then
    WHISPER_SRC=$(command -v whisper-cli 2>/dev/null || true)
  fi
  if [ -z "$WHISPER_SRC" ] && { [ "$BUNDLE_WHISPER" = "1" ] || [ "$BUNDLE_WHISPER" = "true" ]; }; then
    die "AERO_BUNDLE_WHISPER=$BUNDLE_WHISPER but whisper-cli was not found; set AERO_WHISPER_CLI or install whisper.cpp (for example: brew install whisper-cpp)"
  fi
fi
if [ -n "$WHISPER_SRC" ]; then
  for tool in otool install_name_tool strings dd wc grep; do
    command -v "$tool" >/dev/null 2>&1 || die "required command not found: $tool (install Xcode command line tools)"
  done
  [ -f "$GGML_NOTICE_SRC" ] || die "missing ggml license notice: $GGML_NOTICE_SRC"
fi

MODEL_SRC=${AERO_BUNDLE_MODEL:-}
MODEL_NAME="ggml-large-v3-turbo-q5_0.bin"
MODEL_BYTES=574041195
MODEL_SHA256="394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"
if [ -n "$MODEL_SRC" ]; then
  [ -f "$MODEL_SRC" ] || die "AERO_BUNDLE_MODEL is not a file: $MODEL_SRC"
  model_size=$(wc -c < "$MODEL_SRC" | tr -d '[:space:]')
  [ "$model_size" = "$MODEL_BYTES" ] || die "AERO_BUNDLE_MODEL is $model_size bytes; expected $MODEL_BYTES bytes for $MODEL_NAME"
  if command -v shasum >/dev/null 2>&1; then
    model_sha=$(shasum -a 256 "$MODEL_SRC" | awk '{print $1}')
  elif command -v sha256sum >/dev/null 2>&1; then
    model_sha=$(sha256sum "$MODEL_SRC" | awk '{print $1}')
  else
    die "no shasum or sha256sum found; cannot verify SHA-256 of AERO_BUNDLE_MODEL"
  fi
  [ -n "$model_sha" ] || die "could not compute SHA-256 of AERO_BUNDLE_MODEL"
  if [ "$model_sha" != "$MODEL_SHA256" ]; then
    die "AERO_BUNDLE_MODEL failed SHA-256 verification (expected $MODEL_SHA256, got $model_sha)"
  fi
fi

# Stage inside DIST_DIR so the final move is atomic on the same filesystem.
DEST="$DIST_DIR/aero.app"
STAGE=$(mktemp -d "$DIST_DIR/.aero-app.XXXXXX")
BACKUP_DIR=""
BACKUP=""
SWAP_INSTALLED=0
ROLLBACK_HANDLED=0
PRESERVE_BACKUP=0

rollback_backup() {
  # Restore the previous bundle if it was moved aside before a failed swap.
  if [ "$SWAP_INSTALLED" = "1" ] || [ -z "$BACKUP" ]; then
    return 0
  fi
  if [ ! -e "$BACKUP" ] && [ ! -L "$BACKUP" ]; then
    return 0
  fi
  if [ -e "$DEST" ] || [ -L "$DEST" ]; then
    PRESERVE_BACKUP=1
    printf '%s: error: refusing to overwrite %s while restoring the previous bundle from %s\n' \
      "$PROG" "$DEST" "$BACKUP" >&2
    return 1
  fi
  if ! mv "$BACKUP" "$DEST"; then
    PRESERVE_BACKUP=1
    printf '%s: error: failed to restore the previous bundle from %s to %s\n' \
      "$PROG" "$BACKUP" "$DEST" >&2
    return 1
  fi
  BACKUP=""
  return 0
}

cleanup() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ "$SWAP_INSTALLED" != "1" ] && [ "$ROLLBACK_HANDLED" != "1" ]; then
    rollback_backup || true
  fi
  rm -rf "$STAGE" || true
  if [ -n "$BACKUP_DIR" ] && [ "$PRESERVE_BACKUP" != "1" ]; then
    rm -rf "$BACKUP_DIR" || true
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

APP="$STAGE/aero.app"
CONTENTS="$APP/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RESOURCES="$CONTENTS/Resources"
HELPERS="$CONTENTS/Helpers"
mkdir -p "$MACOS_DIR" "$RESOURCES"

# Executable, Info.plist and PkgInfo.
cp "$BIN_SRC" "$MACOS_DIR/aero"
chmod 0755 "$MACOS_DIR/aero"
sed "s/@VERSION@/$AERO_VERSION/g" "$PLIST_SRC" > "$CONTENTS/Info.plist"
chmod 0644 "$CONTENTS/Info.plist"
if command -v plutil >/dev/null 2>&1; then
  plutil -lint "$CONTENTS/Info.plist" >/dev/null || die "Info.plist failed plutil -lint"
fi
printf 'APPL????' > "$CONTENTS/PkgInfo"

# Real app icon from assets/aero.png (or a prebuilt AERO_ICNS).
if [ -n "${AERO_ICNS:-}" ]; then
  cp "$AERO_ICNS" "$RESOURCES/aero.icns"
  chmod 0644 "$RESOURCES/aero.icns"
else
  ICONSET="$STAGE/aero.iconset"
  mkdir -p "$ICONSET"
  while read -r icon_name icon_px; do
    [ -n "$icon_name" ] || continue
    sips -z "$icon_px" "$icon_px" "$PNG_SRC" --out "$ICONSET/$icon_name" >/dev/null
  done <<'ICONS'
icon_16x16.png 16
icon_16x16@2x.png 32
icon_32x32.png 32
icon_32x32@2x.png 64
icon_128x128.png 128
icon_128x128@2x.png 256
icon_256x256.png 256
icon_256x256@2x.png 512
icon_512x512.png 512
icon_512x512@2x.png 1024
ICONS
  iconutil -c icns "$ICONSET" -o "$RESOURCES/aero.icns"
  [ -s "$RESOURCES/aero.icns" ] || die "iconutil did not produce aero.icns"
  chmod 0644 "$RESOURCES/aero.icns"
fi
cp "$NOTICES_SRC" "$RESOURCES/THIRD_PARTY_NOTICES.txt"
chmod 0644 "$RESOURCES/THIRD_PARTY_NOTICES.txt"

# ---------------------------------------------------------------------------
# Optional whisper.cpp runtime
# ---------------------------------------------------------------------------

is_system_dep() {
  case "$1" in
    /usr/lib/*|/System/Library/*|/Library/Apple/*) return 0 ;;
    *) return 1 ;;
  esac
}

otool_deps() {
  # otool_deps FILE -> one dependency per line, preserving spaces in paths
  local od_out
  od_out=$(otool -L "$1") || return 1
  printf '%s\n' "$od_out" | awk '
    NR == 1 { next }
    {
      line = $0
      sub(/^[ \t]+/, "", line)
      if (line !~ / \(compatibility version /) next
      sub(/ \(compatibility version .*$/, "", line)
      if (line != "") print line
    }
  '
}

otool_rpaths() {
  # otool_rpaths FILE -> one LC_RPATH path per line, preserving spaces
  local or_out
  or_out=$(otool -l "$1") || return 1
  printf '%s\n' "$or_out" | awk '
    /^[ \t]*cmd LC_RPATH[ \t]*$/ { want = 1; next }
    want && /^[ \t]*path / {
      line = $0
      sub(/^[ \t]*path /, "", line)
      sub(/ \(offset [0-9]+\)[ \t]*$/, "", line)
      print line
      want = 0
      next
    }
    want && /^[ \t]*cmd / { want = 0 }
  '
}

resolve_dep() {
  # resolve_dep DEST_FILE ORIGINAL_SOURCE DEP -> prints resolved source path
  local r_file r_orig_src r_dep r_orig_dir r_cli_dir r_tail r_candidate
  local r_rpath r_expanded r_rpaths
  r_file=$1
  r_orig_src=$2
  r_dep=$3
  r_orig_dir=${r_orig_src%/*}
  r_cli_dir=$WHISPER_ORIG_DIR
  case "$r_dep" in
    @loader_path/*)
      r_tail=${r_dep#@loader_path/}
      r_candidate="$r_orig_dir/$r_tail"
      if [ -f "$r_candidate" ]; then resolve_link "$r_candidate"; return $?; fi
      ;;
    @executable_path/*)
      r_tail=${r_dep#@executable_path/}
      r_candidate="$r_cli_dir/$r_tail"
      if [ -f "$r_candidate" ]; then resolve_link "$r_candidate"; return $?; fi
      ;;
    @rpath/*)
      r_tail=${r_dep#@rpath/}
      r_rpaths=$(otool_rpaths "$r_file") || return 1
      while IFS= read -r r_rpath; do
        [ -n "$r_rpath" ] || continue
        case "$r_rpath" in
          @loader_path) r_expanded="$r_orig_dir" ;;
          @loader_path/*) r_expanded="$r_orig_dir/${r_rpath#@loader_path/}" ;;
          @executable_path) r_expanded="$r_cli_dir" ;;
          @executable_path/*) r_expanded="$r_cli_dir/${r_rpath#@executable_path/}" ;;
          *) r_expanded="$r_rpath" ;;
        esac
        r_candidate="$r_expanded/$r_tail"
        if [ -f "$r_candidate" ]; then resolve_link "$r_candidate"; return $?; fi
      done <<EOF
$r_rpaths
EOF
      # Fall back to the original directory if rpaths point elsewhere.
      r_candidate="$r_orig_dir/$r_tail"
      if [ -f "$r_candidate" ]; then resolve_link "$r_candidate"; return $?; fi
      ;;
    /*)
      if [ -f "$r_dep" ]; then resolve_link "$r_dep"; return $?; fi
      ;;
    *)
      r_candidate="$r_orig_dir/$r_dep"
      if [ -f "$r_candidate" ]; then resolve_link "$r_candidate"; return $?; fi
      ;;
  esac
  return 1
}

BUNDLE_BASE=()
BUNDLE_SRC=()
BUNDLE_KIND=()
BUNDLE_COUNT=0

find_bundled_base() {
  local fb_base fb_i=0
  fb_base=$1
  while [ "$fb_i" -lt "$BUNDLE_COUNT" ]; do
    if [ "${BUNDLE_BASE[$fb_i]}" = "$fb_base" ]; then
      printf '%s\n' "$fb_i"
      return 0
    fi
    fb_i=$((fb_i + 1))
  done
  return 1
}

add_bundle() {
  BUNDLE_BASE[BUNDLE_COUNT]=$1
  BUNDLE_SRC[BUNDLE_COUNT]=$2
  BUNDLE_KIND[BUNDLE_COUNT]=$3
  BUNDLE_COUNT=$((BUNDLE_COUNT + 1))
}

QUEUE_DEST=()
QUEUE_SRC=()
QUEUE_COUNT=0
QUEUE_POS=0

queue_add() {
  QUEUE_DEST[QUEUE_COUNT]=$1
  QUEUE_SRC[QUEUE_COUNT]=$2
  QUEUE_COUNT=$((QUEUE_COUNT + 1))
}

process_queue() {
  local file orig_src dep base replacement resolved found_idx existing_src deps
  while [ "$QUEUE_POS" -lt "$QUEUE_COUNT" ]; do
    file=${QUEUE_DEST[$QUEUE_POS]}
    orig_src=${QUEUE_SRC[$QUEUE_POS]}
    QUEUE_POS=$((QUEUE_POS + 1))
    deps=$(otool_deps "$file") || die "otool -L failed for $file"
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      # A dylib's own LC_ID_DYLIB is listed by otool -L; we already set it.
      if [ "$dep" = "@loader_path/${file##*/}" ]; then
        continue
      fi
      if is_system_dep "$dep"; then
        continue
      fi
      base=${dep##*/}
      [ -n "$base" ] || die "invalid dependency '$dep' referenced by ${file#"$STAGE"/}"
      replacement="@loader_path/$base"
      resolved=$(resolve_dep "$file" "$orig_src" "$dep") || true
      if [ -z "$resolved" ]; then
        die "missing non-system dependency '$dep' referenced by ${file#"$STAGE"/} (from $orig_src); set AERO_BUNDLE_WHISPER=0 or provide a complete whisper-cli runtime"
      fi
      if is_system_dep "$resolved"; then
        if [ "$dep" != "$resolved" ]; then
          install_name_tool -change "$dep" "$resolved" "$file" || die "install_name_tool -change failed for $file"
        fi
        continue
      fi
      if found_idx=$(find_bundled_base "$base"); then
        existing_src=${BUNDLE_SRC[$found_idx]}
        if [ "$existing_src" != "$resolved" ]; then
          die "non-system dylib basename collision for '$base': '$existing_src' vs '$resolved' (referenced by ${file#"$STAGE"/})"
        fi
        if [ "$dep" != "$replacement" ]; then
          install_name_tool -change "$dep" "$replacement" "$file" || die "install_name_tool -change failed for $file"
        fi
        continue
      fi
      if [ "$base" = "whisper-cli" ]; then
        die "non-system dependency '$dep' collides with the bundled helper name"
      fi
      cp "$resolved" "$HELPERS/$base" || die "failed to copy dependency $resolved"
      chmod 0755 "$HELPERS/$base"
      install_name_tool -id "$replacement" "$HELPERS/$base" 2>/dev/null || true
      if [ "$dep" != "$replacement" ]; then
        install_name_tool -change "$dep" "$replacement" "$file" || die "install_name_tool -change failed for $file"
      fi
      add_bundle "$base" "$resolved" "dylib"
      queue_add "$HELPERS/$base" "$resolved"
      DYLIB_COUNT=$((DYLIB_COUNT + 1))
    done <<EOF
$deps
EOF
  done
}

module_dir_has_cpu() {
  local md_mod
  for md_mod in "$1"/libggml-cpu*.so "$1"/libggml-cpu*.dylib; do
    if [ -f "$md_mod" ]; then return 0; fi
  done
  return 1
}

module_dir_has_any() {
  local md_mod md_base
  for md_mod in "$1"/libggml-*.so "$1"/libggml-*.dylib; do
    [ -f "$md_mod" ] || continue
    md_base=${md_mod##*/}
    case "$md_base" in
      libggml-base*) continue ;;
    esac
    return 0
  done
  return 1
}

canonical_dir() {
  [ -d "$1" ] || return 1
  (CDPATH='' cd -- "$1" && pwd -P)
}

CAND_DIR=()
CAND_COUNT=0
cand_add() {
  local ca_raw ca_dir ca_i=0
  ca_raw=$1
  [ -n "$ca_raw" ] || return 0
  ca_dir=$(canonical_dir "$ca_raw") || return 0
  while [ "$ca_i" -lt "$CAND_COUNT" ]; do
    if [ "${CAND_DIR[$ca_i]}" = "$ca_dir" ]; then return 0; fi
    ca_i=$((ca_i + 1))
  done
  CAND_DIR[CAND_COUNT]=$ca_dir
  CAND_COUNT=$((CAND_COUNT + 1))
}

discover_backend_dir() {
  local i dest src src_dir rp expanded strline rel
  local explicit=${AERO_GGML_BACKEND_DIR:-}
  if [ -n "$explicit" ]; then
    [ -d "$explicit" ] || die "AERO_GGML_BACKEND_DIR is not a directory: $explicit"
    module_dir_has_cpu "$explicit" || die "AERO_GGML_BACKEND_DIR=$explicit does not contain a ggml CPU backend module (libggml-cpu*.so or .dylib)"
    cand_add "$explicit"
  fi
  i=0
  while [ "$i" -lt "$QUEUE_COUNT" ]; do
    dest=${QUEUE_DEST[$i]}
    src=${QUEUE_SRC[$i]}
    src_dir=${src%/*}
    for rel in \
        "$src_dir/../libexec" \
        "$src_dir/../libexec/ggml" \
        "$src_dir/../lib" \
        "$src_dir/../lib/ggml" \
        "$src_dir" \
        "$WHISPER_ORIG_DIR/../libexec" \
        "$WHISPER_ORIG_DIR/../lib"; do
      cand_add "$rel"
    done
    rp=$(otool_rpaths "$dest" 2>/dev/null || true)
    while IFS= read -r rp; do
      [ -n "$rp" ] || continue
      case "$rp" in
        @loader_path) expanded="$src_dir" ;;
        @loader_path/*) expanded="$src_dir/${rp#@loader_path/}" ;;
        @executable_path) expanded="$WHISPER_ORIG_DIR" ;;
        @executable_path/*) expanded="$WHISPER_ORIG_DIR/${rp#@executable_path/}" ;;
        *) expanded="$rp" ;;
      esac
      cand_add "$expanded"
      cand_add "$expanded/ggml"
    done <<EOF
$rp
EOF
    while IFS= read -r strline; do
      [ -n "$strline" ] || continue
      if [ -d "$strline" ]; then
        cand_add "$strline"
      fi
    done <<EOF
$(strings -a "$dest" | awk '/^\// { print }')
EOF
    i=$((i + 1))
  done

  MODULE_DIR=""
  FALLBACK_MODULE_DIR=""
  i=0
  while [ "$i" -lt "$CAND_COUNT" ]; do
    if module_dir_has_cpu "${CAND_DIR[$i]}"; then
      MODULE_DIR=${CAND_DIR[$i]}
      break
    fi
    if [ -z "$FALLBACK_MODULE_DIR" ] && module_dir_has_any "${CAND_DIR[$i]}"; then
      FALLBACK_MODULE_DIR=${CAND_DIR[$i]}
    fi
    i=$((i + 1))
  done
  if [ -z "$MODULE_DIR" ] && [ -n "$FALLBACK_MODULE_DIR" ]; then
    die "found ggml backend modules in $FALLBACK_MODULE_DIR but no CPU backend module (libggml-cpu*.so or .dylib); refusing to emit a broken helper"
  fi
  if [ -z "$MODULE_DIR" ]; then
    die "whisper-cli uses runtime-loaded ggml backends (GGML_BACKEND_DL) but no ggml backend module directory with a CPU module was found; install whisper.cpp with its ggml modules (for example: brew install whisper-cpp ggml), set AERO_GGML_BACKEND_DIR, build a self-contained static whisper-cli, or set AERO_BUNDLE_WHISPER=0"
  fi
}

neutralize_backend_dir_strings() {
  # Remove the build-machine GGML_BACKEND_DIR literal from a copied binary so
  # the runtime loader cannot silently prefer Homebrew's libexec over the
  # bundled modules beside whisper-cli.
  local file off str len canon list filt
  file=$1
  list="$STAGE/backend-strings.txt"
  filt="$STAGE/backend-strings.filtered"
  strings -a -t d "$file" > "$list" || die "strings failed for $file"
  awk '
    /^[ \t]*[0-9][0-9]*[ \t]/ {
      line = $0
      sub(/^[ \t]*/, "", line)
      off = line
      sub(/[ \t].*$/, "", off)
      str = line
      sub(/^[0-9][0-9]*[ \t]+/, "", str)
      if (str ~ /^\//) {
        printf "%s\t%s\n", off, str
      }
    }
  ' "$list" > "$filt"
  while IFS=$'\t' read -r off str; do
    [ -n "$off" ] || continue
    [ -d "$str" ] || continue
    canon=$(canonical_dir "$str") || continue
    if [ "$canon" = "$MODULE_DIR" ]; then
      len=$(printf '%s' "$str" | wc -c | tr -d '[:space:]')
      if [ "$len" -gt 0 ]; then
        dd if=/dev/zero of="$file" bs=1 seek="$off" count="$len" conv=notrunc 2>/dev/null || die "failed to neutralize baked backend path in $file"
      fi
    fi
  done < "$filt"
  rm -f "$list" "$filt"
}

WHISPER_BUNDLED=0
WHISPER_DYNAMIC_BACKENDS=0
DYLIB_COUNT=0
MODULE_COUNT=0
MODULE_DIR=""
if [ -n "$WHISPER_SRC" ]; then
  WHISPER_REAL=$(resolve_link "$WHISPER_SRC") || die "could not resolve whisper-cli path: $WHISPER_SRC"
  WHISPER_ORIG_DIR=${WHISPER_REAL%/*}
  mkdir -p "$HELPERS"
  cp "$WHISPER_REAL" "$HELPERS/whisper-cli" || die "failed to copy whisper-cli from $WHISPER_REAL"
  chmod 0755 "$HELPERS/whisper-cli"

  queue_add "$HELPERS/whisper-cli" "$WHISPER_REAL"
  process_queue

  HAS_GGML_SHARED=0
  HAS_LINKED_CPU=0
  i=0
  while [ "$i" -lt "$BUNDLE_COUNT" ]; do
    case "${BUNDLE_BASE[$i]}" in
      libggml*) HAS_GGML_SHARED=1 ;;
    esac
    case "${BUNDLE_BASE[$i]}" in
      libggml-cpu*) HAS_LINKED_CPU=1 ;;
    esac
    i=$((i + 1))
  done

  if [ "$HAS_GGML_SHARED" = "1" ] && [ "$HAS_LINKED_CPU" = "0" ]; then
    WHISPER_DYNAMIC_BACKENDS=1
    discover_backend_dir
    for mod in "$MODULE_DIR"/libggml-*.so "$MODULE_DIR"/libggml-*.dylib; do
      [ -f "$mod" ] || continue
      mod_base=${mod##*/}
      case "$mod_base" in
        libggml-base*) continue ;;
      esac
      resolved_mod=$(resolve_link "$mod") || die "could not resolve ggml backend module: $mod"
      if found_idx=$(find_bundled_base "$mod_base"); then
        existing_src=${BUNDLE_SRC[$found_idx]}
        if [ "$existing_src" != "$resolved_mod" ]; then
          die "non-system dylib basename collision for '$mod_base': '$existing_src' vs '$resolved_mod'"
        fi
        continue
      fi
      cp "$resolved_mod" "$HELPERS/$mod_base" || die "failed to copy ggml backend module $mod_base"
      chmod 0755 "$HELPERS/$mod_base"
      install_name_tool -id "@loader_path/$mod_base" "$HELPERS/$mod_base" 2>/dev/null || true
      add_bundle "$mod_base" "$resolved_mod" "module"
      queue_add "$HELPERS/$mod_base" "$resolved_mod"
      MODULE_COUNT=$((MODULE_COUNT + 1))
    done
    if [ "$MODULE_COUNT" -eq 0 ]; then
      die "no ggml backend modules were copied from $MODULE_DIR"
    fi
    process_queue
  fi

  ALL_FILE=()
  ALL_COUNT=0
  i=0
  while [ "$i" -lt "$BUNDLE_COUNT" ]; do
    ALL_FILE[ALL_COUNT]="$HELPERS/${BUNDLE_BASE[$i]}"
    ALL_COUNT=$((ALL_COUNT + 1))
    i=$((i + 1))
  done
  ALL_FILE[ALL_COUNT]="$HELPERS/whisper-cli"
  ALL_COUNT=$((ALL_COUNT + 1))

  # Strip every LC_RPATH: all non-system references now use @loader_path, so
  # retaining Homebrew/Cellar rpaths would only be an accidental fallback.
  i=0
  while [ "$i" -lt "$ALL_COUNT" ]; do
    file=${ALL_FILE[$i]}
    rps=$(otool_rpaths "$file") || die "otool -l failed for $file"
    while IFS= read -r rp; do
      [ -n "$rp" ] || continue
      install_name_tool -delete_rpath "$rp" "$file" || die "failed to remove LC_RPATH '$rp' from $file"
    done <<EOF
$rps
EOF
    i=$((i + 1))
  done

  if [ "$WHISPER_DYNAMIC_BACKENDS" = "1" ]; then
    i=0
    while [ "$i" -lt "$ALL_COUNT" ]; do
      neutralize_backend_dir_strings "${ALL_FILE[$i]}"
      i=$((i + 1))
    done
  fi

  # Verify the final bundled dependency graph before signing anything.
  i=0
  while [ "$i" -lt "$ALL_COUNT" ]; do
    file=${ALL_FILE[$i]}
    deps=$(otool_deps "$file") || die "otool -L failed for $file"
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      if [ "$dep" = "@loader_path/${file##*/}" ]; then continue; fi
      if is_system_dep "$dep"; then continue; fi
      case "$dep" in
        @loader_path/*) tail=${dep#@loader_path/} ;;
        *) die "bundled ${file#"$STAGE"/} retains non-local dependency '$dep'" ;;
      esac
      case "$tail" in
        ''|*/*|.|..) die "bundled ${file#"$STAGE"/} has invalid dependency '$dep'" ;;
      esac
      [ -f "$HELPERS/$tail" ] || die "bundled ${file#"$STAGE"/} references missing sibling '$tail'"
    done <<EOF
$deps
EOF
    rps=$(otool_rpaths "$file") || die "otool -l failed for $file"
    if [ -n "$rps" ]; then
      die "bundled ${file#"$STAGE"/} still has accidental LC_RPATH entries: $rps"
    fi
    i=$((i + 1))
  done
  if [ "$WHISPER_DYNAMIC_BACKENDS" = "1" ]; then
    found_cpu=0
    i=0
    while [ "$i" -lt "$BUNDLE_COUNT" ]; do
      if [ "${BUNDLE_KIND[$i]}" = "module" ]; then
        case "${BUNDLE_BASE[$i]}" in
          libggml-cpu*) found_cpu=1 ;;
        esac
      fi
      i=$((i + 1))
    done
    [ "$found_cpu" = "1" ] || die "bundled ggml backend modules do not include a CPU backend"
  fi
  WHISPER_BUNDLED=1
fi

# Optional pinned Whisper model for fully offline packages.
MODEL_BUNDLED=0
if [ -n "$MODEL_SRC" ]; then
  mkdir -p "$RESOURCES/models"
  cp "$MODEL_SRC" "$RESOURCES/models/$MODEL_NAME"
  chmod 0644 "$RESOURCES/models/$MODEL_NAME"
  MODEL_BUNDLED=1
fi

if [ "$WHISPER_BUNDLED" = "1" ]; then
  {
    printf '\n\n'
    cat "$GGML_NOTICE_SRC"
  } >> "$RESOURCES/THIRD_PARTY_NOTICES.txt"
fi

# ---------------------------------------------------------------------------
# Code signing: hardened runtime + audio-input entitlement on the app, ad hoc
# by default. Nested whisper helper code is signed first so the bundle seal
# covers valid nested code; it is not hardened (ad hoc helpers load the ad hoc
# dylibs/modules beside them without library-validation restrictions).
# ---------------------------------------------------------------------------

validate_whisper_bundle() {
  local helper smoke out err trace status
  helper="$HELPERS/whisper-cli"
  smoke="$STAGE/whisper-smoke"
  mkdir -p "$smoke/home"
  out="$smoke/help.out"
  err="$smoke/help.err"
  if ! env -i PATH=/usr/bin:/bin HOME="$smoke/home" TMPDIR="$smoke" \
      "$helper" --help >"$out" 2>"$err"; then
    die "bundled whisper-cli failed capability check (--help exited non-zero): $(tr '\n' ' ' < "$err")"
  fi
  if grep -E 'Library not loaded|Symbol not found|no suitable image found|image not found' \
      "$out" "$err" >/dev/null 2>&1; then
    die "bundled whisper-cli failed capability check (dynamic loader error): $(tr '\n' ' ' < "$err")"
  fi
  if [ "$WHISPER_DYNAMIC_BACKENDS" = "1" ]; then
    # whisper-cli calls ggml_backend_load_all() after validating the model file
    # exists but before parsing it. A deliberately invalid model reaches that
    # call; DYLD_PRINT_LIBRARIES then proves the bundled CPU module was dlopened
    # and that no original Homebrew/Cellar path was used.
    printf '\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0' > "$smoke/model.bin"
    printf 'RIFF\0\0\0\0WAVE' > "$smoke/audio.wav"
    trace="$smoke/probe.err"
    status=0
    env -i PATH=/usr/bin:/bin HOME="$smoke/home" TMPDIR="$smoke" \
      DYLD_PRINT_LIBRARIES=1 "$helper" -m "$smoke/model.bin" \
      -f "$smoke/audio.wav" >"$smoke/probe.out" 2>"$trace" || status=$?
    if [ "$status" -eq 126 ] || [ "$status" -eq 127 ] || [ "$status" -ge 128 ]; then
      die "bundled whisper-cli capability probe failed with status $status: $(tr '\n' ' ' < "$trace")"
    fi
    if grep -E 'Library not loaded|Symbol not found|no suitable image found|image not found' \
        "$smoke/probe.out" "$trace" >/dev/null 2>&1; then
      die "bundled whisper-cli capability probe reported a dynamic loader error: $(tr '\n' ' ' < "$trace")"
    fi
    if ! grep -Fq "$HELPERS/libggml-cpu" "$trace" "$smoke/probe.out"; then
      die "bundled whisper-cli capability probe did not load a bundled ggml CPU backend module from $HELPERS"
    fi
    if [ -n "$MODULE_DIR" ] && grep -Fq "$MODULE_DIR/" "$trace"; then
      die "bundled whisper-cli capability probe loaded ggml backends from $MODULE_DIR instead of Contents/Helpers"
    fi
  fi
  rm -rf "$smoke"
}

CODESIGN_IDENTITY=${CODESIGN_IDENTITY:--}
if [ "$WHISPER_BUNDLED" = "1" ]; then
  i=0
  while [ "$i" -lt "$ALL_COUNT" ]; do
    file=${ALL_FILE[$i]}
    codesign --force --sign "$CODESIGN_IDENTITY" "$file" || die "codesign failed for $file"
    i=$((i + 1))
  done
  i=0
  while [ "$i" -lt "$ALL_COUNT" ]; do
    file=${ALL_FILE[$i]}
    codesign --verify --strict "$file" || die "codesign verification failed for $file"
    i=$((i + 1))
  done
fi
codesign --force --options runtime --entitlements "$ENTITLEMENTS_SRC" \
  --sign "$CODESIGN_IDENTITY" "$APP" || die "codesign failed for app bundle"
codesign --verify --deep --strict "$APP" || die "codesign verification failed"
if [ "$WHISPER_BUNDLED" = "1" ]; then
  validate_whisper_bundle
fi

# Replace any previous bundle by moving it aside first, installing the staged
# bundle, and restoring the backup if installation fails. Unrelated entries and
# symlinks in DIST_DIR are never removed or followed.
if [ -e "$DEST" ] || [ -L "$DEST" ]; then
  BACKUP_DIR=$(mktemp -d "$DIST_DIR/.aero-app-backup.XXXXXX") || \
    die "could not create a backup directory in $DIST_DIR"
  BACKUP="$BACKUP_DIR/aero.app"
  if ! mv "$DEST" "$BACKUP"; then
    if [ -e "$BACKUP" ] || [ -L "$BACKUP" ]; then
      PRESERVE_BACKUP=1
      die "failed to move the previous bundle aside: $DEST (previous bundle preserved at $BACKUP)"
    fi
    die "failed to move the previous bundle aside: $DEST"
  fi
fi
if ! mv "$APP" "$DEST"; then
  if [ -n "$BACKUP" ]; then
    ROLLBACK_HANDLED=1
    if ! rollback_backup; then
      die "failed to install the packaged bundle at $DEST; previous bundle preserved at $BACKUP"
    fi
  fi
  die "failed to install the packaged bundle at $DEST"
fi
SWAP_INSTALLED=1
if [ -n "$BACKUP_DIR" ]; then
  if rm -rf "$BACKUP_DIR"; then
    BACKUP_DIR=""
  else
    PRESERVE_BACKUP=1
    say "warning: packaged $DEST but could not remove the previous bundle backup: $BACKUP_DIR"
  fi
fi

printf 'Packaged %s\n' "$DEST"
printf '  version  %s\n' "$AERO_VERSION"
printf '  binary   %s\n' "$BIN_SRC"
if [ "$WHISPER_BUNDLED" = "1" ]; then
  if [ "$WHISPER_DYNAMIC_BACKENDS" = "1" ]; then
    printf '  speech   whisper-cli bundled in Contents/Helpers (%s shared librar%s, %s ggml backend module%s)\n' \
      "$DYLIB_COUNT" "$([ "$DYLIB_COUNT" = "1" ] && printf 'y' || printf 'ies')" \
      "$MODULE_COUNT" "$([ "$MODULE_COUNT" = "1" ] && printf 'e' || printf 'es')"
  elif [ "$DYLIB_COUNT" = "0" ]; then
    printf '  speech   whisper-cli bundled in Contents/Helpers (self-contained)\n'
  else
    printf '  speech   whisper-cli bundled in Contents/Helpers (%s shared librar%s)\n' \
      "$DYLIB_COUNT" "$([ "$DYLIB_COUNT" = "1" ] && printf 'y' || printf 'ies')"
  fi
else
  printf '  speech   whisper-cli not bundled; aero will use PATH, AERO_WHISPER_CLI, or app data\n'
fi
if [ "$MODEL_BUNDLED" = "1" ]; then
  printf '  model    %s bundled in Contents/Resources/models\n' "$MODEL_NAME"
else
  printf '  model    not bundled; provision in aero or place %s in ~/Library/Application Support/aero/models\n' "$MODEL_NAME"
fi
if [ "$CODESIGN_IDENTITY" = "-" ]; then
  printf '  signing  ad hoc + hardened runtime, audio-input entitlement (not notarized)\n'
else
  printf '  signing  %s + hardened runtime, audio-input entitlement (not notarized)\n' "$CODESIGN_IDENTITY"
fi
