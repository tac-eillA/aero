#!/usr/bin/env python3
"""Isolated offline tests for the designer handbook export hardening.

Run from the repository root:
    python3 -m unittest discover -s tests/design -v
"""

from __future__ import annotations

import base64
import importlib.util
import os
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DOCS_DIR = REPO_ROOT / "docs"
HELPER_PATH = DOCS_DIR / "design_export.py"
EXPORT_SCRIPT = DOCS_DIR / "export-design.sh"

spec = importlib.util.spec_from_file_location("design_export", HELPER_PATH)
design_export = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(design_export)

PNG_1X1 = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)
TINY_SVG = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">'
    '<rect width="24" height="24" fill="#24C4E4"/><title>Synthetic logo</title></svg>'
)
VALID_HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Synthetic handbook</title>
<style>
@page{size:15in 9.375in;margin:0}
body{margin:0;background-image:url('screens/pic.png')}
@media print{.sheet{display:block}}
</style>
</head>
<body>
<section class="sheet" id="p01">
  <h1 id="top">Synthetic resource page</h1>
  <p>This synthetic page verifies local staging, single-quoted image references,
  CSS url rewriting, script removal, resource allowlisting and print navigation.</p>
  <img src='screens/pic.png' alt='tiny synthetic image'>
  <img src="../assets/logo.svg" alt="synthetic logo">
  <a href="#p01">Back to top</a>
  <a href="../README.md">Product tour</a>
  <script>window.bad = true;</script>
