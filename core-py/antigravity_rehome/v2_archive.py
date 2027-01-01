"""`.rehome` v2 (`ARH2`) binary archive container for Python CLI (100% compatible with Rust Desktop).

Binary layout:
- Header (16 bytes): b"ARH2REHM" + u32 LE version (2) + u32 LE flags (0)
- Data blocks: sequential raw (codec=0) or 32 MB Solid Zstd (codec=1, level 7, 64 MB LDM window) blocks
- Metadata index: Zstd-compressed UTF-8 JSON (`V2Index`: generation, manifest, blocks, entries)
- Footer (48 bytes): b"ARH2END!" + u64 LE meta_offset + u64 LE meta_len + u64 LE generation
                     + u64 LE prev_footer_end + 8-byte SHA-256 prefix of compressed metadata
- Merkle archive_hash = SHA-256(meta_compressed || footer_bytes)
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import struct
import uuid
import zipfile
import zlib
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional

from .exclusions import is_forbidden_archive_entry
from .models import FORMAT_NAME, PackageManifest, PackagePreview, RehomeError
from .paths import normalize_entry

try:
    from compression import zstd as _stdlib_zstd  # Python 3.14+ stdlib
except ImportError:
    _stdlib_zstd = None  # type: ignore[assignment]

V2_MAGIC = b"ARH2REHM"
V2_FOOTER_MAGIC = b"ARH2END!"
V2_HEADER_LEN = 16
V2_FOOTER_LEN = 48
V2_SCHEMA_VERSION = 2

CODEC_RAW = 0
CODEC_ZSTD = 1

MAX_V2_ENTRIES = 100_000
MAX_V2_INDEX_BYTES = 64 * 1024 * 1024
SOLID_BLOCK_TARGET_BYTES = 256 * 1024 * 1024
ZSTD_SOLID_LEVEL = 11
ZSTD_APNG_LEVEL = 14
ZSTD_MEDIA_LEVEL = 7
ZSTD_WINDOW_LOG = 27  # 128 MB window

APNG_MAGIC = b"APNG"
APNG_HEADER_LEN = 22
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

PRECOMPRESSED_EXTENSIONS = frozenset(
    {
        "webp", "gif", "avif", "heic",
        "mp4", "mov", "webm", "mkv", "avi", "m4v",
        "mp3", "aac", "ogg", "opus", "flac", "m4a",
        "gz", "tgz", "bz2", "xz", "7z", "zst", "rar",
        "woff2", "rehome",
    }
)


def is_apng_eligible(archive_path: str) -> bool:
    return (
        archive_path.startswith("antigravity/brain/")
        or archive_path.startswith("antigravity/metadata/media_cas/")
    ) and archive_path.lower().endswith(".png")


def encode_png_to_apng(raw_png: bytes) -> Optional[bytes]:
    if len(raw_png) < 64 or not raw_png.startswith(PNG_SIGNATURE):
        return None
    pos = 8
    first_idat: Optional[int] = None
    last_idat: Optional[int] = None
    seen_post = False
    width = height = bit_depth = color_type = interlace = 0
    idat_parts: list[bytes] = []
    n_tot = len(raw_png)
    while pos + 12 <= n_tot:
        ln = int.from_bytes(raw_png[pos : pos + 4], "big")
        ctype = raw_png[pos + 4 : pos + 8]
        nxt = pos + 12 + ln
        if nxt > n_tot:
            return None
        data = raw_png[pos + 8 : pos + 8 + ln]
        if ctype == b"IHDR":
            if ln != 13:
                return None
            width = int.from_bytes(data[0:4], "big")
            height = int.from_bytes(data[4:8], "big")
            bit_depth = data[8]
            color_type = data[9]
            interlace = data[12]
        elif ctype == b"IDAT":
            if seen_post:
                return None
            if first_idat is None:
                first_idat = pos
            idat_parts.append(data)
            last_idat = nxt
        elif first_idat is not None:
            seen_post = True
        pos = nxt
        if ctype == b"IEND":
            break
    if pos != n_tot or first_idat is None or last_idat is None or not idat_parts:
        return None
    pre_chunks = raw_png[:first_idat]
    post_chunks = raw_png[last_idat:]
    try:
        scanlines = zlib.decompress(b"".join(idat_parts))
    except Exception:
        return None
    if not scanlines:
        return None
    flags = 0
    transformed = scanlines
    if bit_depth == 8 and interlace == 0 and color_type in (2, 6):
        bpp = 3 if color_type == 2 else 4
        stride = 1 + width * bpp
        if width > 0 and height > 0 and len(scanlines) == height * stride:
            flags = 1
            n = width * height
            filters = bytearray(height)
            g_pl = bytearray(n)
            rg_pl = bytearray(n)
            bg_pl = bytearray(n)
            a_pl = bytearray(n) if bpp == 4 else None
            o = 0
            for y in range(height):
                rs = y * stride
                filters[y] = scanlines[rs]
                row = scanlines[rs + 1 : rs + stride]
                r_s = row[0::bpp]
                g_s = row[1::bpp]
                b_s = row[2::bpp]
                g_pl[o : o + width] = g_s
                rg_pl[o : o + width] = bytes((r - g) & 0xFF for r, g in zip(r_s, g_s))
                bg_pl[o : o + width] = bytes((b - g) & 0xFF for b, g in zip(b_s, g_s))
                if a_pl is not None:
                    a_pl[o : o + width] = row[3::bpp]
                o += width
            transformed = bytes(filters) + bytes(g_pl) + bytes(rg_pl) + bytes(bg_pl) + (
                bytes(a_pl) if a_pl is not None else b""
            )
    hdr = struct.pack("<4sBBIIII", APNG_MAGIC, flags, color_type, width, height, len(pre_chunks), len(post_chunks))
    return hdr + pre_chunks + post_chunks + transformed


def decode_apng_to_png(apng: bytes) -> bytes:
    if len(apng) < APNG_HEADER_LEN or apng[:4] != APNG_MAGIC:
        raise RehomeError("package_invalid", "corrupt APNG record header")
    _magic, flags, color_type, width, height, pre_len, post_len = struct.unpack(
        "<4sBBIIII", apng[:APNG_HEADER_LEN]
    )
    body_start = APNG_HEADER_LEN + pre_len + post_len
    if body_start > len(apng):
        raise RehomeError("package_invalid", "truncated APNG record")
    pre_chunks = apng[APNG_HEADER_LEN : APNG_HEADER_LEN + pre_len]
    post_chunks = apng[APNG_HEADER_LEN + pre_len : body_start]
    payload = apng[body_start:]
    if flags == 2:
        bpp = 3 if color_type == 2 else 4
        n = width * height
        if len(payload) != n * bpp:
            raise RehomeError("package_invalid", "APNG MED payload size mismatch")

        def _dec_med(res: bytes) -> bytearray:
            pl = bytearray(n)
            for y in range(height):
                ro = y * width
                po = (y - 1) * width
                for x in range(width):
                    a = pl[ro + x - 1] if x > 0 else 0
                    b = pl[po + x] if y > 0 else 0
                    c = pl[po + x - 1] if (y > 0 and x > 0) else 0
                    mn = a if a < b else b
                    mx = a if a > b else b
                    if c >= mx:
                        pr = mn
                    elif c <= mn:
                        pr = mx
                    else:
                        pr = (a + b - c) & 0xFF
                    pl[ro + x] = (res[ro + x] + pr) & 0xFF
            return pl

        g_pl = _dec_med(payload[0:n])
        rg_pl = _dec_med(payload[n : 2 * n])
        bg_pl = _dec_med(payload[2 * n : 3 * n])
        a_pl = _dec_med(payload[3 * n : 4 * n]) if bpp == 4 else bytearray()
        row_bytes = width * bpp
        stride = 1 + row_bytes
        raw = bytearray(height * stride)
        row_pix = bytearray(row_bytes)
        for y in range(height):
            base = y * width
            if bpp == 3:
                for x in range(width):
                    g = g_pl[base + x]
                    row_pix[x * 3] = (rg_pl[base + x] + g) & 0xFF
                    row_pix[x * 3 + 1] = g
                    row_pix[x * 3 + 2] = (bg_pl[base + x] + g) & 0xFF
            else:
                for x in range(width):
                    g = g_pl[base + x]
                    row_pix[x * 4] = (rg_pl[base + x] + g) & 0xFF
                    row_pix[x * 4 + 1] = g
                    row_pix[x * 4 + 2] = (bg_pl[base + x] + g) & 0xFF
                    row_pix[x * 4 + 3] = a_pl[base + x]
            dst_off = y * stride
            raw[dst_off] = 1  # Sub filter
            raw[dst_off + 1 : dst_off + 1 + bpp] = row_pix[:bpp]
            for i in range(bpp, row_bytes):
                raw[dst_off + 1 + i] = (row_pix[i] - row_pix[i - bpp]) & 0xFF
        scanlines = bytes(raw)
    elif flags == 1:
        bpp = 3 if color_type == 2 else 4
        n = width * height
        if len(payload) != height + n * bpp:
            raise RehomeError("package_invalid", "APNG planar payload size mismatch")
        filters = payload[:height]
        g_pl = payload[height : height + n]
        rg_pl = payload[height + n : height + 2 * n]
        bg_pl = payload[height + 2 * n : height + 3 * n]
        a_pl = payload[height + 3 * n : height + 4 * n] if bpp == 4 else b""
        stride = 1 + width * bpp
        raw = bytearray(height * stride)
        for y in range(height):
            rs = y * stride
            raw[rs] = filters[y]
            base = y * width
            if bpp == 3:
                for x in range(width):
                    g = g_pl[base + x]
                    p = rs + 1 + x * 3
                    raw[p] = (rg_pl[base + x] + g) & 0xFF
                    raw[p + 1] = g
                    raw[p + 2] = (bg_pl[base + x] + g) & 0xFF
            else:
                for x in range(width):
                    g = g_pl[base + x]
                    p = rs + 1 + x * 4
                    raw[p] = (rg_pl[base + x] + g) & 0xFF
                    raw[p + 1] = g
                    raw[p + 2] = (bg_pl[base + x] + g) & 0xFF
                    raw[p + 3] = a_pl[base + x]
        scanlines = bytes(raw)
    elif flags == 0:
        scanlines = payload
    else:
        raise RehomeError("package_invalid", f"unsupported APNG flags {flags}")
    idat_bytes = zlib.compress(scanlines, level=1)
    crc = zlib.crc32(b"IDAT" + idat_bytes) & 0xFFFFFFFF
    return pre_chunks + struct.pack(">I", len(idat_bytes)) + b"IDAT" + idat_bytes + struct.pack(">I", crc) + post_chunks


def _zstd_compress(raw: bytes, level: int = ZSTD_SOLID_LEVEL) -> bytes:
    if _stdlib_zstd is not None:
        opts = None
        if hasattr(_stdlib_zstd, "CompressionParameter"):
            cp = _stdlib_zstd.CompressionParameter
            opts = {
                cp.compression_level: level,
                cp.enable_long_distance_matching: 1,
                cp.window_log: ZSTD_WINDOW_LOG,
            }
            return _stdlib_zstd.compress(raw, options=opts)
        return _stdlib_zstd.compress(raw, level=level)
    try:
        import zstandard  # type: ignore[import-not-found]
    except ImportError as exc:
        raise RehomeError(
            "unsupported_schema",
            "Python 3.14+ (stdlib compression.zstd) or 'zstandard' package is required for .rehome v2 archives",
        ) from exc
    params = zstandard.ZstdCompressionParameters.from_level(
        level, window_log=ZSTD_WINDOW_LOG, enable_ldm=True
    )
    return zstandard.ZstdCompressor(compression_params=params).compress(raw)


def _zstd_decompress(compressed: bytes, max_bytes: int) -> bytes:
    if _stdlib_zstd is not None:
        out = _stdlib_zstd.decompress(compressed)
    else:
        try:
            import zstandard  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RehomeError(
                "unsupported_schema",
                "Python 3.14+ (stdlib compression.zstd) or 'zstandard' package is required for .rehome v2 archives",
            ) from exc
        out = zstandard.ZstdDecompressor().decompress(compressed, max_output_size=max_bytes + 1)
    if len(out) > max_bytes:
        raise RehomeError("package_invalid", "decompressed v2 block exceeds safety limit")
    return out


def is_precompressed_path(archive_path: str) -> bool:
    ext = Path(archive_path).suffix.lstrip(".").lower()
    return ext in PRECOMPRESSED_EXTENSIONS


def is_v2_archive(path: Path) -> bool:
    if not path.is_file():
        return False
    with path.open("rb") as f:
        return f.read(8) == V2_MAGIC


def _merkle_hash(meta_compressed: bytes, footer_bytes: bytes) -> str:
    h = hashlib.sha256()
    h.update(meta_compressed)
    h.update(footer_bytes)
    return h.hexdigest()


@dataclass
class V2BlockRecord:
    block_id: int
    offset: int
    stored_len: int
    raw_len: int
    codec: int
    stored_sha256: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "block_id": self.block_id,
            "offset": self.offset,
            "stored_len": self.stored_len,
            "raw_len": self.raw_len,
            "codec": self.codec,
            "stored_sha256": self.stored_sha256,
        }

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "V2BlockRecord":
        return cls(
            block_id=int(d["block_id"]),
            offset=int(d["offset"]),
            stored_len=int(d["stored_len"]),
            raw_len=int(d["raw_len"]),
            codec=int(d["codec"]),
            stored_sha256=str(d["stored_sha256"]),
        )


@dataclass
class V2EntryRecord:
    path: str
    sha256: str
    size: int
    block_id: int
    offset_in_block: int
    unpacked_png: bool = False
    orig_size: Optional[int] = None

    @property
    def disk_size(self) -> int:
        return self.orig_size if self.orig_size is not None else self.size

    def to_dict(self) -> dict[str, Any]:
        d: dict[str, Any] = {
            "path": self.path,
            "sha256": self.sha256,
            "size": self.size,
            "block_id": self.block_id,
            "offset_in_block": self.offset_in_block,
            "unpacked_png": self.unpacked_png,
        }
        if self.orig_size is not None:
            d["orig_size"] = self.orig_size
        return d

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "V2EntryRecord":
        return cls(
            path=str(d["path"]),
            sha256=str(d["sha256"]),
            size=int(d["size"]),
            block_id=int(d["block_id"]),
            offset_in_block=int(d["offset_in_block"]),
            unpacked_png=bool(d.get("unpacked_png", False)),
            orig_size=int(d["orig_size"]) if d.get("orig_size") is not None else None,
        )


@dataclass
class V2Index:
    generation: int
    manifest: PackageManifest
    blocks: list[V2BlockRecord]
    entries: list[V2EntryRecord]

    def to_dict(self) -> dict[str, Any]:
        return {
            "generation": self.generation,
            "manifest": self.manifest.to_dict(),
            "blocks": [b.to_dict() for b in self.blocks],
            "entries": [e.to_dict() for e in self.entries],
        }


@dataclass
class V2Footer:
    meta_offset: int
    meta_len: int
    generation: int
    prev_footer_end: int
    meta_sha256_prefix: bytes


@dataclass
class ParsedV2Metadata:
    index: V2Index
    footer: V2Footer
    archive_hash: str
    file_len: int


def _read_and_validate_footer(f: Any, file_len: int) -> tuple[V2Footer, bytes]:
    if file_len < V2_HEADER_LEN + V2_FOOTER_LEN:
        raise RehomeError("package_invalid", "v2 package file is too small")
    f.seek(file_len - V2_FOOTER_LEN)
    buf = f.read(V2_FOOTER_LEN)
    if len(buf) != V2_FOOTER_LEN:
        raise RehomeError("package_invalid", "truncated v2 footer")
    magic, meta_offset, meta_len, generation, prev_footer_end, prefix = struct.unpack(
        "<8sQQQQ8s", buf
    )
    if magic != V2_FOOTER_MAGIC:
        raise RehomeError("package_invalid", "invalid v2 package footer magic")
    if (
        meta_offset < V2_HEADER_LEN
        or meta_len == 0
        or meta_len > MAX_V2_INDEX_BYTES
        or meta_offset + meta_len != file_len - V2_FOOTER_LEN
    ):
        raise RehomeError("package_invalid", "v2 footer metadata range is out of bounds")
    return (
        V2Footer(
            meta_offset=meta_offset,
            meta_len=meta_len,
            generation=generation,
            prev_footer_end=prev_footer_end,
            meta_sha256_prefix=prefix,
        ),
        buf,
    )


def compute_v2_merkle_hash(path: Path) -> str:
    file_len = path.stat().st_size
    with path.open("rb") as f:
        footer, footer_bytes = _read_and_validate_footer(f, file_len)
        f.seek(footer.meta_offset)
        meta_compressed = f.read(footer.meta_len)
    if hashlib.sha256(meta_compressed).digest()[:8] != footer.meta_sha256_prefix:
        raise RehomeError("checksum_mismatch", "v2 package metadata footer checksum mismatch")
    return _merkle_hash(meta_compressed, footer_bytes)


def read_v2_metadata_fast(path: Path) -> ParsedV2Metadata:
    if not path.is_file() or path.is_symlink():
        raise RehomeError("package_invalid", f"package is not a regular file: {path}")
    file_len = path.stat().st_size
    with path.open("rb") as f:
        header = f.read(V2_HEADER_LEN)
        if len(header) != V2_HEADER_LEN:
            raise RehomeError("package_invalid", "truncated v2 package header")
        magic, fmt_ver, _flags = struct.unpack("<8sII", header)
        if magic != V2_MAGIC:
            raise RehomeError("package_invalid", "invalid v2 package magic")
        if fmt_ver != V2_SCHEMA_VERSION:
            raise RehomeError("unsupported_schema", f"unsupported v2 format version {fmt_ver}")
        footer, footer_bytes = _read_and_validate_footer(f, file_len)
        f.seek(footer.meta_offset)
        meta_compressed = f.read(footer.meta_len)

    if hashlib.sha256(meta_compressed).digest()[:8] != footer.meta_sha256_prefix:
        raise RehomeError("checksum_mismatch", "v2 package metadata footer checksum mismatch")
    archive_hash = _merkle_hash(meta_compressed, footer_bytes)

    meta_json = _zstd_decompress(meta_compressed, MAX_V2_INDEX_BYTES)
    try:
        raw = json.loads(meta_json.decode("utf-8"))
        manifest = PackageManifest.from_dict(raw["manifest"])
        blocks = [V2BlockRecord.from_dict(b) for b in raw["blocks"]]
        entries = [V2EntryRecord.from_dict(e) for e in raw["entries"]]
        index = V2Index(
            generation=int(raw["generation"]),
            manifest=manifest,
            blocks=blocks,
            entries=entries,
        )
    except Exception as exc:
        raise RehomeError("package_invalid", f"invalid v2 metadata index: {exc}") from exc

    if manifest.format != FORMAT_NAME:
        raise RehomeError("package_invalid", f"unsupported package format {manifest.format!r}")
    if manifest.schema_version != V2_SCHEMA_VERSION:
        raise RehomeError(
            "unsupported_schema", f"unsupported package schema_version {manifest.schema_version}"
        )
    if len(entries) > MAX_V2_ENTRIES:
        raise RehomeError("package_invalid", "v2 package exceeds maximum entry count")

    blocks_by_id = {b.block_id: b for b in blocks}
    seen: set[str] = set()
    for e in entries:
        norm = normalize_entry(e.path)
        if norm != e.path or norm in seen:
            raise RehomeError("package_invalid", f"duplicate or non-canonical v2 entry: {e.path}")
        seen.add(norm)
        blk = blocks_by_id.get(e.block_id)
        if blk is None:
            raise RehomeError("package_invalid", f"v2 entry {e.path} references unknown block {e.block_id}")
        if e.offset_in_block + e.size > blk.raw_len:
            raise RehomeError("package_invalid", f"v2 entry {e.path} exceeds block bounds")
        if blk.offset < V2_HEADER_LEN or blk.offset + blk.stored_len > footer.meta_offset:
            raise RehomeError("package_invalid", f"v2 block {blk.block_id} exceeds archive bounds")

    return ParsedV2Metadata(
        index=index,
        footer=footer,
        archive_hash=archive_hash,
        file_len=file_len,
    )


def read_and_decode_block(path: Path, block: V2BlockRecord, verify_stored_hash: bool = True) -> bytes:
    with path.open("rb") as f:
        f.seek(block.offset)
        stored = f.read(block.stored_len)
    if len(stored) != block.stored_len:
        raise RehomeError("checksum_mismatch", f"v2 block {block.block_id} truncated")
    if verify_stored_hash:
        actual = hashlib.sha256(stored).hexdigest()
        if actual.lower() != block.stored_sha256.lower():
            raise RehomeError("checksum_mismatch", f"v2 block {block.block_id} checksum mismatch")
    if block.codec == CODEC_RAW:
        raw = stored
    elif block.codec == CODEC_ZSTD:
        raw = _zstd_decompress(stored, block.raw_len + 1024)
    else:
        raise RehomeError("unsupported_schema", f"unsupported v2 block codec {block.codec}")
    if len(raw) != block.raw_len:
        raise RehomeError("checksum_mismatch", f"v2 block {block.block_id} raw length mismatch")
    return raw


def inspect_v2_package(path: Path, verify_payloads: bool = True) -> PackagePreview:
    parsed = read_v2_metadata_fast(path)
    entries_sorted = sorted(e.path for e in parsed.index.entries)
    forbidden_total = sum(1 for p in entries_sorted if is_forbidden_archive_entry(p))
    checksum_valid = True

    if verify_payloads:
        blocks_by_id = {b.block_id: b for b in parsed.index.blocks}
        entries_by_block: dict[int, list[V2EntryRecord]] = {}
        for e in parsed.index.entries:
            entries_by_block.setdefault(e.block_id, []).append(e)

        jobs = [
            (blocks_by_id[bid], blk_entries)
            for bid, blk_entries in entries_by_block.items()
            if bid in blocks_by_id
        ]
        jobs.sort(key=lambda pair: pair[0].offset)

        def _verify_one(job: tuple[V2BlockRecord, list[V2EntryRecord]]) -> bool:
            blk, blk_entries = job
            try:
                raw = read_and_decode_block(path, blk, verify_stored_hash=True)
            except RehomeError:
                return False
            for e in blk_entries:
                slice_bytes = raw[e.offset_in_block : e.offset_in_block + e.size]
                if hashlib.sha256(slice_bytes).hexdigest().lower() != e.sha256.lower():
                    return False
            return True

        workers = min(max(os.cpu_count() or 4, 1), max(len(jobs), 1))
        with ThreadPoolExecutor(max_workers=workers) as pool:
            for ok in pool.map(_verify_one, jobs):
                if not ok:
                    checksum_valid = False

    return PackagePreview(
        package_path=str(path.resolve()),
        archive_hash=parsed.archive_hash,
        manifest=parsed.index.manifest,
        checksum_valid=checksum_valid,
        entries=entries_sorted,
        forbidden_files_total=forbidden_total,
    )


@dataclass
class _PreparedBlock:
    block_id: int
    codec: int
    raw_len: int
    stored_bytes: bytes
    stored_sha256: str
    items: list[tuple[str, str, int, int]]  # (path, sha256, size, offset_in_block)


def _build_and_compress_blocks(
    blobs: list[tuple[str, str, bytes]],  # (archive_path, sha256, data)
    first_block_id: int,
    existing_cas: dict[str, tuple[int, int, int]],  # sha256 -> (block_id, offset_in_block, size)
) -> tuple[list[_PreparedBlock], list[V2EntryRecord], int, int]:
    cas_entries: list[V2EntryRecord] = []
    cas_reused = 0
    unique_blobs: dict[str, tuple[bytes, str, list[str]]] = {}

    for arc_path, digest, data in blobs:
        hit = existing_cas.get(digest)
        if hit is not None and hit[2] == len(data):
            cas_entries.append(
                V2EntryRecord(
                    path=arc_path,
                    sha256=digest,
                    size=hit[2],
                    block_id=hit[0],
                    offset_in_block=hit[1],
                )
            )
            cas_reused += 1
            continue
        if digest in unique_blobs:
            unique_blobs[digest][2].append(arc_path)
        else:
            unique_blobs[digest] = (data, arc_path, [arc_path])

    raw_items: list[tuple[str, bytes, list[str]]] = []
    comp_items: list[tuple[str, str, bytes, list[str]]] = []
    for digest, (data, rep_path, paths) in unique_blobs.items():
        if is_precompressed_path(rep_path):
            raw_items.append((digest, data, paths))
        else:
            ext = Path(rep_path).suffix.lstrip(".").lower()
            comp_items.append((f"{ext}\x00{rep_path}", digest, data, paths))

    raw_items.sort(key=lambda x: x[2][0])
    comp_items.sort(key=lambda x: x[0])

    next_id = first_block_id
    plans: list[tuple[str, int, Any]] = []

    cur_blobs: list[tuple[str, bytes, list[str]]] = []
    cur_len = 0
    for _, digest, data, paths in comp_items:
        if cur_blobs and cur_len + len(data) > SOLID_BLOCK_TARGET_BYTES:
            plans.append(("solid", next_id, cur_blobs))
            next_id += 1
            cur_blobs = []
            cur_len = 0
        cur_blobs.append((digest, data, paths))
        cur_len += len(data)
    if cur_blobs:
        plans.append(("solid", next_id, cur_blobs))
        next_id += 1

    for digest, data, paths in raw_items:
        plans.append(("raw", next_id, (digest, data, paths)))
        next_id += 1

    def _encode(plan: tuple[str, int, Any]) -> _PreparedBlock:
        kind, bid, payload = plan
        if kind == "raw":
            digest, data, paths = payload
            items = [(p, digest, len(data), 0) for p in paths]
            return _PreparedBlock(
                block_id=bid,
                codec=CODEC_RAW,
                raw_len=len(data),
                stored_bytes=data,
                stored_sha256=digest,
                items=items,
            )
        buf = bytearray()
        items_out: list[tuple[str, str, int, int]] = []
        for digest, data, paths in payload:
            off = len(buf)
            buf.extend(data)
            for p in paths:
                items_out.append((p, digest, len(data), off))
        raw_bytes = bytes(buf)
        comp = _zstd_compress(raw_bytes, ZSTD_SOLID_LEVEL)
        if len(comp) < len(raw_bytes):
            codec, stored = CODEC_ZSTD, comp
        else:
            codec, stored = CODEC_RAW, raw_bytes
        return _PreparedBlock(
            block_id=bid,
            codec=codec,
            raw_len=len(raw_bytes),
            stored_bytes=stored,
            stored_sha256=hashlib.sha256(stored).hexdigest(),
            items=items_out,
        )

    workers = min(max(os.cpu_count() or 4, 1), max(len(plans), 1))
    with ThreadPoolExecutor(max_workers=workers) as pool:
        prepared = list(pool.map(_encode, plans))
    prepared.sort(key=lambda b: b.block_id)
    updated_count = sum(len(b.items) for b in prepared)
    return prepared, cas_entries, cas_reused, updated_count


def _write_index_and_footer(
    f: Any, index: V2Index, meta_offset: int, prev_footer_end: int
) -> str:
    json_bytes = json.dumps(index.to_dict(), ensure_ascii=False, separators=(",", ":")).encode(
        "utf-8"
    )
    if len(json_bytes) > MAX_V2_INDEX_BYTES:
        raise RehomeError("package_invalid", "v2 metadata index exceeds safety limit")
    meta_compressed = _zstd_compress(json_bytes, 6)
    meta_digest = hashlib.sha256(meta_compressed).digest()
    footer = struct.pack(
        "<8sQQQQ8s",
        V2_FOOTER_MAGIC,
        meta_offset,
        len(meta_compressed),
        index.generation,
        prev_footer_end,
        meta_digest[:8],
    )
    f.write(meta_compressed)
    f.write(footer)
    return _merkle_hash(meta_compressed, footer)


def write_v2_new_archive(
    output_path: Path,
    manifest: PackageManifest,
    blobs: list[tuple[str, str, bytes]],
) -> tuple[int, str, int, int]:
    prepared, _, cas_reused, updated = _build_and_compress_blocks(blobs, 0, {})
    output_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = output_path.with_name(f".{output_path.name}.{uuid.uuid4().hex[:8]}.tmp")
    try:
        with tmp_path.open("wb", buffering=1024 * 1024) as f:
            f.write(struct.pack("<8sII", V2_MAGIC, V2_SCHEMA_VERSION, 0))
            cursor = V2_HEADER_LEN
            blocks: list[V2BlockRecord] = []
            entries: list[V2EntryRecord] = []
            for pb in prepared:
                f.write(pb.stored_bytes)
                blocks.append(
                    V2BlockRecord(
                        block_id=pb.block_id,
                        offset=cursor,
                        stored_len=len(pb.stored_bytes),
                        raw_len=pb.raw_len,
                        codec=pb.codec,
                        stored_sha256=pb.stored_sha256,
                    )
                )
                for path_s, sha, sz, off in pb.items:
                    entries.append(V2EntryRecord(path_s, sha, sz, pb.block_id, off))
                cursor += len(pb.stored_bytes)
            entries.sort(key=lambda e: e.path)
            index = V2Index(generation=1, manifest=manifest, blocks=blocks, entries=entries)
            archive_hash = _write_index_and_footer(f, index, cursor, 0)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, output_path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
    return output_path.stat().st_size, archive_hash, cas_reused, updated


def append_or_compact_v2_overlay(
    base_path: Path,
    output_path: Path,
    base_meta: ParsedV2Metadata,
    manifest: PackageManifest,
    reused_entries: list[V2EntryRecord],
    new_blobs: list[tuple[str, str, bytes]],
) -> tuple[int, str, int, int]:
    same_file = base_path.resolve() == output_path.resolve()
    existing_cas = {
        e.sha256: (e.block_id, e.offset_in_block, e.size) for e in base_meta.index.entries
    }
    next_block_id = max((b.block_id for b in base_meta.index.blocks), default=-1) + 1
    prepared, cas_entries, cas_reused, updated = _build_and_compress_blocks(
        new_blobs, next_block_id, existing_cas
    )

    all_entries = list(reused_entries) + cas_entries
    total_reused = len(reused_entries) + cas_reused
    for pb in prepared:
        for path_s, sha, sz, off in pb.items:
            all_entries.append(V2EntryRecord(path_s, sha, sz, pb.block_id, off))
    all_entries.sort(key=lambda e: e.path)

    referenced = {e.block_id for e in all_entries}
    live_old_blocks = [b for b in base_meta.index.blocks if b.block_id in referenced]
    live_old_bytes = sum(b.stored_len for b in live_old_blocks)
    dead_bytes = max(0, base_meta.file_len - live_old_bytes)

    should_append = same_file and not (
        dead_bytes > 48 * 1024 * 1024 and dead_bytes * 5 > base_meta.file_len * 2
    )

    if should_append:
        orig_len = output_path.stat().st_size
        if orig_len != base_meta.file_len:
            raise RehomeError("package_invalid", "base v2 package changed concurrently before append")
        if compute_v2_merkle_hash(output_path).lower() != base_meta.archive_hash.lower():
            raise RehomeError("package_invalid", "base v2 package footer changed concurrently")
        with output_path.open("r+b", buffering=1024 * 1024) as f:
            try:
                f.seek(orig_len)
                cursor = orig_len
                final_blocks = list(live_old_blocks)
                for pb in prepared:
                    f.write(pb.stored_bytes)
                    final_blocks.append(
                        V2BlockRecord(
                            block_id=pb.block_id,
                            offset=cursor,
                            stored_len=len(pb.stored_bytes),
                            raw_len=pb.raw_len,
                            codec=pb.codec,
                            stored_sha256=pb.stored_sha256,
                        )
                    )
                    cursor += len(pb.stored_bytes)
                index = V2Index(
                    generation=base_meta.index.generation + 1,
                    manifest=manifest,
                    blocks=final_blocks,
                    entries=all_entries,
                )
                archive_hash = _write_index_and_footer(f, index, cursor, orig_len)
                f.flush()
                os.fsync(f.fileno())
            except Exception:
                f.truncate(orig_len)
                f.flush()
                os.fsync(f.fileno())
                raise
        return output_path.stat().st_size, archive_hash, total_reused, updated

    # Compacted write into a new file
    output_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = output_path.with_name(f".{output_path.name}.{uuid.uuid4().hex[:8]}.tmp")
    try:
        with base_path.open("rb") as src_f, tmp_path.open("wb", buffering=1024 * 1024) as f:
            f.write(struct.pack("<8sII", V2_MAGIC, V2_SCHEMA_VERSION, 0))
            cursor = V2_HEADER_LEN
            final_blocks = []
            for blk in live_old_blocks:
                src_f.seek(blk.offset)
                rem = blk.stored_len
                while rem > 0:
                    chunk = src_f.read(min(rem, 256 * 1024))
                    if not chunk:
                        raise RehomeError("package_invalid", "unexpected EOF copying live v2 block")
                    f.write(chunk)
                    rem -= len(chunk)
                final_blocks.append(
                    V2BlockRecord(
                        block_id=blk.block_id,
                        offset=cursor,
                        stored_len=blk.stored_len,
                        raw_len=blk.raw_len,
                        codec=blk.codec,
                        stored_sha256=blk.stored_sha256,
                    )
                )
                cursor += blk.stored_len
            for pb in prepared:
                f.write(pb.stored_bytes)
                final_blocks.append(
                    V2BlockRecord(
                        block_id=pb.block_id,
                        offset=cursor,
                        stored_len=len(pb.stored_bytes),
                        raw_len=pb.raw_len,
                        codec=pb.codec,
                        stored_sha256=pb.stored_sha256,
                    )
                )
                cursor += len(pb.stored_bytes)
            index = V2Index(
                generation=base_meta.index.generation + 1,
                manifest=manifest,
                blocks=final_blocks,
                entries=all_entries,
            )
            archive_hash = _write_index_and_footer(f, index, cursor, 0)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, output_path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
    return output_path.stat().st_size, archive_hash, total_reused, updated


class UnifiedPackageReader:
    """Block-cached unified reader supporting both `.rehome` v2 (`ARH2`) and legacy v1 (`ZIP`)."""

    def __init__(self, package_path: str | Path):
        self.path = Path(package_path)
        self.is_v2 = is_v2_archive(self.path)
        self._zf: Optional[zipfile.ZipFile] = None
        self._v2_meta: Optional[ParsedV2Metadata] = None
        self._blocks_by_id: dict[int, V2BlockRecord] = {}
        self._entries_by_path: dict[str, V2EntryRecord] = {}
        self._cached_block: Optional[tuple[int, bytes]] = None
        self._zip_names: set[str] = set()

    def __enter__(self) -> "UnifiedPackageReader":
        if self.is_v2:
            self._v2_meta = read_v2_metadata_fast(self.path)
            self._blocks_by_id = {b.block_id: b for b in self._v2_meta.index.blocks}
            self._entries_by_path = {e.path: e for e in self._v2_meta.index.entries}
        else:
            self._zf = zipfile.ZipFile(self.path, "r")
            self._zip_names = set(self._zf.namelist())
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._zf is not None:
            self._zf.close()
            self._zf = None
        self._cached_block = None

    def has(self, archive_path: str) -> bool:
        if self.is_v2:
            return archive_path in self._entries_by_path
        return archive_path in self._zip_names

    def entry_metadata_map(self) -> dict[str, tuple[str, int]]:
        if self.is_v2:
            return {p: (e.sha256.lower(), e.size) for p, e in self._entries_by_path.items()}
        assert self._zf is not None
        out: dict[str, tuple[str, int]] = {}
        raw = self._zf.read("checksums.sha256").decode("utf-8")
        for line in raw.splitlines():
            if "  " not in line:
                continue
            digest, entry = line.split("  ", 1)
            info = self._zf.getinfo(entry)
            out[entry] = (digest.lower(), info.file_size)
        return out

    def read(self, archive_path: str) -> bytes:
        if not self.is_v2:
            assert self._zf is not None
            return self._zf.read(archive_path)
        entry = self._entries_by_path.get(archive_path)
        if entry is None:
            raise RehomeError("package_invalid", f"missing v2 archive entry: {archive_path}")
        if self._cached_block is None or self._cached_block[0] != entry.block_id:
            blk = self._blocks_by_id[entry.block_id]
            raw = read_and_decode_block(self.path, blk, verify_stored_hash=False)
            self._cached_block = (entry.block_id, raw)
        raw = self._cached_block[1]
        data = raw[entry.offset_in_block : entry.offset_in_block + entry.size]
        return decode_apng_to_png(data) if entry.unpacked_png else data

    def load_media_cas(self) -> dict[str, bytes]:
        if not self.is_v2:
            return {}
        prefix = "antigravity/metadata/media_cas/"
        out: dict[str, bytes] = {}
        for p in sorted(self._entries_by_path.keys()):
            if p.startswith(prefix):
                key = Path(p).stem.lower()
                out[key] = self.read(p)
        return out
