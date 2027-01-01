"""Lossless Protobuf wire-format parser, recursive path rewriter, and agyhub_summaries merger.

Operates strictly at the Protobuf wire layer (no proprietary .proto schema needed), while protecting
opaque binary `wire_type=2` blobs (e.g. `trajectory_metadata_blob.f15`) from corruption.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
from typing import Optional

from .models import RehomeError
from .paths import PathRewriter

MAX_FIELD_NUM = 536_870_911  # 2^29 - 1
MAX_DEPTH = 32
ARH2_MEDIA_REF_PREFIX = b"ARH2REF!"
ARH2_MEDIA_REF_LEN = 40
PNG_MAGIC = b"\x89PNG\r\n\x1a\n"
PNG_IEND_TAIL = b"IEND\xaeB`\x82"
MIN_EXTERNALIZE_MEDIA_BYTES = 4096


@dataclass(frozen=True)
class WireField:
    field_num: int
    wire_type: int
    raw_value: bytes  # For varint: encoded varint bytes; for fixed64/32: 8/4 bytes; for len-delim: payload bytes


def encode_varint(value: int) -> bytes:
    if value < 0:
        raise ValueError("varint must be non-negative")
    out = bytearray()
    while True:
        b = value & 0x7F
        value >>= 7
        if value:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def read_varint(buf: bytes, pos: int) -> tuple[int, int]:
    val = 0
    shift = 0
    n = len(buf)
    while pos < n:
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        if not (b & 0x80):
            return val, pos
        shift += 7
        if shift > 63:
            raise ValueError("varint exceeds 64 bits")
    raise ValueError("truncated varint")


def parse_wire_fields(buf: bytes) -> Optional[list[WireField]]:
    """Parse `buf` completely into Protobuf WireFields. Returns None if not a valid complete message."""
    pos = 0
    n = len(buf)
    if n == 0:
        return []
    fields: list[WireField] = []
    while pos < n:
        try:
            tag, pos = read_varint(buf, pos)
        except ValueError:
            return None
        field_num = tag >> 3
        wire_type = tag & 0x07
        if field_num < 1 or field_num > MAX_FIELD_NUM:
            return None
        if wire_type == 0:
            start = pos
            try:
                _, pos = read_varint(buf, pos)
            except ValueError:
                return None
            fields.append(WireField(field_num, 0, buf[start:pos]))
        elif wire_type == 1:
            if pos + 8 > n:
                return None
            fields.append(WireField(field_num, 1, buf[pos : pos + 8]))
            pos += 8
        elif wire_type == 2:
            try:
                length, pos = read_varint(buf, pos)
            except ValueError:
                return None
            if pos + length > n:
                return None
            fields.append(WireField(field_num, 2, buf[pos : pos + length]))
            pos += length
        elif wire_type == 5:
            if pos + 4 > n:
                return None
            fields.append(WireField(field_num, 5, buf[pos : pos + 4]))
            pos += 4
        else:
            # Wire types 3, 4 (deprecated groups) or 6, 7 (invalid) -> treat buffer as non-proto opaque bytes
            return None
    return fields


def encode_wire_fields(fields: list[WireField]) -> bytes:
    parts: list[bytes] = []
    for f in fields:
        tag = (f.field_num << 3) | f.wire_type
        parts.append(encode_varint(tag))
        if f.wire_type == 2:
            parts.append(encode_varint(len(f.raw_value)))
            parts.append(f.raw_value)
        else:
            parts.append(f.raw_value)
    return b"".join(parts)


def _is_clean_utf8_text(raw: bytes) -> Optional[str]:
    if not raw or b"\x00" in raw:
        return None
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return None
    # Reject arbitrary binary blobs that happen to be valid ASCII/UTF-8 with control chars.
    for ch in text:
        code = ord(ch)
        if code < 0x20 and ch not in ("\r", "\n", "\t"):
            return None
    return text


def _rewrite_message(
    buf: bytes,
    rewriter: PathRewriter,
    depth: int,
) -> tuple[bytes, bool]:
    """Recursively rewrite string payloads in a valid Protobuf message. Returns (new_bytes, changed)."""
    if depth > MAX_DEPTH or not buf or not rewriter.may_match_bytes(buf):
        return buf, False

    fields = parse_wire_fields(buf)
    if not fields:
        return buf, False

    changed = False
    new_fields: list[WireField] = []

    for f in fields:
        if f.wire_type != 2 or not f.raw_value or not rewriter.may_match_bytes(f.raw_value):
            new_fields.append(f)
            continue

        # Priority order (critical edge case: a nested message like f1 len=35 is
        # `0x0a 0x23 <35 ASCII bytes>` == "\n#<text>", which ALSO decodes as clean UTF-8!).
        # Therefore we MUST check structured nested-message parsing FIRST when valid!
        text = _is_clean_utf8_text(f.raw_value)
        sub_fields = parse_wire_fields(f.raw_value)
        looks_like_nested_msg = bool(sub_fields) and (
            text is None
            or all(sf.field_num <= 500 for sf in sub_fields)
        )
        if looks_like_nested_msg:
            sub_out, sub_changed = _rewrite_message(f.raw_value, rewriter, depth + 1)
            if sub_changed:
                new_fields.append(WireField(f.field_num, 2, sub_out))
                changed = True
                continue

        if text is not None:
            rewritten_text = rewriter.rewrite_text(text)
            if rewritten_text != text:
                new_fields.append(WireField(f.field_num, 2, rewritten_text.encode("utf-8")))
                changed = True
                continue

        new_fields.append(f)

    if not changed:
        return buf, False

    encoded = encode_wire_fields(new_fields)
    # Mandatory round-trip structural invariant verification!
    reparsed = parse_wire_fields(encoded)
    if reparsed is None or len(reparsed) != len(fields):
        raise RehomeError(
            "restore_failed",
            "protobuf rewrite failed structural invariant check (field count mismatch)",
        )
    for orig, after in zip(fields, reparsed):
        if orig.field_num != after.field_num or orig.wire_type != after.wire_type:
            raise RehomeError(
                "restore_failed",
                "protobuf rewrite failed structural invariant check (tag/wire-type mismatch)",
            )
    return encoded, True


def rewrite_proto_bytes(buf: bytes, rewriter: PathRewriter) -> tuple[bytes, bool]:
    """Losslessly rewrite path/URI references inside a Protobuf binary blob."""
    if not buf or rewriter.is_noop or not rewriter.may_match_bytes(buf):
        return buf, False
    return _rewrite_message(buf, rewriter, 0)


def _is_complete_png(buf: bytes) -> bool:
    if len(buf) < MIN_EXTERNALIZE_MEDIA_BYTES or not buf.startswith(PNG_MAGIC) or not buf.endswith(PNG_IEND_TAIL):
        return False
    pos = 8
    n = len(buf)
    while pos + 12 <= n:
        ln = int.from_bytes(buf[pos : pos + 4], "big")
        ctype = buf[pos + 4 : pos + 8]
        nxt = pos + 12 + ln
        if nxt > n:
            return False
        pos = nxt
        if ctype == b"IEND":
            return pos == n
    return False


def _is_complete_jpeg(buf: bytes) -> bool:
    return (
        len(buf) >= MIN_EXTERNALIZE_MEDIA_BYTES
        and buf.startswith(b"\xff\xd8\xff")
        and buf.endswith(b"\xff\xd9")
    )


def _is_complete_pdf(buf: bytes) -> bool:
    return len(buf) >= MIN_EXTERNALIZE_MEDIA_BYTES and buf.startswith(b"%PDF-")


def _may_contain_media(buf: bytes) -> bool:
    return PNG_MAGIC in buf or b"\xff\xd8\xff" in buf or b"%PDF-" in buf


def _extract_media_rec(
    buf: bytes,
    out_media: dict[str, tuple[str, bytes]],
    depth: int,
) -> tuple[bytes, bool]:
    if depth > MAX_DEPTH or len(buf) < MIN_EXTERNALIZE_MEDIA_BYTES or not _may_contain_media(buf):
        return buf, False
    fields = parse_wire_fields(buf)
    if not fields:
        return buf, False
    changed = False
    new_fields: list[WireField] = []
    for f in fields:
        if f.wire_type != 2 or len(f.raw_value) < MIN_EXTERNALIZE_MEDIA_BYTES:
            new_fields.append(f)
            continue
        ext: Optional[str] = None
        if _is_complete_png(f.raw_value):
            ext = "png"
        elif _is_complete_jpeg(f.raw_value):
            ext = "jpg"
        elif _is_complete_pdf(f.raw_value):
            ext = "pdf"
        if ext is not None:
            digest = hashlib.sha256(f.raw_value).digest()
            sha_hex = digest.hex()
            if sha_hex not in out_media:
                out_media[sha_hex] = (ext, f.raw_value)
            new_fields.append(WireField(f.field_num, 2, ARH2_MEDIA_REF_PREFIX + digest))
            changed = True
            continue
        if _may_contain_media(f.raw_value):
            sub_out, sub_changed = _extract_media_rec(f.raw_value, out_media, depth + 1)
            if sub_changed:
                new_fields.append(WireField(f.field_num, 2, sub_out))
                changed = True
                continue
        new_fields.append(f)
    if not changed:
        return buf, False
    encoded = encode_wire_fields(new_fields)
    reparsed = parse_wire_fields(encoded)
    if reparsed is None or len(reparsed) != len(fields):
        return buf, False
    return encoded, True


def extract_proto_media(buf: bytes, out_media: dict[str, tuple[str, bytes]]) -> tuple[bytes, bool]:
    """Losslessly externalize exact standalone wire_type=2 PNG/JPEG fields into ARH2REF! pointers."""
    return _extract_media_rec(buf, out_media, 0)


def _inline_media_rec(
    buf: bytes,
    media_lookup: dict[str, bytes],
    depth: int,
) -> tuple[bytes, bool]:
    if depth > MAX_DEPTH or len(buf) < ARH2_MEDIA_REF_LEN or ARH2_MEDIA_REF_PREFIX not in buf:
        return buf, False
    fields = parse_wire_fields(buf)
    if not fields:
        return buf, False
    changed = False
    new_fields: list[WireField] = []
    for f in fields:
        if f.wire_type != 2 or len(f.raw_value) < ARH2_MEDIA_REF_LEN:
            new_fields.append(f)
            continue
        if len(f.raw_value) == ARH2_MEDIA_REF_LEN and f.raw_value.startswith(ARH2_MEDIA_REF_PREFIX):
            sha_hex = f.raw_value[8:40].hex()
            media = media_lookup.get(sha_hex)
            if media is None:
                raise RehomeError("restore_failed", f"missing externalized media CAS blob {sha_hex}")
            new_fields.append(WireField(f.field_num, 2, media))
            changed = True
            continue
        if ARH2_MEDIA_REF_PREFIX in f.raw_value:
            sub_out, sub_changed = _inline_media_rec(f.raw_value, media_lookup, depth + 1)
            if sub_changed:
                new_fields.append(WireField(f.field_num, 2, sub_out))
                changed = True
                continue
        new_fields.append(f)
    if not changed:
        return buf, False
    encoded = encode_wire_fields(new_fields)
    reparsed = parse_wire_fields(encoded)
    if reparsed is None or len(reparsed) != len(fields):
        raise RehomeError("restore_failed", "protobuf media re-inlining failed verification")
    return encoded, True


def inline_proto_media(buf: bytes, media_lookup: dict[str, bytes]) -> tuple[bytes, bool]:
    """Re-inline ARH2REF! pointers back into valid Protobuf wire_type=2 media fields."""
    if not media_lookup or len(buf) < ARH2_MEDIA_REF_LEN or ARH2_MEDIA_REF_PREFIX not in buf:
        return buf, False
    return _inline_media_rec(buf, media_lookup, 0)


# ---------------------------------------------------------------------------
# agyhub_summaries_proto.pb parser & merger
# Structure verified from Antigravity:
#   message HubSummaries { map<string, ConversationSummary> summaries = 1; }
# Wire format: repeated field 1 (wire_type=2), each containing:
#   field 1 (string): conversation_id
#   field 2 (bytes):  raw_summary protobuf message
# ---------------------------------------------------------------------------


def parse_agyhub_summaries(buf: bytes) -> list[tuple[str, bytes]]:
    """Parse `agyhub_summaries_proto.pb` into ordered `(conversation_id, raw_summary_bytes)` entries."""
    if not buf:
        return []
    top_fields = parse_wire_fields(buf)
    if top_fields is None:
        raise RehomeError("package_invalid", "agyhub_summaries_proto.pb is not valid protobuf")
    entries: list[tuple[str, bytes]] = []
    for f in top_fields:
        if f.field_num != 1 or f.wire_type != 2:
            continue
        sub = parse_wire_fields(f.raw_value)
        if sub is None:
            raise RehomeError("package_invalid", "agyhub_summaries_proto.pb contains malformed map entry")
        cid: Optional[str] = None
        summary_bytes: bytes = b""
        for sf in sub:
            if sf.field_num == 1 and sf.wire_type == 2:
                cid = sf.raw_value.decode("utf-8")
            elif sf.field_num == 2 and sf.wire_type == 2:
                summary_bytes = sf.raw_value
        if cid is not None:
            entries.append((cid, summary_bytes))
    return entries


def encode_agyhub_entry(conversation_id: str, raw_summary: bytes) -> WireField:
    entry_fields = [
        WireField(1, 2, conversation_id.encode("utf-8")),
        WireField(2, 2, raw_summary),
    ]
    return WireField(1, 2, encode_wire_fields(entry_fields))


def merge_agyhub_summaries(
    existing_buf: bytes,
    imported_summaries: dict[str, bytes],
) -> bytes:
    """Merge `imported_summaries` (`cid -> rewritten_raw_summary`) into target `agyhub_summaries_proto.pb`.

    Preserves all untouched target fields and entry ordering byte-for-byte, replaces existing keys
    that appear in `imported_summaries`, and appends new keys deterministically.
    """
    preserved_fields: list[WireField] = []
    replaced_ids: set[str] = set()

    if existing_buf:
        top_fields = parse_wire_fields(existing_buf)
        if top_fields is None:
            raise RehomeError(
                "restore_failed",
                "target agyhub_summaries_proto.pb is corrupted and cannot be safely merged",
            )
        for f in top_fields:
            if f.field_num != 1 or f.wire_type != 2:
                preserved_fields.append(f)
                continue
            sub = parse_wire_fields(f.raw_value)
            cid: Optional[str] = None
            if sub:
                for sf in sub:
                    if sf.field_num == 1 and sf.wire_type == 2:
                        try:
                            cid = sf.raw_value.decode("utf-8")
                        except UnicodeDecodeError:
                            cid = None
                        break
            if cid is not None and cid in imported_summaries:
                if cid not in replaced_ids:
                    preserved_fields.append(encode_agyhub_entry(cid, imported_summaries[cid]))
                    replaced_ids.add(cid)
            else:
                preserved_fields.append(f)

    for cid in sorted(imported_summaries.keys()):
        if cid not in replaced_ids:
            preserved_fields.append(encode_agyhub_entry(cid, imported_summaries[cid]))

    result = encode_wire_fields(preserved_fields)
    # Verify final merged protobuf parses cleanly
    if result and parse_wire_fields(result) is None:
        raise RehomeError("restore_failed", "merged agyhub_summaries_proto.pb failed verification")
    return result
