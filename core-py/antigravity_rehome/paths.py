"""Cross-platform path validation, file:/// URI conversion, and boundary-aware path rewriting."""

from __future__ import annotations

import os
import re
from pathlib import PurePosixPath, PureWindowsPath
from typing import Iterable, Optional
from urllib.parse import quote, unquote

from .models import RehomeError, SourceOs

_WINDOWS_DEVICE_NAMES = {
    "con",
    "prn",
    "aux",
    "nul",
    *(f"com{i}" for i in range(1, 10)),
    *(f"lpt{i}" for i in range(1, 10)),
}
_FORBIDDEN_WIN_CHARS = set('<>:"|?*')


def current_source_os() -> SourceOs:
    return "windows" if os.name == "nt" else "macos"


def is_windows_path(path: str) -> bool:
    return bool(re.match(r"^[A-Za-z]:[\\/]", path))


def normalize_entry(rel_path: str) -> str:
    """Validate and normalize a relative archive entry path (mirrors Rust paths::normalize_entry)."""
    if not rel_path or "\x00" in rel_path:
        raise RehomeError("package_invalid", "archive entry name is empty or contains NUL")
    if rel_path.startswith("/") or rel_path.startswith("\\"):
        raise RehomeError("package_invalid", f"absolute archive entry not allowed: {rel_path}")
    normalized = rel_path.replace("\\", "/")
    if normalized.endswith("/"):
        raise RehomeError("package_invalid", f"trailing slash not allowed: {rel_path}")
    parts: list[str] = []
    for comp in normalized.split("/"):
        if not comp or comp in (".", ".."):
            raise RehomeError("package_invalid", f"ambiguous path component in entry: {rel_path}")
        if ":" in comp:
            raise RehomeError("package_invalid", f"drive prefix or ADS not allowed: {rel_path}")
        if any(ch in _FORBIDDEN_WIN_CHARS or ord(ch) < 0x20 for ch in comp):
            raise RehomeError("package_invalid", f"forbidden Windows char in entry: {rel_path}")
        if comp.strip() != comp or comp.endswith("."):
            raise RehomeError("package_invalid", f"non-portable entry component: {rel_path}")
        stem = comp.split(".", 1)[0].lower()
        if stem in _WINDOWS_DEVICE_NAMES:
            raise RehomeError("package_invalid", f"Windows device name not allowed: {rel_path}")
        parts.append(comp)
    return "/".join(parts)


def strip_windows_verbatim(path: str) -> str:
    if path.startswith("\\\\?\\UNC\\"):
        return "\\\\" + path[8:]
    if path.startswith("\\\\?\\") and len(path) >= 7 and path[4].isalpha() and path[5] == ":":
        return path[4:]
    return path


def uri_to_local_path(uri: str) -> Optional[str]:
    """Decode an Antigravity folderUri (e.g. file:///d%3A/Work/Demo/My%20App or file:///Users/a/proj)."""
    if not uri or not uri.startswith("file://"):
        return None
    rest = uri[len("file://") :]
    if rest.startswith("localhost/"):
        rest = rest[len("localhost") :]
    decoded = unquote(rest)
    # Windows drive URI: /d:/AI/... or /D:/AI/...
    m = re.match(r"^/([A-Za-z]:)(/.*)?$", decoded)
    if m:
        drive = m.group(1)
        tail = m.group(2) or "/"
        # Keep drive letter as-is (or normalized) with backslashes on Windows-style path
        return f"{drive}{tail.replace('/', '\\')}"
    # POSIX path: /Users/...
    if decoded.startswith("/"):
        return decoded
    return None


def local_path_to_uri(
    local_path: str,
    target_os: Optional[SourceOs] = None,
    encode_colon: bool = True,
) -> str:
    """Encode a Windows or macOS path to Antigravity's native file:/// URI format."""
    cleaned = strip_windows_verbatim(local_path).rstrip("\\/")
    if is_windows_path(cleaned) or (target_os == "windows" and len(cleaned) >= 2 and cleaned[1] == ":"):
        drive_letter = cleaned[0].lower()
        rest = cleaned[2:].replace("\\", "/")
        if not rest.startswith("/"):
            rest = "/" + rest
        encoded_rest = "/".join(quote(seg, safe="-_.~") for seg in rest.split("/"))
        colon = "%3A" if encode_colon else ":"
        return f"file:///{drive_letter}{colon}{encoded_rest}"
    # POSIX / macOS path
    posix = cleaned.replace("\\", "/")
    if not posix.startswith("/"):
        posix = "/" + posix
    encoded = "/".join(quote(seg, safe="-_.~") for seg in posix.split("/"))
    return f"file://{encoded}"


def canonical_path_key(path: str) -> str:
    """Normalized comparison key for matching paths regardless of slash/drive-letter case."""
    cleaned = strip_windows_verbatim(path).replace("\\", "/").rstrip("/")
    if len(cleaned) >= 2 and cleaned[1] == ":":
        return cleaned.lower()
    return cleaned


