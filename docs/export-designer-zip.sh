#!/usr/bin/env bash
# Rebuild dist/aero-designer.zip from the current designer handbook sources.
#
# The archive keeps the existing aero-design-handbook/ layout:
#   assets/ (aero.svg, aero.png), README.md, SETUP.md and docs/ (design.pdf,
#   design.html, export scripts/helper, 14 screens, 7 SVG plates, verification,
#   security/performance notes, performance-runs.csv and the RustSec audit).
# Only those explicit inputs are included; stray proofs or temporary files under
# docs/ are ignored. Output is written through a same-directory temp file and
# atomically replaces the previous zip, refusing directory/symlink targets.
#
# Usage (from the repository root or anywhere):
#   docs/export-designer-zip.sh [optional-output.zip]

set -euo pipefail

die() {
  echo "export-designer-zip: $*" >&2
  exit 1
}

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
repo_root="$(cd "$here/.." && pwd -P)"
helper="$here/design_export.py"
out="${1:-$repo_root/dist/aero-designer.zip}"

[ -f "$helper" ] || die "design_export.py helper was not found in $here"
command -v python3 >/dev/null 2>&1 || die "python3 is required"
python3 "$helper" archive --repo "$repo_root" --out "$out"