</section>
</body>
</html>
"""


def make_repo(root: Path, html: str = VALID_HTML):
    docs = root / "docs"
    (docs / "screens").mkdir(parents=True, exist_ok=True)
    (root / "assets").mkdir(parents=True, exist_ok=True)
    (docs / "design.html").write_text(html, encoding="utf-8")
    (docs / "screens" / "pic.png").write_bytes(PNG_1X1)
    (root / "assets" / "logo.svg").write_text(TINY_SVG, encoding="utf-8")
    (root / "README.md").write_text("# Synthetic readme\n", encoding="utf-8")
    (root / "SETUP.md").write_text("# Synthetic setup\n", encoding="utf-8")
    return docs


def run_helper(*args, cwd=None):
    return subprocess.run(
        [sys.executable, str(HELPER_PATH), *map(str, args)],
        cwd=str(cwd or REPO_ROOT),
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )


def stage_in(root: Path):
    docs = root / "docs"
    stage = root / "stage-out"
    if stage.exists():
        shutil.rmtree(stage)
    proc = run_helper("stage", "--docs", docs, "--stage", stage)
    return proc, stage


def install_scripts_into(root: Path):
    docs = root / "docs"
    shutil.copy2(EXPORT_SCRIPT, docs / "export-design.sh")
    shutil.copy2(HELPER_PATH, docs / "design_export.py")
    os.chmod(docs / "export-design.sh", 0o755)
    return docs / "export-design.sh"


def find_chrome():
    for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
        got = shutil.which(name)
        if got and os.access(got, os.X_OK):
            return got
    return None


class StagePositiveTests(unittest.TestCase):
    def test_synthetic_resources_single_quotes_script_removal_and_csp(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root)
            proc, stage = stage_in(root)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("pages=1", proc.stdout)
            self.assertIn("images=2", proc.stdout)
            self.assertIn("scripts_removed=1", proc.stdout)
            staged_path = stage / "docs" / "design.html"
            self.assertTrue(staged_path.is_file())
            staged = staged_path.read_text(encoding="utf-8")
            self.assertNotIn("<script", staged.lower())
            self.assertIn("Content-Security-Policy", staged)
            self.assertIn("script-src 'none'", staged)
            self.assertIn("img-src data:", staged)
            self.assertIn('src="data:image/png;base64,', staged)
            self.assertIn('src="data:image/svg+xml;base64,', staged)
            self.assertIn('url("data:image/png;base64,', staged)
            self.assertIn('href="#p01"', staged)
            # Source keeps relative links; staged print copy removes only
            # non-fragment hrefs so Chrome cannot add file:// URI annotations.
            self.assertNotIn('href="../README.md"', staged)
            self.assertIn("Product tour", staged)
            self.assertIn('alt="tiny synthetic image"', staged)
            # Only allowlisted local files are copied into the staging tree.
            self.assertTrue((stage / "docs" / "screens" / "pic.png").is_file())
            self.assertTrue((stage / "assets" / "logo.svg").is_file())
            self.assertTrue((stage / "README.md").is_file())
            self.assertFalse((stage / "docs" / "design.pdf").exists())

    def test_performance_csv_link_is_validated_and_not_staged_for_pdf(self):
        csv_bytes = b"phase,value\nstartup,1\n"
        html = VALID_HTML.replace(
            '<a href="../README.md">Product tour</a>',
            '<a href="performance-runs.csv">Performance measurements</a>\n'
            '  <a href="../README.md">Product tour</a>',
        )
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            docs = make_repo(root, html)
            (docs / "performance-runs.csv").write_bytes(csv_bytes)
            proc, stage = stage_in(root)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("assets=3", proc.stdout)
            staged = (stage / "docs" / "design.html").read_text(encoding="utf-8")
            self.assertNotIn('href="performance-runs.csv"', staged)
            self.assertIn("Performance measurements", staged)
            self.assertFalse((stage / "docs" / "performance-runs.csv").exists())

    def test_source_html_keeps_interactive_scripts(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            docs = make_repo(root)
            before = (docs / "design.html").read_text(encoding="utf-8")
            proc, _ = stage_in(root)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            after = (docs / "design.html").read_text(encoding="utf-8")
            self.assertEqual(before, after)
            self.assertIn("<script>window.bad = true;</script>", after)


class StageNegativeTests(unittest.TestCase):
    def assert_fails(self, html, needle, setup=None, precreate_pdf=True):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root, html)
            if setup:
                setup(root)
            if precreate_pdf:
                (root / "docs" / "design.pdf").write_bytes(b"%PDF-1.4 sentinel")
            proc, stage = stage_in(root)
            self.assertNotEqual(proc.returncode, 0, proc.stdout)
            self.assertIn(needle.lower(), proc.stderr.lower(), proc.stderr)
            self.assertFalse((root / "stage-out").exists())
            return root

    def test_unrelated_csv_link_and_invalid_performance_csv_denied(self):
        other_html = VALID_HTML.replace(
            '<a href="../README.md">Product tour</a>',
            '<a href="other.csv">Other measurements</a>\n'
            '  <a href="../README.md">Product tour</a>',
        )

        def add_other_csv(root):
            (root / "docs" / "other.csv").write_bytes(b"phase,value\nstartup,1\n")

        self.assert_fails(
            other_html,
            "unsupported or executable link target type",
            setup=add_other_csv,
        )

        csv_html = VALID_HTML.replace(
            '<a href="../README.md">Product tour</a>',
            '<a href="performance-runs.csv">Performance measurements</a>\n'
            '  <a href="../README.md">Product tour</a>',
        )

        def add_invalid_csv(root):
            (root / "docs" / "performance-runs.csv").write_bytes(b"phase,value\n\x00bad\n")

        self.assert_fails(csv_html, "NUL byte in CSV file", setup=add_invalid_csv)

    def test_missing_single_quoted_html_ref(self):
        self.assert_fails(
            VALID_HTML.replace("src='screens/pic.png'", "src='screens/missing.png'"),
            "missing local asset",
        )

    def test_missing_single_quoted_css_ref_in_style_attr(self):
        html = VALID_HTML.replace(
            "<h1 id=\"top\">Synthetic resource page</h1>",
            "<h1 id=\"top\" style=\"background:url('screens/missing.png')\">Synthetic resource page</h1>",
        )
        self.assert_fails(html, "missing local asset")

    def test_remote_refs_in_html_attrs_and_srcset(self):
        for attr in (
            "src='https://example.invalid/pic.png'",
            "srcset='screens/pic.png 1x, https://example.invalid/pic2.png 2x'",
            "src='//example.invalid/pic.png'",
            "src='data:image/png;base64,AAAA'",
        ):
            with self.subTest(attr=attr):
                html = VALID_HTML.replace(
                    "src='screens/pic.png' alt='tiny synthetic image'",
                    f"{attr} alt='tiny synthetic image'",
                )
                self.assert_fails(html, "not allowed")

    def test_css_import_and_executable_css(self):
        for css in (
            "@import 'screens/other.css';",
            "@import url('https://example.invalid/x.css');",
            "body{background:url('https://example.invalid/a.png')}",
            "body{background:url(file:///etc/passwd)}",
            "body{width:expression(alert(1))}",
            "body{behavior:url(x.htc)}",
            "body{background-image:image-set('screens/pic.png' 1x)}",
        ):
            with self.subTest(css=css):
                html = VALID_HTML.replace("@page{size:15in 9.375in;margin:0}", css + "@page{size:15in 9.375in;margin:0}")
                self.assert_fails(html, "preflight failed")

    def test_handlers_frames_forms_and_schemes_denied(self):
        injections = [
            ('<div onclick="alert(1)">x</div>', "event handler"),
            ("<img src='screens/pic.png' alt='' onerror='alert(1)'>", "event handler"),
            ("<iframe src='screens/pic.png'></iframe>", "forbidden HTML element"),
            ("<frame src='screens/pic.png'>", "forbidden HTML element"),
            ("<object data='screens/pic.png'></object>", "forbidden HTML element"),
            ("<embed src='screens/pic.png'>", "forbidden HTML element"),
            ("<form action='https://example.invalid'><button>Go</button></form>", "forbidden HTML element"),
            ("<button formaction='https://example.invalid'>Go</button>", "forbidden attribute"),
            ("<a href='javascript:alert(1)'>bad</a>", "not allowed"),
            ("<a href='file:///etc/passwd'>bad</a>", "not allowed"),
            ("<link rel='stylesheet' href='https://example.invalid/x.css'>", "forbidden HTML element"),
            ("<base href='file:///etc/'>", "forbidden HTML element"),
            ("<meta http-equiv='refresh' content='0;url=https://example.invalid'>", "http-equiv"),
            ("<img src='file:///etc/passwd' alt=''>", "not allowed"),
            ("<img src='/etc/passwd' alt=''>", "absolute paths"),
            ("<img src='../src/secret.txt' alt=''>", "outside allowlisted"),
            ("<img src='screens/pic.png' alt='' srcset='https://example.invalid/x.png 1x'>", "not allowed"),
            ("<img src='screens/pic.png'>", "missing an alt"),
        ]
        for injection, needle in injections:
            with self.subTest(injection=injection):
                html = VALID_HTML.replace(
                    "<a href=\"#p01\">Back to top</a>",
                    injection + "\n  <a href=\"#p01\">Back to top</a>",
                )
                self.assert_fails(html, needle)

    def test_external_script_denied_but_inline_script_stripped(self):
        self.assert_fails(
            VALID_HTML.replace("<script>window.bad = true;</script>", "<script src='screens/x.js'></script>"),
            "script",
        )

    def test_symlink_local_resource_denied(self):
        def add_symlink(root):
            screens = root / "docs" / "screens"
            target = screens / "pic.png"
            link = screens / "link.png"
            link.symlink_to(target)

        html = VALID_HTML.replace("src='screens/pic.png'", "src='screens/link.png'")
        self.assert_fails(html, "symlink", setup=add_symlink)

    def test_symlinked_directory_component_denied(self):
        def link_dir(root):
            real = root / "real-screens"
            (root / "docs" / "screens").rename(real)
            (root / "docs" / "screens").symlink_to(real, target_is_directory=True)

        self.assert_fails(VALID_HTML, "symlink", setup=link_dir)

    def test_directory_and_empty_asset_denied(self):
        def make_dir_asset(root):
            (root / "docs" / "screens" / "pic.png").unlink()
            (root / "docs" / "screens" / "pic.png").mkdir()

        self.assert_fails(VALID_HTML, "not a regular file", setup=make_dir_asset)

        def make_empty(root):
            (root / "docs" / "screens" / "pic.png").write_bytes(b"")

        self.assert_fails(VALID_HTML, "empty", setup=make_empty)

    def test_malicious_svg_denied(self):
        bad_svgs = {
            "script": '<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>',
            "handler": '<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"></svg>',
            "foreignObject": '<svg xmlns="http://www.w3.org/2000/svg"><foreignObject><div>x</div></foreignObject></svg>',
            "image": '<svg xmlns="http://www.w3.org/2000/svg"><image href="https://example.invalid/x.png"/></svg>',
            "external use": '<svg xmlns="http://www.w3.org/2000/svg"><use href="other.svg#x"/></svg>',
            "css import": '<svg xmlns="http://www.w3.org/2000/svg"><style>@import "https://example.invalid/x.css";</style></svg>',
            "css url": '<svg xmlns="http://www.w3.org/2000/svg"><style>.a{fill:url(https://example.invalid/x)}</style></svg>',
            "doctype": '<!DOCTYPE svg [<!ENTITY x "y">]><svg xmlns="http://www.w3.org/2000/svg"/>',
        }
        for name, svg in bad_svgs.items():
            with self.subTest(name=name):
                with tempfile.TemporaryDirectory() as td:
                    root = Path(td)
                    make_repo(root)
                    (root / "assets" / "logo.svg").write_text(svg, encoding="utf-8")
                    proc, _ = stage_in(root)
                    self.assertNotEqual(proc.returncode, 0, proc.stdout)

    def test_preflight_failure_does_not_touch_pdf(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            html = VALID_HTML.replace("src='screens/pic.png'", "src='screens/missing.png'")
            make_repo(root, html)
            install_scripts_into(root)
            sentinel = root / "docs" / "design.pdf"
            sentinel.write_bytes(b"%PDF-1.4 ORIGINAL")
            env = os.environ.copy()
            env["TMPDIR"] = str(root)
            env["CHROME"] = "/bin/false"
            proc = subprocess.run(
                ["bash", str(root / "docs" / "export-design.sh")],
                cwd=str(root),
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("preflight failed", proc.stderr.lower())
            self.assertEqual(sentinel.read_bytes(), b"%PDF-1.4 ORIGINAL")
            self.assertFalse(any(root.glob("aero-design-export.*")))

    def test_post_stage_browser_failure_preserves_pdf_and_cleans_temp(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root)
            install_scripts_into(root)
            sentinel = root / "docs" / "design.pdf"
            sentinel.write_bytes(b"%PDF-1.4 ORIGINAL")
            tmpdir = root / "tmp"
            tmpdir.mkdir()
            env = os.environ.copy()
            env["TMPDIR"] = str(tmpdir)
            env["CHROME"] = "/bin/false"
            proc = subprocess.run(
                ["bash", str(root / "docs" / "export-design.sh")],
                cwd=str(root),
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("headless chrome failed", proc.stderr.lower())
            self.assertEqual(sentinel.read_bytes(), b"%PDF-1.4 ORIGINAL")
            self.assertEqual(list(tmpdir.glob("aero-design-export.*")), [])

    def test_post_stage_pdf_check_failure_preserves_pdf_and_cleans_temp(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root)
            install_scripts_into(root)
            sentinel = root / "docs" / "design.pdf"
            sentinel.write_bytes(b"%PDF-1.4 ORIGINAL")
            tmpdir = root / "tmp"
            tmpdir.mkdir()
            chrome = root / "bad-chrome.sh"
            chrome.write_text(
                "#!/bin/sh\n"
                "for arg in \"$@\"; do\n"
                "  case \"$arg\" in\n"
                "    --print-to-pdf=*) out=\"${arg#--print-to-pdf=}\" ;;\n"
                "  esac\n"
                "done\n"
                "printf '%s\\n' '%PDF-1.4' '1 0 obj << /S /URI /URI (https://example.invalid) >> endobj' '%%EOF' > \"$out\"\n",
                encoding="utf-8",
            )
            chrome.chmod(0o755)
            env = os.environ.copy()
            env["TMPDIR"] = str(tmpdir)
            env["CHROME"] = str(chrome)
            proc = subprocess.run(
                ["bash", str(root / "docs" / "export-design.sh")],
                cwd=str(root),
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("PDF check failed", proc.stderr)
            self.assertEqual(sentinel.read_bytes(), b"%PDF-1.4 ORIGINAL")
            self.assertEqual(list(tmpdir.glob("aero-design-export.*")), [])


class OutputSafetyTests(unittest.TestCase):
    def test_check_output_directory_and_symlink(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            dest_dir = root / "design.pdf"
            dest_dir.mkdir()
            self.assertNotEqual(run_helper("check-output", "--dest", dest_dir).returncode, 0)
            dest_dir.rmdir()
            target = root / "target.pdf"
            target.write_bytes(b"%PDF-1.4 target")
            link = root / "design.pdf"
            link.symlink_to(target)
            self.assertNotEqual(run_helper("check-output", "--dest", link).returncode, 0)
            self.assertNotEqual(run_helper("install", "--src", target, "--dest", link).returncode, 0)
            self.assertTrue(link.is_symlink())
            self.assertEqual(target.read_bytes(), b"%PDF-1.4 target")
            link.unlink()
            self.assertEqual(run_helper("check-output", "--dest", link).returncode, 0)

    def test_install_replaces_regular_file_atomically_and_cleans_temp(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "new.pdf"
            src.write_bytes(b"%PDF-1.4 NEW")
            dest = root / "design.pdf"
            dest.write_bytes(b"%PDF-1.4 OLD")
            os.chmod(dest, 0o600)
            proc = run_helper("install", "--src", src, "--dest", dest)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(dest.read_bytes(), b"%PDF-1.4 NEW")
            self.assertTrue(dest.is_file() and not dest.is_symlink())
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o644)
            self.assertFalse(list(root.glob(".design.pdf.tmp.*")))

    def test_output_permissions_for_pdf_install_and_archive(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "new.pdf"
            src.write_bytes(b"%PDF-1.4 NEW")
            dest = root / "design.pdf"
            dest.write_bytes(b"%PDF-1.4 OLD")
            os.chmod(dest, 0o600)
            proc = run_helper("install", "--src", src, "--dest", dest)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o644)

            repo = root / "repo"
            ArchiveTests().make_minimal_archive_repo(repo)
            out = root / "aero-designer.zip"
            out.write_bytes(b"old archive")
            os.chmod(out, 0o600)
            proc = run_helper("archive", "--repo", repo, "--out", out)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o644)

    def test_install_refuses_directory_destination(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            src = root / "new.pdf"
            src.write_bytes(b"%PDF-1.4 NEW")
            dest = root / "design.pdf"
            dest.mkdir()
            (dest / "keep.txt").write_text("keep", encoding="utf-8")
            proc = run_helper("install", "--src", src, "--dest", dest)
            self.assertNotEqual(proc.returncode, 0)
            self.assertTrue(dest.is_dir())
            self.assertEqual((dest / "keep.txt").read_text(encoding="utf-8"), "keep")

    def test_shell_script_refuses_directory_and_symlink_output(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root)
            script = install_scripts_into(root)
            env = os.environ.copy()
            env["TMPDIR"] = str(root)
            env["CHROME"] = "/bin/false"
            dest = root / "docs" / "design.pdf"
            dest.mkdir()
            (dest / "keep.txt").write_text("keep", encoding="utf-8")
            proc = subprocess.run(
                ["bash", str(script)], cwd=str(root), env=env,
                text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertTrue(dest.is_dir())
            self.assertEqual((dest / "keep.txt").read_text(encoding="utf-8"), "keep")
            shutil.rmtree(dest)
            target = root / "outside.pdf"
            target.write_bytes(b"%PDF-1.4 OUTSIDE")
            dest.symlink_to(target)
            proc = subprocess.run(
                ["bash", str(script)], cwd=str(root), env=env,
                text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertTrue(dest.is_symlink())
            self.assertEqual(target.read_bytes(), b"%PDF-1.4 OUTSIDE")


class PdfCheckTests(unittest.TestCase):
    def test_check_pdf_detects_raw_and_compressed_uri_and_actions(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            good = root / "good.pdf"
            good.write_bytes(b"%PDF-1.4\n1 0 obj << /S /GoTo /D [2 0 R] >> endobj\n%%EOF\n")
            self.assertEqual(run_helper("check-pdf", "--pdf", good).returncode, 0)
            raw_bad = root / "raw.pdf"
            raw_bad.write_bytes(b"%PDF-1.4\n1 0 obj << /S /URI /URI (file:///etc/passwd) >> endobj\n%%EOF\n")
            self.assertNotEqual(run_helper("check-pdf", "--pdf", raw_bad).returncode, 0)
            payload = zlib.compress(b"1 0 obj << /S /URI /URI (https://example.invalid/x) >> endobj")
            comp_bad = root / "compressed.pdf"
            comp_bad.write_bytes(
                b"%PDF-1.4\n1 0 obj << /Filter /FlateDecode /Length " +
                str(len(payload)).encode() + b" >>\nstream\n" + payload + b"\nendstream\nendobj\n%%EOF\n"
            )
            self.assertNotEqual(run_helper("check-pdf", "--pdf", comp_bad).returncode, 0)
            js_bad = root / "js.pdf"
            js_bad.write_bytes(b"%PDF-1.4\n1 0 obj << /S /JavaScript /JS (x) >> endobj\n%%EOF\n")
            self.assertNotEqual(run_helper("check-pdf", "--pdf", js_bad).returncode, 0)
            path_bad = root / "path.pdf"
            path_bad.write_bytes(b"%PDF-1.4\n% " + str(root).encode() + b"/secret-stage\n%%EOF\n")
            self.assertNotEqual(
                run_helper("check-pdf", "--pdf", path_bad, "--forbid", root).returncode, 0
            )

    def test_export_script_has_no_forbidden_browser_flags(self):
        text = EXPORT_SCRIPT.read_text(encoding="utf-8")
        # Strip shell comments before checking switches.
        code = "\n".join(line.split("#", 1)[0] for line in text.splitlines())
        self.assertNotIn("--no-" + "sandbox", code)
        self.assertNotIn("--allow-" + "file-access-from-files", code)
        self.assertIn("--host-resolver-rules", code)


class BrowserIntegrationTests(unittest.TestCase):
    @unittest.skipUnless(find_chrome(), "headless Chrome/Chromium not available")
    def test_positive_synthetic_export_end_to_end(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            make_repo(root)
            script = install_scripts_into(root)
            sentinel = root / "docs" / "design.pdf"
            sentinel.write_bytes(b"%PDF-1.4 OLD SENTINEL")
            env = os.environ.copy()
            env["TMPDIR"] = str(root)
            env["CHROME"] = find_chrome()
            proc = subprocess.run(
                ["bash", str(script)], cwd=str(root), env=env,
                text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                timeout=120, check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            pdf = root / "docs" / "design.pdf"
            data = pdf.read_bytes()
            self.assertTrue(data.startswith(b"%PDF"))
            self.assertNotEqual(data, b"%PDF-1.4 OLD SENTINEL")
            self.assertEqual(run_helper("check-pdf", "--pdf", pdf, "--forbid", root).returncode, 0)
            self.assertFalse(any(root.glob("aero-design-export.*")))
            self.assertEqual(stat.S_IMODE(pdf.stat().st_mode), 0o644)

    @unittest.skipUnless(find_chrome() and os.name == "posix", "Unix headless Chrome/Chromium not available")
    def test_long_tmpdir_uses_short_private_chrome_paths_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            make_repo(root)
            script = install_scripts_into(root)
            sentinel = root / "docs" / "design.pdf"
            sentinel.write_bytes(b"%PDF-1.4 OLD SENTINEL")

            long_tmp = Path(td)
            for index in range(4):
                long_tmp = long_tmp / (f"very-long-tmpdir-segment-{index}-" + "x" * 36)
            long_tmp.mkdir(parents=True)
            self.assertGreater(len(str(long_tmp)), 150)

            real_chrome = find_chrome()
            wrapper = root / "chrome-wrapper.sh"
            profile_log = root / "profile.log"
            env_log = root / "env-dirs.log"
            mode_log = root / "mode.log"
            recorder = root / "record-env.py"
            recorder.write_text(
                "import os, stat, sys\n"
                f"profile_log = {str(profile_log)!r}\n"
                f"env_log = {str(env_log)!r}\n"
                f"mode_log = {str(mode_log)!r}\n"
                "profile = sys.argv[1]\n"
                "dirs = [os.environ.get(name, '') for name in ('TMPDIR', 'HOME', 'XDG_RUNTIME_DIR')]\n"
                "with open(profile_log, 'w', encoding='utf-8') as fh:\n"
                "    fh.write(profile + '\\n')\n"
                "with open(env_log, 'w', encoding='utf-8') as fh:\n"
                "    fh.write('\\n'.join(dirs) + '\\n')\n"
                "with open(mode_log, 'w', encoding='utf-8') as fh:\n"
                "    for item in [profile] + dirs:\n"
                "        st = os.lstat(item)\n"
                "        fh.write(f'{stat.S_IMODE(st.st_mode):o} {st.st_uid}\\n')\n",
                encoding="utf-8",
            )
            wrapper.write_text(
                "#!/bin/sh\n"
                "profile=''\n"
                "for arg in \"$@\"; do\n"
                "  case \"$arg\" in\n"
                "    --user-data-dir=*) profile=\"${arg#--user-data-dir=}\" ;;\n"
                "  esac\n"
                "done\n"
                f"{shlex.quote(sys.executable)} {shlex.quote(str(recorder))} \"$profile\"\n"
                f"exec {shlex.quote(real_chrome)} \"$@\"\n",
                encoding="utf-8",
            )
            wrapper.chmod(0o755)

            env = os.environ.copy()
            env["TMPDIR"] = str(long_tmp)
            env["CHROME"] = str(wrapper)
            proc = subprocess.run(
                ["bash", str(script)],
                cwd=str(root),
                env=env,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=120,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            pdf = root / "docs" / "design.pdf"
            data = pdf.read_bytes()
            self.assertTrue(data.startswith(b"%PDF"))
            self.assertNotEqual(data, b"%PDF-1.4 OLD SENTINEL")
            self.assertEqual(stat.S_IMODE(pdf.stat().st_mode), 0o644)

            profile = Path(profile_log.read_text(encoding="utf-8").strip())
            self.assertNotIn(str(long_tmp), str(profile))
            self.assertFalse(str(profile).startswith(str(long_tmp)))
            self.assertLessEqual(len(str(profile)) + len("/SingletonSocket"), 100)
            env_dirs = env_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(env_dirs), 3)
            for path in env_dirs:
                self.assertTrue(path)
                self.assertFalse(path.startswith(str(long_tmp)), path)
            mode_lines = mode_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(mode_lines), 4)
            for line in mode_lines:
                mode, uid = line.split()
                self.assertEqual(mode, "700", line)
                self.assertEqual(int(uid), os.getuid(), line)
            self.assertFalse(profile.parent.exists())
            self.assertEqual(list(long_tmp.glob("aero-design-export.*")), [])
            self.assertEqual(
                run_helper("check-pdf", "--pdf", pdf, "--forbid", root, "--forbid", long_tmp).returncode,
                0,
            )


class ArchiveTests(unittest.TestCase):
    def make_minimal_archive_repo(self, root: Path):
        (root / "assets").mkdir(parents=True)
        (root / "docs" / "screens").mkdir(parents=True)
        (root / "docs" / "visuals").mkdir(parents=True)
        (root / "assets" / "aero.svg").write_text(TINY_SVG, encoding="utf-8")
        (root / "assets" / "aero.png").write_bytes(PNG_1X1)
        (root / "README.md").write_text("readme", encoding="utf-8")
        (root / "SETUP.md").write_text("setup", encoding="utf-8")
        (root / "docs" / "design.pdf").write_bytes(b"%PDF-1.4 tiny")
        (root / "docs" / "design.html").write_text(VALID_HTML, encoding="utf-8")
        (root / "docs" / "export-design.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        (root / "docs" / "design_export.py").write_text("# helper\n", encoding="utf-8")
        (root / "docs" / "export-designer-zip.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        (root / "docs" / "verification.md").write_text("verify", encoding="utf-8")
        (root / "docs" / "security-performance.md").write_text("security", encoding="utf-8")
        (root / "docs" / "performance-runs.csv").write_bytes(b"phase,value\nstartup,1\n")
        (root / "docs" / "rustsec-audit.md").write_text("audit", encoding="utf-8")
        (root / "docs" / "screens" / "one.png").write_bytes(PNG_1X1)
        (root / "docs" / "visuals" / "plate.svg").write_text(TINY_SVG, encoding="utf-8")
        # Stray proof render like the docs/design-*.jpg files must be excluded.
        (root / "docs" / "design-99_1.jpg").write_bytes(b"stray")
        # Unrelated CSVs must not be swept in by extension.
        (root / "docs" / "other.csv").write_bytes(b"private,value\nx,1\n")
        (root / "docs" / "performance-runs-extra.csv").write_bytes(b"phase,value\nworkload,3\n")
        return root

    def test_archive_structure_determinism_and_atomic_output(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "repo"
            root.mkdir()
            self.make_minimal_archive_repo(root)
            out = Path(td) / "dist" / "aero-designer.zip"
            proc = run_helper("archive", "--repo", root, "--out", out)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("20 entries", proc.stdout)
            performance_csv = (root / "docs" / "performance-runs.csv").read_bytes()
            first = out.read_bytes()
            self.assertEqual(stat.S_IMODE(out.stat().st_mode), 0o644)
            with __import__("zipfile").ZipFile(out) as zf:
                names = zf.namelist()
                self.assertEqual(
                    zf.read("aero-design-handbook/docs/performance-runs.csv"),
                    performance_csv,
                )
            expected = {
                "aero-design-handbook/",
                "aero-design-handbook/assets/",
                "aero-design-handbook/assets/aero.svg",
                "aero-design-handbook/assets/aero.png",
                "aero-design-handbook/README.md",
                "aero-design-handbook/SETUP.md",
                "aero-design-handbook/docs/",
                "aero-design-handbook/docs/design.pdf",
                "aero-design-handbook/docs/design.html",
                "aero-design-handbook/docs/export-design.sh",
                "aero-design-handbook/docs/design_export.py",
                "aero-design-handbook/docs/export-designer-zip.sh",
                "aero-design-handbook/docs/verification.md",
                "aero-design-handbook/docs/security-performance.md",
                "aero-design-handbook/docs/performance-runs.csv",
                "aero-design-handbook/docs/rustsec-audit.md",
                "aero-design-handbook/docs/screens/",
                "aero-design-handbook/docs/screens/one.png",
                "aero-design-handbook/docs/visuals/",
                "aero-design-handbook/docs/visuals/plate.svg",
            }
            self.assertEqual(set(names), expected)
            self.assertNotIn("aero-design-handbook/docs/design-99_1.jpg", names)
            self.assertNotIn("aero-design-handbook/docs/other.csv", names)
            self.assertNotIn("aero-design-handbook/docs/performance-runs-extra.csv", names)
            # Rebuild is deterministic.
            proc2 = run_helper("archive", "--repo", root, "--out", out)
            self.assertEqual(proc2.returncode, 0, proc2.stderr)
            self.assertEqual(out.read_bytes(), first)
            # Directory and symlink outputs fail closed and stay intact.
            out.unlink()
            out.mkdir()
            (out / "keep").write_text("keep", encoding="utf-8")
            self.assertNotEqual(run_helper("archive", "--repo", root, "--out", out).returncode, 0)
            self.assertTrue((out / "keep").is_file())
            shutil.rmtree(out)
            target = Path(td) / "target.zip"
            target.write_bytes(b"target")
            out.symlink_to(target)
            self.assertNotEqual(run_helper("archive", "--repo", root, "--out", out).returncode, 0)
            self.assertTrue(out.is_symlink())
            self.assertEqual(target.read_bytes(), b"target")
            self.assertFalse(list(out.parent.glob(".aero-designer.zip.tmp.*")))


if __name__ == "__main__":
    unittest.main(verbosity=2)
