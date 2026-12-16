#!/usr/bin/env bash
# Rebuild docs/design.pdf from docs/design.html with headless Chrome or Chromium.
#
# Offline only. No server, no remote fonts, scripts, images or network calls.
# Relative images and links in design.html resolve from docs/, so refreshed
# captures in docs/screens/ and plates in docs/visuals/ are picked up simply
# by running this script again.
#
# Usage, from the repository root or any other directory:
#   docs/export-design.sh
#
# Optional environment variables:
#   CHROME=/path/to/chrome     Chromium-based browser to run headless
#   PDFINFO=/path/to/pdfinfo   Poppler pdfinfo (page count and page size checks)
#   PDFTOTEXT=/path/to/pdftotext   Poppler pdftotext (selectable text check)
#
# Flow:
#   1. Fail closed if docs/design.pdf is a directory, symlink or non-regular.
#   2. Run docs/design_export.py preflight/stage: parse design.html and every
#      referenced SVG/CSS resource, reject unsafe paths/symlinks/network/active
#      content, copy only allowlisted local files into a fresh staging tree,
#      remove scripts, inline validated images, and inject a strict CSP.
#   3. Run headless Chrome against the staged document with an isolated
#      profile/HOME, sandbox enabled, no broad file-access or sandbox-disabling
#      switches, and background networking disabled.
#   4. Verify the temporary PDF with Poppler (if available), check that it has
#      no URI/action/file-path leaks, then atomically replace docs/design.pdf
#      from a same-filesystem temporary file.
#
# Preflight runs before the browser. If any check fails, docs/design.pdf is
# left untouched and temporary files are removed.

set -euo pipefail

die() {
  echo "export-design: $*" >&2
  exit 1
}

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
cd "$here"

html="$here/design.html"
out_pdf="$here/design.pdf"
helper="$here/design_export.py"

[ -f "$html" ] || die "design.html was not found in $here"
[ -f "$helper" ] || die "design_export.py helper was not found in $here"
command -v python3 >/dev/null 2>&1 || die "python3 is required for the preflight/staging helper"

# ---------------------------------------------------------------------------
# 0. Refuse unsafe output paths before doing any work.
# ---------------------------------------------------------------------------
python3 "$helper" check-output --dest "$out_pdf" \
  || die "unsafe output path for design.pdf; nothing was changed"

tmp="$(mktemp -d "${TMPDIR:-/tmp}/aero-design-export.XXXXXX")" \
  || die "could not create a temporary directory for the design export"
chrome_tmp=""
cleanup() {
  [ -z "$chrome_tmp" ] || rm -rf -- "$chrome_tmp"
  [ -z "$tmp" ] || rm -rf -- "$tmp"
}
trap cleanup EXIT HUP INT TERM

# ---------------------------------------------------------------------------
# 1. Offline parsed preflight + strictly staged local-only input tree.
#    The committed PDF is not touched on any failure.
# ---------------------------------------------------------------------------
stage="$tmp/site"
meta="$tmp/stage-meta.txt"
if ! python3 "$helper" stage --docs "$here" --stage "$stage" >"$meta"; then
  die "preflight failed; design.pdf was not changed"
fi

meta_value() {
  local key="$1"
  sed -n "s/^${key}=//p" "$meta" | head -n 1
}

expected_pages="$(meta_value pages)"
images_count="$(meta_value images)"
screens_count="$(meta_value screens)"
plates_count="$(meta_value plates)"
assets_count="$(meta_value assets)"
scripts_removed="$(meta_value scripts_removed)"
staged_uri="$(meta_value staged_uri)"
case "$expected_pages" in
  ''|*[!0-9]*) die "preflight produced an invalid page count; design.pdf was not changed" ;;
esac
[ "$expected_pages" -ge 1 ] || die "no sheet sections found in design.html; design.pdf was not changed"
[ -n "$staged_uri" ] || die "preflight did not produce a staged document URI"
[ -f "$stage/docs/design.html" ] || die "staged design.html is missing; design.pdf was not changed"

# ---------------------------------------------------------------------------
# 2. Locate a Chromium-based browser for the local file export.
# ---------------------------------------------------------------------------
chrome="${CHROME:-}"
if [ -z "$chrome" ]; then
  for candidate in google-chrome google-chrome-stable chromium chromium-browser; do
    if command -v "$candidate" >/dev/null 2>&1; then
      chrome="$(command -v "$candidate")"
      break
    fi
  done
fi
if [ -z "$chrome" ]; then
  die "install Google Chrome or Chromium, or set CHROME=/path/to/chrome"
fi
if [ ! -x "$chrome" ]; then
  die "CHROME is not executable: $chrome"
fi