def portable_project_dir_name(source_path: str, fallback: str = "project") -> str:
    cleaned = strip_windows_verbatim(source_path).rstrip("\\/")
    name = cleaned.replace("\\", "/").rsplit("/", 1)[-1] if cleaned else fallback
    # Strip characters illegal on Windows
    sanitized = "".join("_" if (c in _FORBIDDEN_WIN_CHARS or ord(c) < 0x20) else c for c in name).strip(" .")
    if not sanitized or sanitized.split(".", 1)[0].lower() in _WINDOWS_DEVICE_NAMES:
        sanitized = fallback
    return sanitized


def allocate_project_dir_names(
    projects: list[tuple[str, str, str]],
) -> dict[str, str]:
    """Deterministic unique directory names for projects: list of (project_id, name, source_path)."""
    used: set[str] = set()
    mapping: dict[str, str] = {}
    for project_id, name, source_path in sorted(projects, key=lambda item: (item[0])):
        base = portable_project_dir_name(source_path or name, fallback=f"project-{project_id[:8]}")
        candidate = base
        idx = 2
        while candidate.lower() in used:
            candidate = f"{base}-{project_id[:8]}" if idx == 2 else f"{base}-{idx}"
            idx += 1
        used.add(candidate.lower())
        mapping[project_id] = candidate
    return mapping


def join_target_path(root: str, relative: str, target_os: SourceOs) -> str:
    norm = normalize_entry(relative)
    if target_os == "windows":
        return str(PureWindowsPath(root).joinpath(*norm.split("/")))
    return str(PurePosixPath(root).joinpath(*norm.split("/")))


def _convert_tail_separators(tail: str, style: str) -> str:
    """Convert path separators in a matched subpath tail according to replacement style."""
    if style == "uri_encoded":
        # Preserve already percent-encoded segments, convert backslashes to slashes
        return tail.replace("\\", "/")
    if style == "uri_plain":
        return tail.replace("\\", "/")
    if style == "win_json_escaped":
        return tail.replace("/", "\\\\").replace("\\\\", "\\\\")
    if style == "win_backslash":
        return tail.replace("/", "\\")
    if style == "slash":
        return tail.replace("\\", "/")
    return tail


