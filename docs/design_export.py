#!/usr/bin/env python3
"""Defensive preflight, staging and installation helper for docs/export-design.sh.

The exporter never points headless Chrome at the working docs/ tree.  This
helper parses design.html and every referenced SVG/CSS resource, rejects
unsafe references, copies only allowlisted local files into a fresh staging
tree, strips all scripts and inlines validated images as data: URLs so the
print/PDF pass needs no local file subresource access.  A strict CSP is added
to the staged document.

Only the Python standard library is used so the exporter works offline on a
minimal NixOS or Linux workstation.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import html
import os
import re
import stat
import sys
import tempfile
import zipfile
import zlib
import xml.etree.ElementTree as ET
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote

# ---------------------------------------------------------------------------
# Policy constants
# ---------------------------------------------------------------------------

IMAGE_MIME = {
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".svg": "image/svg+xml",
}
LOCAL_LINK_EXTS = set(IMAGE_MIME) | {".md", ".pdf"}
PERFORMANCE_CSV_REL = "docs/performance-runs.csv"

CSP = (
    "default-src 'none'; "
    "script-src 'none'; "
    "style-src 'unsafe-inline'; "
    "img-src data:; "
    "font-src 'none'; "
    "connect-src 'none'; "
    "media-src 'none'; "
    "object-src 'none'; "
    "frame-src 'none'; "
    "child-src 'none'; "
    "worker-src 'none'; "
    "manifest-src 'none'; "
    "base-uri 'none'; "
    "form-action 'none'"
)
CSP_META = (
    '<meta http-equiv="Content-Security-Policy" content="' + CSP + '">'
)

DENY_HTML_TAGS = {
    # frames, plugins and embedded media
    "iframe", "frame", "frameset", "noframes", "portal", "fencedframe",
    "object", "embed", "applet", "param",
    "audio", "video", "source", "track", "picture",
    # forms and navigation controls that submit/load
    "form", "input", "select", "option", "optgroup", "textarea", "datalist",
    "output", "fieldset", "legend",
    # document-level redirection / stylesheet / base URL injection
    "base", "link",
    # inert script templates and SVG embedded content
    "template", "foreignobject", "image", "feimage", "handler", "listener",
    "math",
}
DENY_SVG_TAGS = {
    "script", "foreignobject", "iframe", "frame", "frameset", "object",
    "embed", "applet", "param", "handler", "listener", "image", "feimage",
    "audio", "video", "source", "track", "canvas", "form", "input", "button",
    "select", "option", "textarea", "foreignObject", "animate", "animatemotion",
    "animatetransform", "animatecolor", "set", "discard", "mpath", "cursor",
}
DENY_ATTRS = {
    "srcdoc", "http-equiv", "ping", "formaction", "formmethod", "formtarget",
    "formenctype", "action", "method", "enctype", "manifest", "codebase",
    "archive", "classid", "profile", "longdesc", "xml:base", "base",
    "attributename", "attributetype", "from", "to", "by", "values", "path",
}
URL_ATTRS = {
    "href", "src", "xlink:href", "poster", "data", "background", "cite",
    "usemap", "icon", "codebase", "archive",
}
SVG_URL_ATTRS = {
    "fill", "stroke", "filter", "clip-path", "mask", "marker",
    "marker-start", "marker-mid", "marker-end", "cursor",
    "background", "background-image", "list-style-image", "list-style",
    "border-image", "border-image-source", "shape-outside", "offset-path",
    "mask-image", "-webkit-mask-image",
}
DANGEROUS_CSS_FUNCTIONS = {
    "expression", "behavior", "-moz-binding", "javascript", "vbscript",
    "image-set", "-webkit-image-set", "-moz-image-set", "image", "cross-fade",
    "element", "-moz-element",
}
VOID_HTML_TAGS = {
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link",
    "meta", "param", "source", "track", "wbr",
}

SCHEME_RE = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
HANDLER_ATTR_RE = re.compile(r"^on[a-z0-9_-]*$", re.I)
SWIFT_RE = re.compile(r"[\x00-\x1f\x7f]")


class PreflightError(Exception):
    pass


def _dedupe(items):
    seen = set()
    out = []
    for item in items:
        if item not in seen:
            seen.add(item)
            out.append(item)
    return out


def _safe_rel(path, root):
    """Return a normalized posix path relative to root, or None if outside."""
    abs_path = os.path.abspath(path)
    abs_root = os.path.abspath(root)
    try:
        common = os.path.commonpath([abs_path, abs_root])
    except ValueError:
        return None
    if common != abs_root:
        return None
    return os.path.relpath(abs_path, abs_root).replace(os.sep, "/")


def _read_nofollow(path):
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise PreflightError(f"cannot open local file safely: {path}: {exc}") from exc
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise PreflightError(f"not a regular file: {path}")
        chunks = []
        while True:
            chunk = os.read(fd, 1024 * 1024)
            if not chunk:
                break
            chunks.append(chunk)
            if sum(len(c) for c in chunks) > 64 * 1024 * 1024:
                raise PreflightError(f"local asset is unexpectedly large: {path}")
        return b"".join(chunks)
    finally:
        os.close(fd)


# ---------------------------------------------------------------------------
# CSS lexical scanner (comments, strings, escapes, url(), @import, functions)
# ---------------------------------------------------------------------------

def _decode_one_escape(s, i):
    """Decode one CSS escape starting at s[i] == '\\'. Return (text, next_i)."""
    n = len(s)
    i += 1
    if i >= n:
        return "", i
    c = s[i]
    if c == "\r":
        return "", (i + 2 if i + 1 < n and s[i + 1] == "\n" else i + 1)
    if c in "\n\f":
        return "", i + 1
    m = re.match(r"[0-9A-Fa-f]{1,6}", s[i:])
    if m:
        digits = m.group(0)
        i += len(digits)
        if i < n and s[i] in " \t\r\n\f":
            if s[i] == "\r" and i + 1 < n and s[i + 1] == "\n":
                i += 2
            else:
                i += 1
        cp = int(digits, 16)
        if cp == 0 or cp > 0x10FFFF or 0xD800 <= cp <= 0xDFFF:
            return "\ufffd", i
        return chr(cp), i
    return c, i + 1


class CssScanner:
    def __init__(self, css, label, mode, errors, registry=None, base_dir=None):
        self.css = css
        self.label = label
        self.mode = mode  # 'html' or 'svg'
        self.errors = errors
        self.registry = registry
        self.base_dir = base_dir
        self.replacements = []  # (start, end, new_text) relative to css

    def _error(self, message):
        self.errors.append(f"{self.label}: {message}")

    def _skip_comment(self, i):
        end = self.css.find("*/", i + 2)
        if end < 0:
            self._error("unterminated CSS comment")
            return len(self.css)
        return end + 2

    def _read_ident(self, i):
        chars = []
        n = len(self.css)
        while i < n:
            c = self.css[i]
            if c == "\\":
                dec, i = _decode_one_escape(self.css, i)
                chars.append(dec)
            elif c.isalnum() or c in "_-" or ord(c) >= 128:
                chars.append(c)
                i += 1
            else:
                break
        return "".join(chars), i

    def _parse_string(self, i):
        css = self.css
        n = len(css)
        quote = css[i]
        i += 1
        chars = []
        while i < n:
            c = css[i]
            if c == "\\":
                dec, i = _decode_one_escape(css, i)
                chars.append(dec)
            elif c == quote:
                return "".join(chars), i + 1
            elif c in "\r\n\f":
                self._error("unescaped newline in CSS string")
                return "".join(chars), i + 1
            else:
                chars.append(c)
                i += 1
        self._error("unterminated CSS string")
        return "".join(chars), i

    def _skip_ws_and_comments(self, i):
        n = len(self.css)
        while i < n:
            c = self.css[i]
            if c in " \t\r\n\f":
                i += 1
            elif c == "/" and i + 1 < n and self.css[i + 1] == "*":
                i = self._skip_comment(i)
            else:
                break
        return i

    def _validate_url(self, raw_url, start, end):
        url = raw_url.strip()
        if not url:
            self._error("empty url() reference")
            return
        if SWIFT_RE.search(url):
            self._error(f"control character in url(): {url!r}")
            return
        if "\\" in url:
            self._error(f"backslash in url(): {url!r}")
            return
        if url.startswith("#"):
            if len(url) < 2:
                self._error("empty fragment url(#)")
            return
        if self.mode == "svg":
            self._error(f"external url() is not allowed in SVG: {url}")
            return
        # The HTML document may use local CSS images.  They are checked and
        # rewritten to validated data: URLs during staging, so no file
        # subresource is fetched by the browser.
        res = self.registry.resolve_local(url, self.base_dir, "css", f"{self.label} url({url})")
        if res is not None:
            data_uri = res.get("data_uri")
            if data_uri:
                self.replacements.append((start, end, f'url("{data_uri}")'))

    def _parse_url_function(self, fn_start, open_paren):
        css = self.css
        n = len(css)
        i = self._skip_ws_and_comments(open_paren + 1)
        if i < n and css[i] in "'\"":
            value, i = self._parse_string(i)
            i = self._skip_ws_and_comments(i)
            if i >= n or css[i] != ")":
                self._error("malformed url() function")
                close = css.find(")", i)
                i = n if close < 0 else close + 1
            else:
                i += 1
        else:
            chars = []
            while i < n:
                c = css[i]
                if c == "\\":
                    dec, i = _decode_one_escape(css, i)
                    chars.append(dec)
                elif c == ")":
                    i += 1
                    break
                elif c in " \t\r\n\f":
                    i = self._skip_ws_and_comments(i)
                    if i < n and css[i] == ")":
                        i += 1
                        break
                    self._error("whitespace inside unquoted url()")
                    continue
                elif c in "'\"(" or ord(c) < 0x20 or ord(c) == 0x7F:
                    self._error("invalid character inside unquoted url()")
                    i += 1
                else:
                    chars.append(c)
                    i += 1
            else:
                self._error("unterminated url() function")
            value = "".join(chars)
        self._validate_url(value, fn_start, i)
        return i

    def scan(self):
        css = self.css
        n = len(css)
        i = 0
        while i < n:
            c = css[i]
            if c == "/" and i + 1 < n and css[i + 1] == "*":
                i = self._skip_comment(i)
                continue
            if c in "'\"":
                _, i = self._parse_string(i)
                continue
            if c == "@":
                at_start = i
                name, j = self._read_ident(i + 1)
                if not name:
                    i += 1
                    continue
                lname = name.lower()
                if lname == "import":
                    self._error("@import is not allowed in the offline handbook")
                # Continue scanning from j so any url() in the rule is still
                # checked (and reports its own problem if relevant).
                i = j if j > at_start + 1 else at_start + 1
                continue
            if c == "\\" or c.isalpha() or c in "_-" or ord(c) >= 128:
                ident_start = i
                ident, j = self._read_ident(i)
                if not ident:
                    i += 1
                    continue
                if j < n and css[j] == "(":
                    low = ident.lower()
                    if low == "url":
                        i = self._parse_url_function(ident_start, j)
                        continue
                    if low in DANGEROUS_CSS_FUNCTIONS:
                        self._error(f"CSS function {ident}() is not allowed")
                    i = j + 1
                    continue
                k = j
                while k < n and css[k] in " \t\r\n\f":
                    k += 1
                if k < n and css[k] == ":" and ident.lower() in ("behavior", "-moz-binding"):
                    self._error(f"CSS property {ident} is not allowed")
                i = j
                continue
            i += 1
        return self.replacements


def scan_css(css, label, mode, errors, registry=None, base_dir=None):
    scanner = CssScanner(css, label, mode, errors, registry=registry, base_dir=base_dir)
    return scanner.scan()


def _apply_replacements(text, replacements):
    if not replacements:
        return text
    out = text
    for start, end, new in sorted(replacements, key=lambda x: (x[0], x[1]), reverse=True):
        out = out[:start] + new + out[end:]
    return out


# ---------------------------------------------------------------------------
# SVG validation
# ---------------------------------------------------------------------------

def _localname(tag):
    if not isinstance(tag, str):
        return ""
    return tag.rsplit("}", 1)[-1]


def _validate_svg_bytes(data, rel_repo, errors):
    label = rel_repo
    if b"\x00" in data:
        errors.append(f"{label}: NUL byte in SVG")
        return
    if re.search(rb"<!\s*(DOCTYPE|ENTITY)\b", data, re.I):
        errors.append(f"{label}: DOCTYPE/ENTITY declarations are not allowed in SVG")
        return
    if re.search(rb"<\?\s*xml-stylesheet\b", data, re.I):
        errors.append(f"{label}: xml-stylesheet processing instructions are not allowed in SVG")
        return
    if re.search(rb"javascript\s*:|vbscript\s*:", data, re.I):
        errors.append(f"{label}: script URL in SVG")
        return
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        errors.append(f"{label}: SVG is not valid UTF-8: {exc}")
        return
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        errors.append(f"{label}: malformed SVG XML: {exc}")
        return
    if _localname(root.tag).lower() != "svg":
        errors.append(f"{label}: root element is not <svg>")
        return

    def attr_local(name):
        if name.startswith("{") and "}" in name:
            name = name.split("}", 1)[1]
        return name

    for elem in root.iter():
        tag = _localname(elem.tag)
        low_tag = tag.lower()
        if low_tag in DENY_SVG_TAGS:
            errors.append(f"{label}: forbidden SVG element <{tag}>")
            continue
        for raw_name, value in elem.attrib.items():
            name = attr_local(raw_name)
            low_name = name.lower()
            if HANDLER_ATTR_RE.match(name):
                errors.append(f"{label}: event handler attribute {name} on <{tag}>")
                continue
            if low_name == "base":
                errors.append(f"{label}: xml:base is not allowed on <{tag}>")
                continue
            if low_name in ("href", "src"):
                v = (value or "").strip()
                if not v.startswith("#") or len(v) < 2:
                    errors.append(
                        f"{label}: SVG {name} must be an internal #fragment, got {value!r}"
                    )
                if SWIFT_RE.search(v) or "\\" in v:
                    errors.append(f"{label}: unsafe characters in SVG {name}")
                continue
            if low_name == "style":
                css_repls = scan_css(value or "", f"{label} <{tag} style>", "svg", errors)
                # SVG CSS is self-contained; replacements are never needed.
                if css_repls:
                    errors.append(f"{label}: unexpected CSS rewrite in SVG")
                continue
            if "url(" in (value or "").lower():
                scan_css(value or "", f"{label} <{tag} {name}>", "svg", errors)
        if low_tag == "style":
            css_text = "".join(elem.itertext())
            repls = scan_css(css_text, f"{label} <style>", "svg", errors)
            if repls:
                errors.append(f"{label}: unexpected CSS rewrite in SVG <style>")
    # Also catch inline style text containing dangerous constructs; covered by
    # scan_css above; keep a final check that no denied tag survived a odd case.
    return


# ---------------------------------------------------------------------------
# Local reference resolver + asset cache
# ---------------------------------------------------------------------------

class Registry:
    def __init__(self, docs_dir):
        self.docs_abs = os.path.realpath(os.path.abspath(docs_dir))
        if not os.path.isdir(self.docs_abs):
            raise PreflightError(f"docs directory not found: {docs_dir}")
        self.repo_root = os.path.dirname(self.docs_abs)
        self.docs_name = os.path.basename(self.docs_abs)
        self.errors = []
        self.assets = {}  # rel_repo -> dict(abs, rel_repo, ext, mime, data)
        self.local_refs = {}  # rel_repo -> dict (for copying)
        self._bytes_cache = {}

    def _add_error(self, message):
        self.errors.append(message)

    def _walk_regular(self, abs_path, rel_repo):
        """Check every component below repo_root for symlinks and missing."""
        parts = rel_repo.split("/")
        cur = self.repo_root
        for idx, part in enumerate(parts):
            cur = os.path.join(cur, part)
            try:
                st = os.lstat(cur)
            except FileNotFoundError:
                return None, "missing"
            except OSError as exc:
                return None, f"cannot stat ({exc})"
            if stat.S_ISLNK(st.st_mode):
                return None, "symlink"
            if idx < len(parts) - 1:
                if not stat.S_ISDIR(st.st_mode):
                    return None, "not a directory"
            else:
                if not stat.S_ISREG(st.st_mode):
                    return None, "not a regular file"
                if stat.S_IMODE(st.st_mode) & 0o111:
                    return None, "executable file bit set"
                return st, None
        return None, "missing"

    def _read_asset(self, abs_path, rel_repo):
        if rel_repo in self._bytes_cache:
            return self._bytes_cache[rel_repo]
        data = _read_nofollow(abs_path)
        self._bytes_cache[rel_repo] = data
        return data

    def _validate_content(self, rel_repo, ext, data, kind):
        if ext in IMAGE_MIME:
            if ext == ".svg":
                _validate_svg_bytes(data, rel_repo, self.errors)
            elif ext == ".png":
                if not data.startswith(b"\x89PNG\r\n\x1a\n"):
                    self._add_error(f"{rel_repo}: not a valid PNG image")
            elif ext in (".jpg", ".jpeg"):
                if not data.startswith(b"\xff\xd8\xff"):
                    self._add_error(f"{rel_repo}: not a valid JPEG image")
            elif ext == ".gif":
                if not (data.startswith(b"GIF87a") or data.startswith(b"GIF89a")):
                    self._add_error(f"{rel_repo}: not a valid GIF image")
            elif ext == ".webp":
                if len(data) < 12 or data[:4] != b"RIFF" or data[8:12] != b"WEBP":
                    self._add_error(f"{rel_repo}: not a valid WebP image")
        elif ext == ".md":
            if b"\x00" in data:
                self._add_error(f"{rel_repo}: NUL byte in markdown file")
            if data.startswith(b"#!") or data.startswith(b"\x7fELF") or data.startswith(b"MZ"):
                self._add_error(f"{rel_repo}: executable content is not allowed")
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                self._add_error(f"{rel_repo}: markdown file is not valid UTF-8")
        elif ext == ".pdf":
            if not data.startswith(b"%PDF"):
                self._add_error(f"{rel_repo}: linked file is not a PDF")
            if re.search(rb"/JavaScript\b|/JS\b|/Launch\b|/GoToR\b|/EmbeddedFile\b", data):
                self._add_error(f"{rel_repo}: PDF contains active or remote content")
        elif ext == ".csv":
            if b"\x00" in data:
                self._add_error(f"{rel_repo}: NUL byte in CSV file")
            if data.startswith(b"#!") or data.startswith(b"\x7fELF") or data.startswith(b"MZ"):
                self._add_error(f"{rel_repo}: executable content is not allowed")
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                self._add_error(f"{rel_repo}: CSV file is not valid UTF-8")

    def resolve_local(self, raw, base_dir, kind, context):
        """Resolve and validate a local relative reference.

        kind: 'image' (img src/srcset), 'css' (CSS url), 'anchor' (a href),
        or 'svg' (already handled separately; only #fragment allowed).
        """
        raw = "" if raw is None else str(raw)
        s = raw.strip()
        if not s:
            self._add_error(f"{context}: empty reference is not allowed")
            return None
        if SWIFT_RE.search(s):
            self._add_error(f"{context}: control character in reference {raw!r}")
            return None
        if s.startswith("#"):
            return {"kind": "fragment", "raw": raw}
        if s.startswith("//"):
            self._add_error(f"{context}: remote/protocol-relative reference is not allowed: {raw}")
            return None
        if SCHEME_RE.match(s):
            self._add_error(f"{context}: URL scheme or absolute file URL is not allowed: {raw}")
            return None
        if "\\" in s:
            self._add_error(f"{context}: backslash in local reference is not allowed: {raw}")
            return None
        path_part = s.split("#", 1)[0].split("?", 1)[0]
        if not path_part:
            self._add_error(f"{context}: empty local path in reference: {raw}")
            return None
        try:
            decoded = unquote(path_part, errors="strict")
        except UnicodeDecodeError:
            self._add_error(f"{context}: invalid percent-encoding in reference: {raw}")
            return None
        if SWIFT_RE.search(decoded) or "\\" in decoded:
            self._add_error(f"{context}: unsafe characters in local path: {raw}")
            return None
        if decoded.startswith("/") or re.match(r"^[A-Za-z]:", decoded):
            self._add_error(f"{context}: absolute paths are not allowed: {raw}")
            return None
        parts = decoded.split("/")
        # Empty components (double slash) or '.' components are rejected for
        # predictability; '..' is resolved and scope-checked below.
        if any(p in ("", ".") for p in parts):
            self._add_error(f"{context}: non-canonical local path: {raw}")
            return None
        if any(p.startswith(".") and p not in (".", "..") for p in parts):
            self._add_error(f"{context}: hidden/dotfile paths are not allowed: {raw}")
            return None
        if any(":" in p for p in parts):
            self._add_error(f"{context}: colon in local path is not allowed: {raw}")
            return None
        base_abs = os.path.abspath(base_dir)
        abs_candidate = os.path.normpath(os.path.join(base_abs, *parts))
        rel_repo = _safe_rel(abs_candidate, self.repo_root)
        if rel_repo is None or rel_repo == ".":
            self._add_error(f"{context}: reference escapes the handbook tree: {raw}")
            return None
        rel_parts = rel_repo.split("/")
        allowed = (
            rel_parts[0] == self.docs_name
            or rel_parts[0] == "assets"
            or rel_repo in ("README.md", "SETUP.md")
        )
        if not allowed:
            self._add_error(
                f"{context}: path is outside allowlisted local inputs "
                f"(docs/, assets/, README.md, SETUP.md): {raw}"
            )
            return None
        ext = os.path.splitext(rel_repo)[1].lower()
        is_performance_csv = rel_repo == PERFORMANCE_CSV_REL
        if kind == "image" or kind == "css":
            if ext not in IMAGE_MIME:
                self._add_error(f"{context}: unsupported or executable resource type: {raw}")
                return None
        elif kind == "anchor":
            if ext not in LOCAL_LINK_EXTS and not is_performance_csv:
                self._add_error(f"{context}: unsupported or executable link target type: {raw}")
                return None
        else:
            self._add_error(f"{context}: unsupported reference kind: {raw}")
            return None

        is_output_artifact = abs_candidate == os.path.join(self.docs_abs, "design.pdf")
        st, err = self._walk_regular(abs_candidate, rel_repo)
        if err == "missing":
            if is_output_artifact:
                return {
                    "kind": "artifact",
                    "rel_repo": rel_repo,
                    "abs": abs_candidate,
                    "ext": ext,
                    "raw": raw,
                    "data_uri": None,
                    "copy": False,
                }
            self._add_error(f"{context}: missing local asset: {raw} ({rel_repo})")
            return None
        if err:
            if err == "symlink":
                self._add_error(f"{context}: symlink is not allowed: {raw} ({rel_repo})")
            else:
                self._add_error(f"{context}: unsafe local asset ({err}): {raw} ({rel_repo})")
            return None
        if st.st_size == 0:
            if is_output_artifact:
                return {
                    "kind": "artifact",
                    "rel_repo": rel_repo,
                    "abs": abs_candidate,
                    "ext": ext,
                    "raw": raw,
                    "data_uri": None,
                    "copy": False,
                }
            self._add_error(f"{context}: referenced local asset is empty: {raw} ({rel_repo})")
            return None
        data = self._read_asset(abs_candidate, rel_repo)
        if is_output_artifact:
            # The current PDF is the artifact being replaced, never an input
            # to validation or staging.
            return {
                "kind": "artifact",
                "rel_repo": rel_repo,
                "abs": abs_candidate,
                "ext": ext,
                "raw": raw,
                "data_uri": None,
                "copy": False,
            }
        self._validate_content(rel_repo, ext, data, kind)
        if kind in ("image", "css"):
            mime = IMAGE_MIME[ext]
            data_uri = f"data:{mime};base64," + base64.b64encode(data).decode("ascii")
            result = {
                "kind": "image",
                "rel_repo": rel_repo,
                "abs": abs_candidate,
                "ext": ext,
                "mime": mime,
                "raw": raw,
                "data_uri": data_uri,
                "data": data,
                "copy": True,
            }
        else:
            result = {
                "kind": "anchor",
                "rel_repo": rel_repo,
                "abs": abs_candidate,
                "ext": ext,
                "raw": raw,
                "data_uri": None,
                "data": data,
                # The allowlisted measurements CSV is an offline bundle link
                # target only. Keep it out of the static PDF staging tree.
                "copy": not is_performance_csv,
            }
        self.local_refs[rel_repo] = result
        return result


# ---------------------------------------------------------------------------
# HTML preflight parser and staged document builder
# ---------------------------------------------------------------------------

def _parse_srcset(value):
    """Parse a srcset string into [(url, descriptor)]."""
    candidates = []
    for raw_part in value.split(","):
        part = raw_part.strip()
        if not part:
            continue
        bits = part.split(None, 1)
        url = bits[0]
        descriptor = bits[1].strip() if len(bits) > 1 else ""
        candidates.append((url, descriptor))
    return candidates


def _build_start_tag(tag, attrs, self_closing):
    parts = [tag]
    for name, value in attrs:
        if value is None:
            parts.append(name)
        else:
            parts.append(f'{name}="{html.escape(str(value), quote=True)}"')
    return "<" + " ".join(parts) + (" />" if self_closing else ">")


class PreflightHTML(HTMLParser):
    def __init__(self, source, registry, source_rel):
        super().__init__(convert_charrefs=True)
        self.source = source
        self.registry = registry
        self.errors = registry.errors
        self.source_rel = source_rel
        self.line_starts = [0]
        for m in re.finditer("\n", source):
            self.line_starts.append(m.end())
        self.removals = []        # (start, end, '')
        self.replacements = []    # (start, end, text)
        self.script_start = None
        self.script_count = 0
        self.style_blocks = []
        self.svg_depth = 0
        self.pages = 0
        self.img_tags = []
        self.images = []
        self.anchors = 0
        self.styles_seen = 0
        self.ids = set()

    def _offset(self):
        line, col = self.getpos()
        if line - 1 < len(self.line_starts):
            return self.line_starts[line - 1] + col
        return 0

    def _err(self, message):
        self.errors.append(f"{self.source_rel}: {message}")

    def handle_decl(self, decl):
        if not re.match(r"(?i)^doctype\s+html\b", decl.strip()):
            self._err(f"unsupported document declaration: <!{decl[:40]}>")

    def handle_pi(self, data):
        self._err(f"processing instruction not allowed: <?{data[:40]}>")

    def unknown_decl(self, data):
        self._err(f"unknown declaration not allowed: <!{data[:40]}>")

    def handle_comment(self, data):
        if re.search(r"<\s*(script|iframe|object|embed)\b", data, re.I):
            self._err("HTML comment contains an executable/embedded tag string")

    def handle_startendtag(self, tag, attrs):
        self._handle_open(tag, attrs, True)

    def handle_starttag(self, tag, attrs):
        self._handle_open(tag, attrs, False)

    def handle_endtag(self, tag):
        tag = tag.lower()
        offset = self._offset()
        gt = self.source.find(">", offset)
        end = len(self.source) if gt < 0 else gt + 1
        if tag == "script":
            if self.script_start is None:
                self._err("stray </script> end tag")
            else:
                self.removals.append((self.script_start, end, ""))
                self.script_start = None
            return
        if tag == "style":
            if not self.style_blocks:
                self._err("stray </style> end tag")
                return
            block = self.style_blocks.pop()
            content_start = block["tag_end"]
            content_end = offset
            if content_end < content_start:
                self._err("malformed <style> block")
                return
            raw_css = self.source[content_start:content_end]
            repls = scan_css(
                raw_css,
                f"{self.source_rel} <style>",
                block["mode"],
                self.errors,
                registry=self.registry,
                base_dir=self.registry.docs_abs,
            )
            if repls:
                new_css = _apply_replacements(raw_css, repls)
                if "</style" in new_css.lower():
                    self._err("generated CSS contains a premature </style>")
                    return
                self.replacements.append((content_start, content_end, new_css))
            return
        if tag == "svg" and self.svg_depth > 0:
            self.svg_depth -= 1

    def handle_data(self, data):
        return

    def _handle_open(self, tag, attrs, self_closing):
        tag = tag.lower()
        start = self._offset()
        raw_start_tag = self.get_starttag_text() or ""
        tag_end = start + len(raw_start_tag)
        if tag == "script":
            self.script_count += 1
            for name, value in attrs:
                lname = name.lower()
                if lname in ("src", "href", "xlink:href", "srcdoc") or HANDLER_ATTR_RE.match(lname):
                    self._err(f"external/active script attribute not allowed: {name}")
                elif lname not in ("type", "charset", "defer", "async", "crossorigin", "integrity", "nomodule", "id", "class"):
                    self._err(f"unexpected attribute on <script>: {name}")
            if self_closing:
                self.removals.append((start, tag_end, ""))
            else:
                if self.script_start is not None:
                    self._err("nested <script> tag")
                self.script_start = start
            return

        if tag == "style":
            self.styles_seen += 1
            if not self_closing:
                self.style_blocks.append({
                    "tag_end": tag_end,
                    "mode": "svg" if self.svg_depth > 0 else "html",
                })
            # Still validate attributes on <style> (e.g. no onload/style-with-url)
            self._validate_generic_attrs(tag, attrs, self_closing)
            return

        if tag in DENY_HTML_TAGS:
            self._err(f"forbidden HTML element <{tag}>")

        seen = set()
        mutable_attrs = []
        for name, value in attrs:
            lname = name.lower()
            if lname in seen:
                self._err(f"duplicate attribute {lname} on <{tag}>")
            seen.add(lname)
            mutable_attrs.append([lname, value])

        # Identify ids for potential future link checks and page counting.
        for name, value in mutable_attrs:
            if name == "id" and value:
                self.ids.add(value)

        if tag == "section":
            classes = ""
            for name, value in mutable_attrs:
                if name == "class" and value:
                    classes = value
            if "sheet" in classes.split():
                self.pages += 1

        svg_context = tag == "svg" or self.svg_depth > 0 or tag in (
            "path", "g", "use", "defs", "symbol", "marker", "lineargradient",
            "radialgradient", "filter", "clippath", "pattern", "rect", "circle",
            "ellipse", "line", "polygon", "polyline", "text", "tspan",
        )
        needs_rewrite = tag == "img"

        # Validate attributes first, without yet doing img src rewriting.
        remove_attr_indices = set()
        img_src = None
        img_srcset = None
        img_alt_present = False
        for idx, (name, value) in enumerate(mutable_attrs):
            if name == "alt" and tag == "img":
                img_alt_present = True
            if name == "style":
                css_val = value or ""
                repls = scan_css(
                    css_val,
                    f"{self.source_rel} <{tag} style>",
                    "svg" if svg_context else "html",
                    self.errors,
                    registry=self.registry,
                    base_dir=self.registry.docs_abs,
                )
                if repls and value is not None:
                    mutable_attrs[idx][1] = _apply_replacements(css_val, repls)
                    needs_rewrite = True
                continue
            if name == "srcset":
                if tag != "img":
                    self._err(f"srcset not allowed on <{tag}>")
                else:
                    img_srcset = value or ""
                continue
            if tag == "img" and name == "src":
                img_src = value
                continue
            if tag == "meta":
                if name == "http-equiv":
                    self._err("http-equiv meta tags are not allowed in design.html")
                elif name in DENY_ATTRS or HANDLER_ATTR_RE.match(name):
                    self._err(f"forbidden attribute {name} on <meta>")
                continue
            if tag == "script":
                continue
            if name in DENY_ATTRS or HANDLER_ATTR_RE.match(name):
                if name in DENY_ATTRS:
                    self._err(f"forbidden attribute {name} on <{tag}>")
                else:
                    self._err(f"inline event handler attribute {name} on <{tag}>")
                continue
            if name in URL_ATTRS or name == "xlink:href":
                if tag == "img" and name == "src":
                    continue
                if name == "href" and value and value.strip().startswith("#"):
                    v = value.strip()
                    if len(v) < 2 or SWIFT_RE.search(v) or "\\" in v:
                        self._err(f"unsafe fragment link on <{tag}>: {value!r}")
                    continue
                if tag == "a" and name == "href":
                    self.anchors += 1
                    res = self.registry.resolve_local(
                        value or "", self.registry.docs_abs, "anchor",
                        f"{self.source_rel} <a href>",
                    )
                    if res is not None:
                        # Source HTML keeps its relative links untouched.
                        # The staged print copy keeps only internal #fragment
                        # navigation so Chrome cannot emit file:// URI link
                        # annotations into the PDF.
                        remove_attr_indices.add(idx)
                        needs_rewrite = True
                    continue
                if svg_context and tag != "a":
                    v = (value or "").strip()
                    if not v.startswith("#") or len(v) < 2:
                        self._err(
                            f"SVG attribute {name} on <{tag}> must be an internal #fragment, got {value!r}"
                        )
                    elif SWIFT_RE.search(v) or "\\" in v:
                        self._err(f"unsafe characters in SVG {name} on <{tag}>")
                    continue
                # Generic URL attribute on another element: only local links
                # or CSS-style image refs are accepted.
                if name in ("background",) and "url(" in (value or "").lower():
                    pass  # handled by the CSS-url attribute branch below
                elif tag in ("a", "area") and name == "href":
                    self.anchors += 1
                    self.registry.resolve_local(
                        value or "", self.registry.docs_abs, "anchor",
                        f"{self.source_rel} <{tag} href>",
                    )
                    continue
                else:
                    self._err(f"URL attribute {name} is not allowed on <{tag}>")
                    continue
            if name in SVG_URL_ATTRS or (value is not None and "url(" in value.lower() and name not in ("alt", "title", "aria-label", "content", "data-title", "data-part")):
                if value is not None and "url(" in value.lower():
                    repls = scan_css(
                        value,
                        f"{self.source_rel} <{tag} {name}>",
                        "svg" if svg_context else "html",
                        self.errors,
                        registry=self.registry,
                        base_dir=self.registry.docs_abs,
                    )
                    if repls:
                        mutable_attrs[idx][1] = _apply_replacements(value, repls)
                        needs_rewrite = True

        if remove_attr_indices:
            mutable_attrs = [
                item for i, item in enumerate(mutable_attrs)
                if i not in remove_attr_indices
            ]

        if tag == "img":
            self.img_tags.append(tag)
            if not img_alt_present:
                self._err("<img> is missing an alt attribute")
            if img_src is None and img_srcset is None:
                self._err("<img> is missing src")
            src_res = None
            srcset_first = None
            if img_srcset is not None:
                candidates = _parse_srcset(img_srcset)
                if not candidates:
                    self._err("<img> srcset has no candidates")
                for url, descriptor in candidates:
                    if descriptor and not re.match(r"^(?:\d+(?:\.\d+)?[wx])$", descriptor):
                        self._err(f"unsupported srcset descriptor {descriptor!r}")
                    res = self.registry.resolve_local(
                        url, self.registry.docs_abs, "image",
                        f"{self.source_rel} <img srcset>",
                    )
                    if res is not None and srcset_first is None:
                        srcset_first = res
                needs_rewrite = True
            if img_src is not None:
                src_res = self.registry.resolve_local(
                    img_src, self.registry.docs_abs, "image",
                    f"{self.source_rel} <img src>",
                )
            elif srcset_first is not None:
                src_res = srcset_first
            if src_res is not None and src_res.get("kind") == "image":
                self.images.append(src_res)
                # Rewrite attrs: inline validated src, remove srcset.
                new_attrs = []
                had_src = False
                for name, value in mutable_attrs:
                    if name == "srcset":
                        continue
                    if name == "src":
                        new_attrs.append(["src", src_res["data_uri"]])
                        had_src = True
                    else:
                        new_attrs.append([name, value])
                if not had_src:
                    new_attrs.append(["src", src_res["data_uri"]])
                mutable_attrs = new_attrs
                needs_rewrite = True

        if tag == "svg" and not self_closing:
            self.svg_depth += 1

        if needs_rewrite:
            self.replacements.append(
                (start, tag_end, _build_start_tag(tag, mutable_attrs, self_closing))
            )

    def _validate_generic_attrs(self, tag, attrs, self_closing):
        for name, value in attrs:
            lname = name.lower()
            if HANDLER_ATTR_RE.match(lname):
                self._err(f"inline event handler attribute {lname} on <{tag}>")
            elif lname in DENY_ATTRS:
                self._err(f"forbidden attribute {lname} on <{tag}>")
            elif lname == "style":
                scan_css(
                    value or "",
                    f"{self.source_rel} <{tag} style>",
                    "svg" if self.svg_depth > 0 else "html",
                    self.errors,
                    registry=self.registry,
                    base_dir=self.registry.docs_abs,
                )
            elif lname in URL_ATTRS:
                self._err(f"URL attribute {lname} is not allowed on <{tag}>")

    def finish(self):
        if self.script_start is not None:
            self._err("unclosed <script> element")
        if self.style_blocks:
            self._err("unclosed <style> element")
        if self.pages < 1:
            self._err("no sheet sections found (expected <section class=\"sheet ...\">)")


class StagedAudit(HTMLParser):
    """Second-pass audit of the generated staged document."""

    def __init__(self, errors):
        super().__init__(convert_charrefs=True)
        self.errors = errors
        self.csp_count = 0

    def handle_starttag(self, tag, attrs):
        self._check(tag, attrs)

    def handle_startendtag(self, tag, attrs):
        self._check(tag, attrs)

    def _check(self, tag, attrs):
        tag = tag.lower()
        if tag == "script":
            self.errors.append("staged document still contains a <script> element")
        if tag in DENY_HTML_TAGS:
            self.errors.append(f"staged document contains forbidden <{tag}>")
        d = {n.lower(): v for n, v in attrs}
        for n, v in attrs:
            lname = n.lower()
            if HANDLER_ATTR_RE.match(lname):
                self.errors.append(f"staged document contains handler {lname} on <{tag}>")
            if lname == "http-equiv":
                if tag != "meta" or (d.get("content") != CSP):
                    self.errors.append("staged document contains unexpected http-equiv meta")
                else:
                    self.csp_count += 1
            if lname in ("src", "srcset") and tag == "img":
                if lname == "srcset":
                    self.errors.append("staged document still has img srcset")
                elif not (v or "").startswith("data:image/"):
                    self.errors.append("staged img src is not an inlined data:image/ URL")
            if lname in ("href", "xlink:href"):
                val = (v or "").strip()
                if SCHEME_RE.match(val) or val.startswith("//"):
                    self.errors.append(f"staged document contains external link target: {val}")
            if lname == "style" and "url(" in (v or "").lower():
                # Validate no non-data/non-fragment CSS urls remain.
                if re.search(r"url\(\s*['\"]?(?!#|data:)", v or "", re.I):
                    self.errors.append("staged style attribute contains non-inlined url()")

    def finish(self):
        if self.csp_count != 1:
            self.errors.append(f"staged document expected one CSP meta, found {self.csp_count}")


def _build_staged_html(source, parser, stage_root, docs_rel_name):
    replacements = list(parser.removals) + list(parser.replacements)
    staged = _apply_replacements(source, replacements)
    head_match = re.search(r"<head\b[^>]*>", staged, re.I)
    if not head_match:
        raise PreflightError("design.html has no <head> element")
    insert_at = head_match.end()
    # Keep <meta charset> early: place CSP right after it when present in head.
    head_end = staged.lower().find("</head", insert_at)
    head_scope = staged[insert_at:head_end if head_end >= 0 else len(staged)]
    charset_match = re.search(r"<meta\b[^>]*\bcharset\b[^>]*>", head_scope, re.I)
    if charset_match:
        insert_at = insert_at + charset_match.end()
    staged = staged[:insert_at] + "\n" + CSP_META + staged[insert_at:]
    if re.search(r"<\s*script\b", staged, re.I):
        raise PreflightError("internal error: staged HTML still contains a script tag")
    audit_errors = []
    audit = StagedAudit(audit_errors)
    audit.feed(staged)
    audit.close()
    audit.finish()
    if audit_errors:
        raise PreflightError("staged HTML audit failed: " + "; ".join(_dedupe(audit_errors)))
    return staged


def cmd_stage(args):
    docs_dir = args.docs
    stage_dir = args.stage
    try:
        registry = Registry(docs_dir)
    except PreflightError as exc:
        print(f"design_export: {exc}", file=sys.stderr)
        return 1
    docs_abs = registry.docs_abs
    html_path = os.path.join(docs_abs, "design.html")
    rel_html = _safe_rel(html_path, registry.repo_root) or "design.html"
    # Source document itself must be a regular non-symlink file.
    try:
        st = os.lstat(html_path)
    except FileNotFoundError:
        print("design_export: docs/design.html was not found", file=sys.stderr)
        return 1
    if stat.S_ISLNK(st.st_mode):
        print("design_export: design.html must not be a symlink", file=sys.stderr)
        return 1
    if not stat.S_ISREG(st.st_mode):
        print("design_export: design.html is not a regular file", file=sys.stderr)
        return 1
    try:
        source = _read_nofollow(html_path).decode("utf-8", errors="strict")
    except (PreflightError, UnicodeDecodeError) as exc:
        print(f"design_export: design.html could not be read as UTF-8: {exc}", file=sys.stderr)
        return 1

    parser = PreflightHTML(source, registry, rel_html)
    try:
        parser.feed(source)
        parser.close()
    except Exception as exc:  # parser errors are fail-closed
        registry.errors.append(f"HTML parse error: {exc}")
    parser.finish()

    if registry.errors:
        for message in _dedupe(registry.errors):
            print(f"design_export: preflight failed: {message}", file=sys.stderr)
        print(
            "design_export: preflight failed; design.pdf was not changed.",
            file=sys.stderr,
        )
        return 1

    try:
        staged_html = _build_staged_html(source, parser, stage_dir, registry.docs_name)
    except PreflightError as exc:
        print(f"design_export: {exc}", file=sys.stderr)
        return 1

    stage_abs = os.path.abspath(stage_dir)
    if os.path.lexists(stage_abs):
        print(f"design_export: staging directory already exists: {stage_abs}", file=sys.stderr)
        return 1
    try:
        os.makedirs(stage_abs, mode=0o700)
        # Copy only the allowlisted local files referenced by design.html.
        for rel_repo, info in sorted(registry.local_refs.items()):
            if not info.get("copy"):
                continue
            rel_to_stage = _safe_rel(os.path.join(stage_abs, *rel_repo.split("/")), stage_abs)
            if rel_to_stage is None:
                raise PreflightError(f"refusing unsafe staging path: {rel_repo}")
            target = os.path.join(stage_abs, *rel_repo.split("/"))
            parent = os.path.dirname(target)
            os.makedirs(parent, mode=0o700, exist_ok=True)
            data = registry._read_asset(info["abs"], rel_repo)
            with open(target, "xb") as fh:
                fh.write(data)
            os.chmod(target, 0o600)
        staged_docs = os.path.join(stage_abs, registry.docs_name)
        os.makedirs(staged_docs, mode=0o700, exist_ok=True)
        staged_html_path = os.path.join(staged_docs, "design.html")
        with open(staged_html_path, "x", encoding="utf-8", newline="") as fh:
            fh.write(staged_html)
        os.chmod(staged_html_path, 0o600)
    except (OSError, PreflightError) as exc:
        print(f"design_export: staging failed: {exc}", file=sys.stderr)
        return 1

    screens = sum(
        1 for res in parser.images
        if res.get("rel_repo", "").startswith(registry.docs_name + "/screens/")
    )
    plates = sum(
        1 for res in parser.images
        if res.get("rel_repo", "").startswith(registry.docs_name + "/visuals/")
        and res.get("ext") == ".svg"
    )
    assets = sum(1 for info in registry.local_refs.values() if info.get("copy"))
    print(f"pages={parser.pages}")
    print(f"images={len(parser.images)}")
    print(f"screens={screens}")
    print(f"plates={plates}")
    print(f"assets={assets}")
    print(f"anchors={parser.anchors}")
    print(f"scripts_removed={parser.script_count}")
    print(f"staged_html={staged_html_path}")
    print(f"staged_uri={Path(staged_html_path).as_uri()}")
    return 0


# ---------------------------------------------------------------------------
# Safe output checks, PDF verification and atomic same-filesystem install
# ---------------------------------------------------------------------------

def _check_dest(dest):
    dest = os.path.abspath(dest)
    parent = os.path.dirname(dest)
    try:
        pst = os.lstat(parent)
    except FileNotFoundError:
        raise PreflightError(f"output directory does not exist: {parent}")
    if stat.S_ISLNK(pst.st_mode):
        raise PreflightError(f"output directory must not be a symlink: {parent}")
    if not stat.S_ISDIR(pst.st_mode):
        raise PreflightError(f"output directory is not a directory: {parent}")
    if os.path.lexists(dest):
        st = os.lstat(dest)
        if stat.S_ISLNK(st.st_mode):
            raise PreflightError(f"refusing symlink output path: {dest}")
        if stat.S_ISDIR(st.st_mode):
            raise PreflightError(f"refusing directory output path: {dest}")
        if not stat.S_ISREG(st.st_mode):
            raise PreflightError(f"refusing non-regular output path: {dest}")
    return dest, parent


def cmd_check_output(args):
    try:
        _check_dest(args.dest)
    except PreflightError as exc:
        print(f"design_export: {exc}", file=sys.stderr)
        return 1
    return 0


def cmd_install(args):
    try:
        dest, parent = _check_dest(args.dest)
        st = os.lstat(args.src)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise PreflightError(f"source PDF is not a regular file: {args.src}")
        if st.st_size <= 0:
            raise PreflightError(f"source PDF is empty: {args.src}")
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
        src_fd = os.open(args.src, flags)
        tmp_path = None
        try:
            src_st = os.fstat(src_fd)
            if not stat.S_ISREG(src_st.st_mode):
                raise PreflightError(f"source PDF is not a regular file: {args.src}")
            fd, tmp_path = tempfile.mkstemp(prefix=".design.pdf.tmp.", dir=parent)
            with os.fdopen(fd, "wb") as out_fh:
                while True:
                    chunk = os.read(src_fd, 1024 * 1024)
                    if not chunk:
                        break
                    out_fh.write(chunk)
                out_fh.flush()
                os.fsync(out_fh.fileno())
            os.chmod(tmp_path, 0o644)
            # Re-check the destination immediately before the atomic replace.
            dest, parent = _check_dest(args.dest)
            os.replace(tmp_path, dest)
            tmp_path = None
            try:
                dfd = os.open(parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
            except OSError:
                pass
        finally:
            os.close(src_fd)
            if tmp_path is not None:
                try:
                    os.unlink(tmp_path)
                except OSError:
                    pass
    except (PreflightError, OSError) as exc:
        print(f"design_export: install failed: {exc}", file=sys.stderr)
        return 1
    return 0


def _pdf_chunks(data):
    yield data
    for m in re.finditer(rb"stream\r?\n", data):
        start = m.end()
        end = data.find(b"endstream", start)
        if end < 0:
            continue
        chunk = data[start:end]
        candidates = [chunk, chunk.rstrip(b"\r\n")]
        if chunk.endswith(b"\n"):
            candidates.append(chunk[:-1])
        for cand in candidates:
            try:
                yield zlib.decompress(cand)
                break
            except zlib.error:
                continue


def cmd_check_pdf(args):
    errors = []
    try:
        data = open(args.pdf, "rb").read()
    except OSError as exc:
        print(f"design_export: cannot read PDF: {exc}", file=sys.stderr)
        return 1
    if not data.startswith(b"%PDF"):
        errors.append("output does not start with %PDF")
    chunks = list(_pdf_chunks(data))
    # Any URI action, remote goto, launch, JavaScript or embedded file is a
    # leak/active content and fails closed.
    forbidden_tokens = [
        (rb"/URI\b", "URI link annotation"),
        (rb"/JavaScript\b", "JavaScript action"),
        (rb"/JS\b", "JavaScript action"),
        (rb"/Launch\b", "Launch action"),
        (rb"/GoToR\b", "remote GoTo action"),
        (rb"/EmbeddedFile\b", "embedded file"),
    ]
    for pattern, label in forbidden_tokens:
        for chunk in chunks:
            m = re.search(pattern, chunk)
            if m:
                snippet = chunk[max(0, m.start() - 24):m.start() + 100]
                errors.append(f"PDF contains {label}: {snippet!r}")
                break
    for chunk in chunks:
        m = re.search(rb"file://", chunk, re.I)
        if m:
            errors.append(f"PDF contains file:// URI leak: {chunk[max(0, m.start()-20):m.start()+120]!r}")
            break
    for forbid in args.forbid or []:
        if not forbid:
            continue
        needle = os.path.abspath(forbid).encode("utf-8", "surrogateescape")
        if needle and any(needle in chunk for chunk in chunks):
            errors.append(f"PDF contains forbidden local path: {forbid}")
    if errors:
        for msg in _dedupe(errors):
            print(f"design_export: PDF check failed: {msg}", file=sys.stderr)
        return 1
    return 0



# ---------------------------------------------------------------------------
# Designer archive builder (dist/aero-designer.zip)
# ---------------------------------------------------------------------------

ARCHIVE_ROOT = "aero-design-handbook"
ARCHIVE_FIXED_TIME = (2026, 12, 16, 0, 0, 0)


def _archive_file_bytes(path):
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        raise PreflightError(f"archive input must not be a symlink: {path}")
    if not stat.S_ISREG(st.st_mode):
        raise PreflightError(f"archive input is not a regular file: {path}")
    if st.st_size == 0:
        raise PreflightError(f"archive input is empty: {path}")
    return _read_nofollow(path)


def cmd_archive(args):
    repo = os.path.realpath(os.path.abspath(args.repo))
    out = os.path.abspath(args.out)
    try:
        if not os.path.isdir(repo):
            raise PreflightError(f"repository root not found: {repo}")
        out_parent = os.path.dirname(out)
        if not os.path.exists(out_parent):
            os.makedirs(out_parent, mode=0o755, exist_ok=True)
        out, out_parent = _check_dest(out)

        files = []
        # Explicit top-level documents and assets matching the existing archive.
        static_files = [
            "assets/aero.svg",
            "assets/aero.png",
            "README.md",
            "SETUP.md",
            "docs/design.pdf",
            "docs/design.html",
            "docs/export-design.sh",
            "docs/design_export.py",
            "docs/export-designer-zip.sh",
            "docs/verification.md",
            "docs/security-performance.md",
            "docs/performance-runs.csv",
            "docs/rustsec-audit.md",
        ]
        for rel in static_files:
            path = os.path.join(repo, *rel.split("/"))
            if not os.path.isfile(path) or os.path.islink(path):
                raise PreflightError(f"archive input missing or unsafe: {rel}")
            files.append(rel)
        # Screens and vector plates are discovered from their dedicated folders;
        # stray files elsewhere under docs/ (e.g. proof renders) are excluded.
        for dir_rel, ext in (("docs/screens", ".png"), ("docs/visuals", ".svg")):
            dir_abs = os.path.join(repo, *dir_rel.split("/"))
            if not os.path.isdir(dir_abs) or os.path.islink(dir_abs):
                raise PreflightError(f"archive directory missing or unsafe: {dir_rel}")
            found = sorted(
                name for name in os.listdir(dir_abs)
                if name.endswith(ext) and not name.startswith(".")
            )
            if not found:
                raise PreflightError(f"archive directory contains no {ext} files: {dir_rel}")
            for name in found:
                path = os.path.join(dir_abs, name)
                if os.path.islink(path) or not os.path.isfile(path):
                    raise PreflightError(f"archive input missing or unsafe: {dir_rel}/{name}")
                files.append(f"{dir_rel}/{name}")

        dirs = [ARCHIVE_ROOT, f"{ARCHIVE_ROOT}/assets", f"{ARCHIVE_ROOT}/docs",
                f"{ARCHIVE_ROOT}/docs/screens", f"{ARCHIVE_ROOT}/docs/visuals"]

        fd, tmp_path = tempfile.mkstemp(prefix=".aero-designer.zip.tmp.", dir=out_parent)
        try:
            with os.fdopen(fd, "wb") as fh:
                with zipfile.ZipFile(fh, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
                    for d in dirs:
                        zi = zipfile.ZipInfo(d + "/", date_time=ARCHIVE_FIXED_TIME)
                        zi.create_system = 3
                        zi.external_attr = (stat.S_IFDIR | 0o755) << 16
                        zi.external_attr |= 0x10  # MS-DOS directory flag
                        zi.compress_type = zipfile.ZIP_STORED
                        zf.writestr(zi, b"")
                    for rel in files:
                        path = os.path.join(repo, *rel.split("/"))
                        data = _archive_file_bytes(path)
                        zi = zipfile.ZipInfo(f"{ARCHIVE_ROOT}/{rel}", date_time=ARCHIVE_FIXED_TIME)
                        zi.create_system = 3
                        mode = 0o755 if rel.endswith(".sh") else 0o644
                        zi.external_attr = (stat.S_IFREG | mode) << 16
                        zi.compress_type = zipfile.ZIP_DEFLATED
                        zf.writestr(zi, data, compress_type=zipfile.ZIP_DEFLATED, compresslevel=6)
                fh.flush()
                os.fsync(fh.fileno())
            os.chmod(tmp_path, 0o644)
            out, out_parent = _check_dest(out)
            os.replace(tmp_path, out)
            tmp_path = None
            try:
                dfd = os.open(out_parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
                try:
                    os.fsync(dfd)
                finally:
                    os.close(dfd)
            except OSError:
                pass
        finally:
            if tmp_path is not None:
                try:
                    os.unlink(tmp_path)
                except OSError:
                    pass
        with open(out, "rb") as fh:
            digest = hashlib.sha256(fh.read()).hexdigest()
        size = os.path.getsize(out)
        entries = len(dirs) + len(files)
        print(f"Wrote {out} ({entries} entries, {size} bytes, sha256 {digest})")
        return 0
    except (PreflightError, OSError) as exc:
        print(f"design_export: archive failed: {exc}", file=sys.stderr)
        return 1

# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_stage = sub.add_parser("stage", help="validate design.html and build staged local-only copy")
    p_stage.add_argument("--docs", required=True)
    p_stage.add_argument("--stage", required=True)
    p_stage.set_defaults(func=cmd_stage)

    p_check = sub.add_parser("check-output", help="fail closed on directory/symlink output")
    p_check.add_argument("--dest", required=True)
    p_check.set_defaults(func=cmd_check_output)

    p_install = sub.add_parser("install", help="atomically replace a regular output file")
    p_install.add_argument("--src", required=True)
    p_install.add_argument("--dest", required=True)
    p_install.set_defaults(func=cmd_install)

    p_pdf = sub.add_parser("check-pdf", help="check PDF for URI/active-content leaks")
    p_pdf.add_argument("--pdf", required=True)
    p_pdf.add_argument("--forbid", action="append", default=[])
    p_pdf.set_defaults(func=cmd_check_pdf)

    p_archive = sub.add_parser("archive", help="build deterministic dist/aero-designer.zip")
    p_archive.add_argument("--repo", required=True)
    p_archive.add_argument("--out", required=True)
    p_archive.set_defaults(func=cmd_archive)

    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