# ---------------------------------------------------------------------------
# 3. Export one 15in x 9.375in page per sheet (1440 x 900 CSS px at 96 dpi).
#    --no-pdf-header-footer keeps the printout free of browser headers and URLs.
#    Sandbox stays enabled; broad file-access and sandbox-disabling switches
#    are intentionally absent. Actual tested NixOS path:
#    /run/current-system/sw/bin/google-chrome
#    (Google Chrome 159.0.8154.58), headless, sandboxed, offline.
# ---------------------------------------------------------------------------
log="$tmp/chrome.log"
tmp_pdf="$tmp/design.pdf"

# Chrome's Unix-domain SingletonSocket lives below its profile/runtime path,
# and sockaddr_un caps that path near 100 characters. A long user TMPDIR can
# therefore break an otherwise valid export. On Unix, give Chrome its own
# short private (0700) root; keep the main staging temp under TMPDIR exactly as
# requested. On Windows shells keep the single private temp root.
case "$(uname -s 2>/dev/null || true)" in
  MINGW*|MSYS*|CYGWIN*) chrome_tmp="$tmp" ;;
  *)
    chrome_parent=""
    for candidate in "${TMPDIR:-}" /tmp /var/tmp; do
      [ -n "$candidate" ] || continue
      case "$candidate" in
        /*) ;;
        *) continue ;;
      esac
      [ "$candidate" != "/" ] || continue
      # "$root/aero-chrome.XXXXXX/profile/SingletonSocket" adds about 45
      # characters, so keep the parent well below the socket path limit.
      [ "${#candidate}" -le 45 ] || continue
      if [ -d "$candidate" ] && [ -w "$candidate" ] && [ -x "$candidate" ]; then
        chrome_parent="$candidate"
        break
      fi
    done
    [ -n "$chrome_parent" ] || die "no short private temporary directory is available for headless Chrome"
    chrome_tmp="$(umask 077; mktemp -d "$chrome_parent/aero-chrome.XXXXXX")" \
      || die "could not create a private temporary directory for headless Chrome"
    chmod 700 "$chrome_tmp" || die "could not secure the Chrome temporary directory"
    chrome_uid="$(stat -c '%u' "$chrome_tmp" 2>/dev/null || stat -f '%u' "$chrome_tmp" 2>/dev/null || true)"
    [ "$chrome_uid" = "$(id -u)" ] || die "unsafe ownership on the Chrome temporary directory"
    [ "${#chrome_tmp}" -le 64 ] || die "Chrome temporary directory path is too long"
    ;;
esac

profile="$chrome_tmp/profile"
home_dir="$chrome_tmp/home"
mkdir -p "$chrome_tmp/config" "$chrome_tmp/cache" "$chrome_tmp/data" "$chrome_tmp/runtime" "$chrome_tmp/chrome-tmp" "$home_dir" "$profile"
chmod 700 "$chrome_tmp" "$profile" "$home_dir" "$chrome_tmp/config" "$chrome_tmp/cache" "$chrome_tmp/data" "$chrome_tmp/runtime" "$chrome_tmp/chrome-tmp"

if ! (
  cd "$chrome_tmp"
  env -i \
    PATH="${PATH:-/usr/bin:/bin}" \
    LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}" \
    HOME="$home_dir" \
    XDG_CONFIG_HOME="$chrome_tmp/config" \
    XDG_CACHE_HOME="$chrome_tmp/cache" \
    XDG_DATA_HOME="$chrome_tmp/data" \
    XDG_RUNTIME_DIR="$chrome_tmp/runtime" \
    TMPDIR="$chrome_tmp/chrome-tmp" \
    LANG=C.UTF-8 \
    LC_ALL=C.UTF-8 \
    DBUS_SESSION_BUS_ADDRESS="disabled:" \
    timeout 120s "$chrome" \
      --headless=new \
      --disable-gpu \
      --disable-dev-shm-usage \
      --no-first-run \
      --no-default-browser-check \
      --disable-background-networking \
      --disable-component-update \
      --disable-component-extensions-with-background-pages \
      --disable-default-apps \
      --disable-sync \
      --disable-extensions \
      --disable-domain-reliability \
      --disable-client-side-phishing-detection \
      --disable-breakpad \
      --disable-crash-reporter \
      --no-pings \
      --safebrowsing-disable-auto-update \
      --metrics-recording-only \
      --deny-permission-prompts \
      --disable-notifications \
      --disable-geolocation \
      --disable-features=Translate,MediaRouter,OptimizationHints,InterestFeedContentSuggestions,AutofillServerCommunication \
      --host-resolver-rules="MAP * ~NOTFOUND" \
      --hide-scrollbars \
      --user-data-dir="$profile" \
      --no-pdf-header-footer \
      --run-all-compositor-stages-before-draw \
      --virtual-time-budget=8000 \
      --print-to-pdf="$tmp_pdf" \
      "$staged_uri"
) >"$log" 2>&1; then
  cat "$log" >&2
  die "headless Chrome failed, design.pdf was not changed"
fi

if [ ! -f "$tmp_pdf" ] || [ -L "$tmp_pdf" ] || [ ! -s "$tmp_pdf" ]; then
  cat "$log" >&2
  die "Chrome did not produce a regular PDF, design.pdf was not changed"
fi
if [ "$(head -c 4 "$tmp_pdf")" != "%PDF" ]; then
  die "Chrome output is not a PDF, design.pdf was not changed"
fi

# Fail closed on active content, URI link annotations, or leaked paths.
python3 "$helper" check-pdf --pdf "$tmp_pdf" \
  --forbid "$tmp" --forbid "$here" --forbid "$(dirname "$here")" \
  || die "PDF leak check failed, design.pdf was not changed"

# ---------------------------------------------------------------------------
# 4. Optional verification with Poppler. NixOS often has poppler in the store
#    without putting it on PATH, so an env override, PATH, then /nix/store is
#    tried in that order. Any failed check stops before design.pdf is replaced.
# ---------------------------------------------------------------------------
find_poppler() {
  local name="$1" override="$2" found
  found="${!override:-}"
  if [ -n "$found" ] && [ -x "$found" ]; then
    printf '%s\n' "$found"
    return 0
  fi
  if command -v "$name" >/dev/null 2>&1; then
    command -v "$name"
    return 0
  fi
  for found in /nix/store/*-poppler-utils-*/bin/"$name"; do
    if [ -x "$found" ]; then
      printf '%s\n' "$found"
      return 0
    fi
  done
  return 1
}