class PathRewriter:
    """Boundary-aware path & file:/// URI rewriter supporting Win<->Win, Win<->Mac, Mac<->Win."""

    def __init__(
        self,
        mappings: Iterable[tuple[str, str]],
        target_os: SourceOs,
    ):
        self.target_os = target_os
        self.mappings: list[tuple[str, str]] = []
        # Deduplicate & sort longest source path first so nested paths rewrite before parents.
        seen: set[tuple[str, str]] = set()
        cleaned_pairs: list[tuple[str, str]] = []
        for src, dst in mappings:
            if not src or not dst:
                continue
            s_clean = strip_windows_verbatim(src).rstrip("\\/")
            d_clean = strip_windows_verbatim(dst).rstrip("\\/")
            if not s_clean or not d_clean:
                continue
            if canonical_path_key(s_clean) == canonical_path_key(d_clean):
                continue
            key = (canonical_path_key(s_clean), canonical_path_key(d_clean))
            if key not in seen:
                seen.add(key)
                cleaned_pairs.append((s_clean, d_clean))
        cleaned_pairs.sort(key=lambda pair: len(pair[0]), reverse=True)
        self.mappings = cleaned_pairs

        # Precompile (regex, replacement, style) rules and UTF-8 fast-skip needles.
        self._rules: list[tuple[re.Pattern[str], str, str]] = []
        self._byte_needles: list[bytes] = []
        self._build_rules()

    @property
    def is_noop(self) -> bool:
        return not self._rules

    @property
    def byte_needles(self) -> list[bytes]:
        return self._byte_needles

    def may_match_bytes(self, buf: bytes) -> bool:
        if not self._byte_needles:
            return False
        lower_buf = buf.lower()
        return any(needle in lower_buf for needle in self._byte_needles)

    def _add_needle(self, text: str) -> None:
        if not text:
            return
        b = text.lower().encode("utf-8")
        if b and b not in self._byte_needles:
            self._byte_needles.append(b)

    def _build_rules(self) -> None:
        # Tail characters allowed as subpath continuation; stop before quotes, whitespace (except inside non-URI),
        # delimiters, or control chars. We match the exact prefix + optional subpath up to delimiter when needed.
        boundary_lookahead = r"(?=$|[/\\ \"'\)\]\},;?#\r\n\t])"

        for src, dst in self.mappings:
            src_is_win = is_windows_path(src)
            dst_is_win = is_windows_path(dst) or self.target_os == "windows"

            # 1. Percent-encoded file:/// URI (e.g. file:///d%3A/Work/Demo/My%20App)
            src_uri_enc = local_path_to_uri(src, "windows" if src_is_win else "macos", encode_colon=True)
            dst_uri_enc = local_path_to_uri(dst, self.target_os, encode_colon=True)
            # 2. Literal-colon file:/// URI (e.g. file:///d:/Work/Demo/My%20App)
            src_uri_col = local_path_to_uri(src, "windows" if src_is_win else "macos", encode_colon=False)
            dst_uri_col = local_path_to_uri(dst, self.target_os, encode_colon=False)
            # 3. Unencoded literal file:/// URI (with raw spaces/UTF-8)
            src_uri_raw = (
                f"file:///{src[0].lower()}:{src[2:].replace(chr(92), '/')}"
                if src_is_win
                else f"file://{src.replace(chr(92), '/')}"
            )
            dst_uri_raw = (
                f"file:///{dst[0].lower()}:{dst[2:].replace(chr(92), '/')}"
                if dst_is_win
                else f"file://{dst.replace(chr(92), '/')}"
            )

            flags = re.IGNORECASE if src_is_win else 0

            # Register URI rules (longest first)
            uri_pairs: list[tuple[str, str, str]] = [
                (src_uri_enc, dst_uri_enc, "uri_encoded"),
            ]
            if src_uri_col.lower() != src_uri_enc.lower():
                uri_pairs.append((src_uri_col, dst_uri_col, "uri_encoded"))
            if src_uri_raw.lower() not in {src_uri_enc.lower(), src_uri_col.lower()}:
                uri_pairs.append((src_uri_raw, dst_uri_raw, "uri_plain"))
            # Also match %3a lowercase colon variant
            if "%3A" in src_uri_enc:
                # re.IGNORECASE already covers %3a and drive letter case!
                pass

            for u_src, u_dst, style in uri_pairs:
                self._rules.append(
                    (re.compile(re.escape(u_src) + boundary_lookahead, flags), u_dst, style)
                )
                # Needle: last 2 segments of URI or whole URI prefix
                self._add_needle(u_src)

            # 4. Native OS path variants
            src_slash = src.replace("\\", "/")
            dst_slash = dst.replace("\\", "/")
            dst_native = dst.replace("/", "\\") if dst_is_win else dst_slash

            if src_is_win:
                src_backslash = src.replace("/", "\\")
                src_json_escaped = src_backslash.replace("\\", "\\\\")
                dst_json_escaped = dst_native.replace("\\", "\\\\") if dst_is_win else dst_slash

                # JSON-escaped double backslashes first (longer than single backslash)
                self._rules.append(
                    (
                        re.compile(re.escape(src_json_escaped) + boundary_lookahead, re.IGNORECASE),
                        dst_json_escaped,
                        "win_json_escaped" if dst_is_win else "slash",
                    )
                )
                self._add_needle(src_json_escaped)

                # Native single backslash
                self._rules.append(
                    (
                        re.compile(re.escape(src_backslash) + boundary_lookahead, re.IGNORECASE),
                        dst_native,
                        "win_backslash" if dst_is_win else "slash",
                    )
                )
                self._add_needle(src_backslash)

                # Forward slash Windows path (e.g. C:/Users/Alice/.gemini or d:/Work/Demo/...)
                self._rules.append(
                    (
                        re.compile(re.escape(src_slash) + boundary_lookahead, re.IGNORECASE),
                        dst_slash,
                        "slash",
                    )
                )
                self._add_needle(src_slash)
            else:
                # POSIX source path (/Users/alice/Projects/foo)
                self._rules.append(
                    (
                        re.compile(re.escape(src_slash) + boundary_lookahead),
                        dst_native,
                        "win_backslash" if dst_is_win else "slash",
                    )
                )
                self._add_needle(src_slash)

    def rewrite_text(self, text: str) -> str:
        """Rewrite all matched path/URI prefixes in `text` while preserving surrounding content."""
        if not text or not self._rules:
            return text
        out = text
        for pattern, replacement, style in self._rules:
            if not pattern.search(out):
                continue

            # When migrating cross-OS (Win -> Mac or Mac -> Win), also normalize separator slashes
            # immediately following the replaced prefix inside the same path token!
            def _sub(match: re.Match[str], repl: str = replacement, st: str = style) -> str:
                return repl

            out = pattern.sub(_sub, out)

            # Fix immediate cross-OS path separator mismatch right after replacement
            if style == "slash" and "\\" in out:
                # e.g. /Users/bob/proj\sub\file.py -> /Users/bob/proj/sub/file.py
                out = _normalize_following_separators(out, replacement, "/")
            elif style == "win_backslash" and "/" in out:
                out = _normalize_following_separators(out, replacement, "\\")
        return out


def _normalize_following_separators(text: str, prefix: str, target_sep: str) -> str:
    """Normalize path separators immediately following a rewritten root prefix until delimiter."""
    wrong_sep = "\\" if target_sep == "/" else "/"
    idx = 0
    parts: list[str] = []
    plen = len(prefix)
    n = len(text)
    while idx < n:
        pos = text.find(prefix, idx)
        if pos == -1:
            parts.append(text[idx:])
            break
        parts.append(text[idx : pos + plen])
        cur = pos + plen
        if cur < n and text[cur] == wrong_sep:
            # Consume path segment characters until obvious delimiter
            seg_end = cur
            while seg_end < n and text[seg_end] not in ' "\')]},;?#\r\n\t':
                seg_end += 1
            parts.append(text[cur:seg_end].replace(wrong_sep, target_sep))
            idx = seg_end
        else:
            idx = cur
    return "".join(parts)