pdfinfo_bin="$(find_poppler pdfinfo PDFINFO || true)"
pdftotext_bin="$(find_poppler pdftotext PDFTOTEXT || true)"
pages="$expected_pages (unverified)"
page_size="1440 x 900 CSS px (unverified)"
text_check="unverified"
size="$(wc -c < "$tmp_pdf" | tr -d ' ') bytes"

if [ -n "$pdfinfo_bin" ]; then
  info="$("$pdfinfo_bin" "$tmp_pdf")" || die "pdfinfo could not read the exported PDF; design.pdf was not replaced"
  pages="$(printf '%s\n' "$info" | awk -F: '/^Pages:/{gsub(/[ \t]/,"",$2); print $2}')"
  page_size="$(printf '%s\n' "$info" | awk -F: '/^Page size:/{sub(/^[ \t]+/,"",$2); print $2}')"
  size="$(printf '%s\n' "$info" | awk -F: '/^File size:/{sub(/^[ \t]+/,"",$2); print $2}')"
  if [ "$pages" != "$expected_pages" ]; then
    die "expected $expected_pages pages (one per sheet section), got ${pages:-unknown}; design.pdf was not replaced"
  fi
  case "$page_size" in
    "1080 x 675"*) ;;
    *) die "unexpected page size \"$page_size\" (expected 1080 x 675 pts, 15in x 9.375in); design.pdf was not replaced" ;;
  esac
fi

if [ -n "$pdftotext_bin" ]; then
  "$pdftotext_bin" "$tmp_pdf" "$tmp/pdf.txt" || die "pdftotext could not read the exported PDF; design.pdf was not replaced"
  text_chars="$(tr -d '[:space:]' < "$tmp/pdf.txt" | wc -c | tr -d ' ')"
  text_pages="$(awk 'BEGIN{RS="\f"} {gsub(/[[:space:]]/,""); if (length($0) > 40) n++} END{print n+0}' "$tmp/pdf.txt")"
  min_chars=$((expected_pages * 20))
  if [ "$text_pages" != "$expected_pages" ] || [ "$text_chars" -lt "$min_chars" ]; then
    echo "export-design: selectable text check failed, $text_pages of $expected_pages pages carry text and $text_chars non-space characters were extracted. design.pdf was not replaced." >&2
    exit 1
  fi
  text_check="$text_chars characters on $text_pages of $expected_pages pages"
fi

# ---------------------------------------------------------------------------
# 5. Everything passed. Atomically replace the PDF from a temporary file in
#    the same directory (same filesystem), refusing directory/symlink targets.
# ---------------------------------------------------------------------------
python3 "$helper" install --src "$tmp_pdf" --dest "$out_pdf" \
  || die "could not atomically install docs/design.pdf; existing output was left unchanged"

echo "Exported docs/design.pdf"
echo "  preflight:        $assets_count local assets staged, $images_count images with alt text ($screens_count screens, $plates_count SVG plates), $scripts_removed inline scripts removed"
echo "  pages:            $pages"
echo "  page size:        $page_size"
echo "  file size:        $size"
echo "  selectable text:  $text_check"
