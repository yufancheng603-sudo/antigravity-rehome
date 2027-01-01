"""Packaging (.rehome v2 ARH2 export + append-only overlay) and dual-format v1/v2 inspection."""

from __future__ import annotations

import base64
import datetime as dt
import hashlib
import json
import os
import shutil
import sqlite3
import tempfile
import uuid
import zipfile
from pathlib import Path
from typing import Optional

from .discovery import discover_antigravity
from .exclusions import (
    EXCLUSION_RULES,
    is_forbidden_archive_entry,
    is_forbidden_brain_path,
    is_forbidden_plugin_path,
    is_forbidden_project_path,
)
from .models import (
    FORMAT_NAME,
    SCHEMA_VERSION,
    V2_SCHEMA_VERSION,
    ContentCounts,
    ConversationEntry,
    CreatePackageReport,
    CreatePackageRequest,
    ExclusionSummary,
    PackageManifest,
    PackagePreview,
    ProjectEntry,
    RehomeError,
)
from .paths import normalize_entry
from .protobuf_wire import extract_proto_media
from .v2_archive import (
    ParsedV2Metadata,
    V2EntryRecord,
    append_or_compact_v2_overlay,
    inspect_v2_package,
    is_v2_archive,
    read_v2_metadata_fast,
    write_v2_new_archive,
)

MAX_ARCHIVE_ENTRIES = 100_000
MAX_CONTROL_FILE_BYTES = 4 * 1024 * 1024
MAX_CHECKSUM_FILE_BYTES = 64 * 1024 * 1024
BUF_SIZE = 256 * 1024


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(BUF_SIZE):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sqlite_online_snapshot(src_db: Path, dst_db: Path) -> dict[str, tuple[str, bytes]]:
    """Safely snapshot a live WAL-mode SQLite DB into a compact standalone DELETE-mode file,
    losslessly externalizing embedded Protobuf wire_type=2 PNG/JPEG/PDF blobs into media_cas."""
    dst_db.parent.mkdir(parents=True, exist_ok=True)
    media_out: dict[str, tuple[str, bytes]] = {}
    extracted_any = False
    src = sqlite3.connect(f"file:{src_db}?mode=ro", uri=True)
    try:
        dst = sqlite3.connect(str(dst_db))
        try:
            dst.execute("PRAGMA synchronous = OFF")
            dst.execute("PRAGMA journal_mode = MEMORY")
            src.backup(dst)
            dst.commit()
            step_updates: list[tuple[int, dict[str, bytes]]] = []
            try:
                rows = dst.execute(
                    "SELECT idx, metadata, render_info, step_payload FROM steps "
                    "WHERE length(coalesce(metadata,X'')) >= 4096 "
                    "OR length(coalesce(render_info,X'')) >= 4096 "
                    "OR length(coalesce(step_payload,X'')) >= 4096 ORDER BY idx"
                ).fetchall()
                for row in rows:
                    idx = row[0]
                    col_ch: dict[str, bytes] = {}
                    for cname, val in zip(("metadata", "render_info", "step_payload"), row[1:]):
                        if isinstance(val, (bytes, bytearray)) and len(val) >= 4096:
                            new_b, ch = extract_proto_media(bytes(val), media_out)
                            if ch:
                                col_ch[cname] = new_b
                    if col_ch:
                        step_updates.append((idx, col_ch))
            except sqlite3.OperationalError:
                pass

            aux_updates: list[tuple[str, list[tuple[bytes, int]]]] = []
            for tbl in ("gen_metadata", "executor_metadata"):
                try:
                    t_upd: list[tuple[bytes, int]] = []
                    for idx, val in dst.execute(
                        f"SELECT idx, data FROM {tbl} WHERE data IS NOT NULL AND length(data) >= 4096 ORDER BY idx"
                    ).fetchall():
                        new_b, ch = extract_proto_media(bytes(val), media_out)
                        if ch:
                            t_upd.append((new_b, idx))
                    if t_upd:
                        aux_updates.append((tbl, t_upd))
                except sqlite3.OperationalError:
                    pass

            if step_updates or aux_updates:
                extracted_any = True
                for idx, col_ch in step_updates:
                    for cname, blob in col_ch.items():
                        dst.execute(f"UPDATE steps SET {cname} = ? WHERE idx = ?", (blob, idx))
                for tbl, t_upd in aux_updates:
                    if tbl == "gen_metadata":
                        dst.executemany(
                            "UPDATE gen_metadata SET data = ?, size = ? WHERE idx = ?",
                            [(b, len(b), i) for b, i in t_upd],
                        )
                    else:
                        dst.executemany(f"UPDATE {tbl} SET data = ? WHERE idx = ?", t_upd)
                dst.commit()

            freelist = dst.execute("PRAGMA freelist_count").fetchone()
            if extracted_any or (freelist and int(freelist[0]) > 8):
                dst.execute("VACUUM")
            dst.execute("PRAGMA journal_mode = DELETE")
            dst.commit()
        finally:
            dst.close()
    finally:
        src.close()
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{dst_db}{suffix}")
        if sidecar.exists():
            sidecar.unlink(missing_ok=True)
    return media_out


def _export_summaries_metadata(
    summaries_db_path: Path,
    selected_cids: set[str],
    extra_blobs: list[tuple[str, str, bytes]],
) -> tuple[list[dict], list[dict], list[dict]]:
    """Extract selected rows from conversation_summaries, conversations_fts, and conversation_parents."""
    conn = sqlite3.connect(f"file:{summaries_db_path}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    try:
        cur = conn.cursor()
        summaries_out: list[dict] = []
        fts_out: list[dict] = []
        parents_out: list[dict] = []

        if not selected_cids:
            return summaries_out, fts_out, parents_out

        placeholders = ",".join("?" for _ in selected_cids)
        cid_list = sorted(selected_cids)

        cur.execute(
            f"SELECT * FROM conversation_summaries WHERE conversation_id IN ({placeholders})",
            cid_list,
        )
        for row in cur.fetchall():
            d = dict(row)
            cid = str(d["conversation_id"])
            raw = d.pop("raw_summary", None)
            if isinstance(raw, (bytes, bytearray)) and raw:
                raw_bytes = bytes(raw)
                blob_archive = f"antigravity/metadata/raw_summaries/{cid}.pb"
                extra_blobs.append((blob_archive, sha256_bytes(raw_bytes), raw_bytes))
                d["raw_summary_archive_path"] = blob_archive
            else:
                d["raw_summary_archive_path"] = None
            summaries_out.append(d)

        try:
            cur.execute(
                f"""
                SELECT conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                       last_modified_time, step_count, last_step_created_at, archived,
                       user_step_byte_offsets, agent_step_byte_offsets,
                       title, workspace, project, user_body, agent_body
                FROM conversations_fts
                WHERE conversation_id IN ({placeholders})
                """,
                cid_list,
            )
            for row in cur.fetchall():
                d = dict(row)
                for k, v in list(d.items()):
                    if isinstance(v, (bytes, bytearray)):
                        d[k] = {"__bytes_b64__": base64.b64encode(bytes(v)).decode("ascii")}
                fts_out.append(d)
        except sqlite3.OperationalError:
            pass

        try:
            cur.execute(
                f"""
                SELECT conversation_id, parent_id
                FROM conversation_parents
                WHERE conversation_id IN ({placeholders}) OR parent_id IN ({placeholders})
                """,
                cid_list + cid_list,
            )
            for row in cur.fetchall():
                if row["conversation_id"] in selected_cids and row["parent_id"] in selected_cids:
                    parents_out.append(
                        {"conversation_id": str(row["conversation_id"]), "parent_id": str(row["parent_id"])}
                    )
        except sqlite3.OperationalError:
            pass

        return summaries_out, fts_out, parents_out
    finally:
        conn.close()


def _parse_iso_utc(value: str) -> Optional[dt.datetime]:
    try:
        parsed = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
        return parsed.astimezone(dt.timezone.utc)
    except Exception:
        return None


def create_package(request: CreatePackageRequest) -> CreatePackageReport:
    out_path = Path(request.output_path)
    if out_path.exists() and not request.replace_existing:
        raise RehomeError("package_invalid", f"output package already exists: {out_path}")
    if out_path.suffix.lower() != ".rehome":
        raise RehomeError("package_invalid", "output package path must end with .rehome")

    inventory = discover_antigravity(request.gemini_home)
    agy_dir = Path(inventory.antigravity_dir)
    cfg_dir = Path(inventory.config_dir)

    base_v2: Optional[ParsedV2Metadata] = None
    base_entries_by_path: dict[str, V2EntryRecord] = {}
    base_convs_by_id: dict[str, ConversationEntry] = {}
    base_created_utc: Optional[dt.datetime] = None
    parent_package_id: Optional[str] = None
    base_path_obj: Optional[Path] = None

    if request.base_package_path:
        base_path_obj = Path(request.base_package_path)
        if not base_path_obj.is_file():
            raise RehomeError("package_invalid", f"base package not found: {base_path_obj}")
        if is_v2_archive(base_path_obj):
            base_v2 = read_v2_metadata_fast(base_path_obj)
            if base_v2.index.manifest.source_os != inventory.source_os:
                raise RehomeError(
                    "package_invalid",
                    "existing package was created on a different operating system and cannot be incrementally updated here",
                )
            parent_package_id = base_v2.index.manifest.package_id
            base_created_utc = _parse_iso_utc(base_v2.index.manifest.created_at)
            base_entries_by_path = {e.path: e for e in base_v2.index.entries}
            base_convs_by_id = {c.task_id: c for c in base_v2.index.manifest.conversations}
        else:
            # Legacy v1 ZIP base: read manifest parent ID and seamlessly upgrade to v2!
            prev_v1 = inspect_package_metadata_fast(str(base_path_obj))
            if prev_v1.manifest.source_os != inventory.source_os:
                raise RehomeError(
                    "package_invalid",
                    "existing package was created on a different operating system",
                )
            parent_package_id = prev_v1.manifest.package_id

    project_by_id = {p.project_id: p for p in inventory.projects}
    conv_by_id = {c.task_id: c for c in inventory.conversations}
    skill_by_id = {s.content_id: s for s in inventory.skills}
    plugin_by_id = {p.content_id: p for p in inventory.plugins}
    image_by_id = {img.content_id: img for img in inventory.generated_images}

    selected_project_ids: list[str] = []
    for pid in request.project_ids:
        if pid not in project_by_id:
            raise RehomeError("project_conflict", f"unknown project ID: {pid}")
        proj = project_by_id[pid]
        if proj.is_sidecar_only:
            raise RehomeError("project_conflict", f"sidecar-only project has no local files: {proj.name}")
        if not proj.source_available:
            raise RehomeError(
                "project_conflict",
                f"project folder does not exist on disk ({proj.source_path}); select its conversations instead",
            )
        if pid not in selected_project_ids:
            selected_project_ids.append(pid)

    selected_conv_ids: set[str] = set()
    queue = list(request.conversation_ids)
    while queue:
        cid = queue.pop(0)
        if cid not in conv_by_id:
            raise RehomeError("package_invalid", f"unknown conversation ID: {cid}")
        if cid in selected_conv_ids:
            continue
        selected_conv_ids.add(cid)
        entry = conv_by_id[cid]
        if entry.classification and entry.classification.child_task_ids:
            for child_id in entry.classification.child_task_ids:
                if child_id in conv_by_id and child_id not in selected_conv_ids:
                    queue.append(child_id)

    out_resolved_parent = out_path.parent.resolve()
    for pid in selected_project_ids:
        proj_root = Path(project_by_id[pid].source_path).resolve()
        if out_resolved_parent == proj_root or proj_root in out_resolved_parent.parents:
            raise RehomeError(
                "package_invalid",
                f"save .rehome package outside selected project directory: {proj_root}",
            )

    counts = ContentCounts()
    excluded_files = 0
    excluded_bytes = 0
    seen_arc_paths: set[str] = set()
    reused_entries: list[V2EntryRecord] = []
    new_blobs: list[tuple[str, str, bytes]] = []

    def _add_local_file(archive_path: str, source_file: Path) -> int:
        norm = normalize_entry(archive_path)
        st = source_file.stat()
        sz = st.st_size
        if norm in seen_arc_paths:
            return sz
        seen_arc_paths.add(norm)
        old_entry = base_entries_by_path.get(norm)
        if old_entry is not None and old_entry.disk_size == sz:
            if base_created_utc is not None:
                mt = dt.datetime.fromtimestamp(st.st_mtime, tz=dt.timezone.utc)
                if mt < base_created_utc - dt.timedelta(seconds=5):
                    reused_entries.append(old_entry)
                    return sz
            data = source_file.read_bytes()
            digest = sha256_bytes(data)
            if digest.lower() == old_entry.sha256.lower():
                reused_entries.append(old_entry)
            else:
                new_blobs.append((norm, digest, data))
            return sz
        data = source_file.read_bytes()
        new_blobs.append((norm, sha256_bytes(data), data))
        return sz

    def _can_reuse_conv_db(conv: ConversationEntry, src_db: Path) -> bool:
        old_conv = base_convs_by_id.get(conv.task_id)
        if old_conv is None or conv.archive_path not in base_entries_by_path:
            return False
        if old_conv.updated_at != conv.updated_at or old_conv.step_count != conv.step_count:
            return False
        if base_created_utc is None:
            return False
        cutoff = base_created_utc - dt.timedelta(seconds=5)
        try:
            mt = dt.datetime.fromtimestamp(src_db.stat().st_mtime, tz=dt.timezone.utc)
            if mt >= cutoff:
                return False
            wal = Path(f"{src_db}-wal")
            if wal.exists():
                wmt = dt.datetime.fromtimestamp(wal.stat().st_mtime, tz=dt.timezone.utc)
                if wmt >= cutoff:
                    return False
        except OSError:
            return False
        return True

    def _add_bytes(archive_path: str, data: bytes) -> str:
        norm = normalize_entry(archive_path)
        digest = sha256_bytes(data)
        if norm in seen_arc_paths:
            return digest
        seen_arc_paths.add(norm)
        old_entry = base_entries_by_path.get(norm)
        if old_entry is not None and old_entry.size == len(data) and old_entry.sha256.lower() == digest:
            reused_entries.append(old_entry)
        else:
            new_blobs.append((norm, digest, data))
        return digest

    # 1. Projects
    packaged_projects: list[ProjectEntry] = []
    packaged_project_configs: set[str] = set()
    for pid in selected_project_ids:
        proj = project_by_id[pid]
        src_root = Path(proj.source_path)
        p_files = 0
        p_bytes = 0

        for dp, dirnames, filenames in os.walk(src_root):
            rel_dir = os.path.relpath(dp, src_root)
            kept_dirs: list[str] = []
            for d in sorted(dirnames):
                full = Path(dp) / d
                rel = d if rel_dir == "." else f"{rel_dir}/{d}"
                if full.is_symlink() or is_forbidden_project_path(rel):
                    excluded_files += 1
                    continue
                kept_dirs.append(d)
            dirnames[:] = kept_dirs

            for fn in sorted(filenames):
                full = Path(dp) / fn
                rel = fn if rel_dir == "." else f"{rel_dir}/{fn}"
                if full.is_symlink() or is_forbidden_project_path(rel):
                    excluded_files += 1
                    try:
                        if not full.is_symlink():
                            excluded_bytes += full.stat().st_size
                    except OSError:
                        pass
                    continue
                arc = f"projects/{pid}/files/{rel.replace(os.sep, '/')}"
                sz = _add_local_file(arc, full)
                p_files += 1
                p_bytes += sz

        if proj.config_archive_path:
            cfg_file = cfg_dir / "projects" / Path(proj.config_archive_path).name
            if cfg_file.is_file() and not cfg_file.is_symlink():
                _add_local_file(proj.config_archive_path, cfg_file)
                packaged_project_configs.add(pid)

        packaged_projects.append(
            ProjectEntry(
                project_id=proj.project_id,
                name=proj.name,
                source_path=proj.source_path,
                source_available=True,
                archive_path=f"projects/{pid}/files",
                file_count=p_files,
                content_bytes=p_bytes,
                config_archive_path=proj.config_archive_path,
                folder_uri=proj.folder_uri,
                is_workspace_only=proj.is_workspace_only,
                is_sidecar_only=False,
            )
        )
        counts.projects += 1
        counts.project_files += p_files

    # 2. Conversations (reuse unchanged or snapshot modified/new)
    packaged_convs: list[ConversationEntry] = []
    reused_any_conv = False
    with tempfile.TemporaryDirectory(prefix="agy-rehome-snap-") as snap_tmp:
        snap_root = Path(snap_tmp)
        for cid in sorted(selected_conv_ids):
            conv = conv_by_id[cid]
            src_db = agy_dir / "conversations" / f"{cid}.db"
            if base_v2 is not None and _can_reuse_conv_db(conv, src_db):
                old_entry = base_entries_by_path[conv.archive_path]
                seen_arc_paths.add(old_entry.path)
                reused_entries.append(old_entry)
                digest = old_entry.sha256
                reused_any_conv = True
            else:
                staged_db = snap_root / f"{cid}.db"
                media_map = sqlite_online_snapshot(src_db, staged_db)
                data = staged_db.read_bytes()
                staged_db.unlink(missing_ok=True)
                digest = _add_bytes(conv.archive_path, data)
                for sha_hex, (ext, m_bytes) in media_map.items():
                    _add_bytes(f"antigravity/metadata/media_cas/{sha_hex}.{ext}", m_bytes)

            if conv.project_id and conv.project_id not in packaged_project_configs:
                proj = project_by_id.get(conv.project_id)
                if proj and proj.config_archive_path:
                    cfg_file = cfg_dir / "projects" / Path(proj.config_archive_path).name
                    if cfg_file.is_file() and not cfg_file.is_symlink():
                        _add_local_file(proj.config_archive_path, cfg_file)
                        packaged_project_configs.add(conv.project_id)

            for sub_rel in [
                f"annotations/{cid}.pbtxt",
                f"chapter_titles/{cid}.pb",
                f"voice_chats/{cid}.json",
                f"voice_chats/{cid}.meta",
            ]:
                companion = agy_dir / sub_rel
                if companion.is_file() and not companion.is_symlink():
                    _add_local_file(f"antigravity/{sub_rel}", companion)

            brain_conv_dir = agy_dir / "brain" / cid
            if brain_conv_dir.is_dir() and not brain_conv_dir.is_symlink():
                for dp, dirnames, filenames in os.walk(brain_conv_dir):
                    rel_dir = os.path.relpath(dp, brain_conv_dir)
                    kept_dirs = []
                    for d in sorted(dirnames):
                        full = Path(dp) / d
                        rel = d if rel_dir == "." else f"{rel_dir}/{d}"
                        if full.is_symlink() or is_forbidden_brain_path(rel, include_logs=request.include_brain_logs):
                            excluded_files += 1
                            continue
                        kept_dirs.append(d)
                    dirnames[:] = kept_dirs
                    for fn in sorted(filenames):
                        full = Path(dp) / fn
                        rel = fn if rel_dir == "." else f"{rel_dir}/{fn}"
                        if full.is_symlink() or is_forbidden_brain_path(rel, include_logs=request.include_brain_logs):
                            excluded_files += 1
                            continue
                        _add_local_file(f"antigravity/brain/{cid}/{rel.replace(os.sep, '/')}", full)

            packaged_convs.append(
                ConversationEntry(
                    task_id=conv.task_id,
                    project_id=conv.project_id,
                    title=conv.title,
                    updated_at=conv.updated_at,
                    content_hash=digest,
                    archive_path=conv.archive_path,
                    workspace_uris=list(conv.workspace_uris),
                    step_count=conv.step_count,
                    has_brain=conv.has_brain,
                    classification=conv.classification,
                )
            )
            counts.conversations += 1
            counts.sqlite_threads += 1

    if reused_any_conv and base_v2 is not None:
        for entry in base_v2.index.entries:
            if entry.path.startswith("antigravity/metadata/media_cas/") and entry.path not in seen_arc_paths:
                seen_arc_paths.add(entry.path)
                reused_entries.append(entry)

    # 3. Summaries metadata
    if inventory.summaries_db_path and selected_conv_ids:
        raw_summary_blobs: list[tuple[str, str, bytes]] = []
        summaries_rows, fts_rows, parent_rows = _export_summaries_metadata(
            Path(inventory.summaries_db_path),
            selected_conv_ids,
            raw_summary_blobs,
        )
        for arc, _, data in raw_summary_blobs:
            _add_bytes(arc, data)
        _add_bytes(
            "antigravity/metadata/summaries.json",
            json.dumps(summaries_rows, ensure_ascii=False, separators=(",", ":")).encode("utf-8"),
        )
        if fts_rows:
            _add_bytes(
                "antigravity/metadata/fts.json",
                json.dumps(fts_rows, ensure_ascii=False, separators=(",", ":")).encode("utf-8"),
            )
        if parent_rows:
            _add_bytes(
                "antigravity/metadata/parents.json",
                json.dumps(parent_rows, ensure_ascii=False, separators=(",", ":")).encode("utf-8"),
            )

    # 4. Skills
    packaged_skills: list[str] = []
    for sid in request.skill_ids:
        if sid not in skill_by_id:
            raise RehomeError("package_invalid", f"unknown skill ID: {sid}")
        sk = skill_by_id[sid]
        src_root = Path(sk.source_path)
        arc_prefix = (
            f"agents/skills/{sk.relative_path.split('.agents/skills/', 1)[1]}"
            if sk.relative_path.startswith(".agents/skills/")
            else f"antigravity/{sk.relative_path}"
        )
        for dp, dirnames, filenames in os.walk(src_root):
            rel_dir = os.path.relpath(dp, src_root)
            dirnames[:] = [
                d
                for d in sorted(dirnames)
                if not (Path(dp) / d).is_symlink()
                and not is_forbidden_project_path(d if rel_dir == "." else f"{rel_dir}/{d}")
            ]
            for fn in sorted(filenames):
                full = Path(dp) / fn
                rel = fn if rel_dir == "." else f"{rel_dir}/{fn}"
                if full.is_symlink() or is_forbidden_project_path(rel):
                    excluded_files += 1
                    continue
                _add_local_file(f"{arc_prefix}/{rel.replace(os.sep, '/')}", full)
        packaged_skills.append(sk.name)
        counts.skills += 1

    # 5. Plugins
    packaged_plugins: list[str] = []
    plugins_cfg_export: dict[str, dict] = {}
    full_cfg: dict = {}
    cfg_json_path = cfg_dir / "config.json"
    if cfg_json_path.is_file():
        try:
            full_cfg = json.loads(cfg_json_path.read_text(encoding="utf-8"))
        except Exception:
            full_cfg = {}

    for pl_id in request.plugin_ids:
        if pl_id not in plugin_by_id:
            raise RehomeError("package_invalid", f"unknown plugin ID: {pl_id}")
        pl = plugin_by_id[pl_id]
        src_root = Path(pl.source_path)
        arc_prefix = f"antigravity/config/plugins/{pl.name}"
        for dp, dirnames, filenames in os.walk(src_root):
            rel_dir = os.path.relpath(dp, src_root)
            dirnames[:] = [
                d
                for d in sorted(dirnames)
                if not (Path(dp) / d).is_symlink()
                and not is_forbidden_plugin_path(
                    f"{pl.name}/{d if rel_dir == '.' else f'{rel_dir}/{d}'}"
                )
            ]
            for fn in sorted(filenames):
                full = Path(dp) / fn
                rel = fn if rel_dir == "." else f"{rel_dir}/{fn}"
                plugin_rel = f"{pl.name}/{rel.replace(os.sep, '/')}"
                if full.is_symlink() or is_forbidden_plugin_path(plugin_rel, full):
                    excluded_files += 1
                    continue
                _add_local_file(f"{arc_prefix}/{rel.replace(os.sep, '/')}", full)
        if isinstance(full_cfg.get("plugins"), dict) and pl.name in full_cfg["plugins"]:
            plugins_cfg_export[pl.name] = full_cfg["plugins"][pl.name]
        packaged_plugins.append(pl.name)
        counts.plugins += 1

    if plugins_cfg_export:
        _add_bytes(
            "antigravity/metadata/plugins_config.json",
            json.dumps(plugins_cfg_export, ensure_ascii=False, indent=2).encode("utf-8"),
        )

    # 6. Generated images
    packaged_images: list[str] = []
    for img_id in request.generated_image_ids:
        if img_id not in image_by_id:
            raise RehomeError("package_invalid", f"unknown generated image ID: {img_id}")
        img = image_by_id[img_id]
        arc = f"antigravity/{img.relative_path}"
        if arc not in seen_arc_paths:
            _add_local_file(arc, Path(img.source_path))
        packaged_images.append(img.relative_path)
        counts.generated_images += 1

    # 7. MCP config
    include_mcp = False
    if request.include_mcp_config and inventory.mcp_config_path:
        mcp_path = Path(inventory.mcp_config_path)
        if mcp_path.is_file() and not mcp_path.is_symlink():
            _add_local_file("antigravity/config/mcp_config.json", mcp_path)
            include_mcp = True

    if len(reused_entries) + len(new_blobs) > MAX_ARCHIVE_ENTRIES:
        raise RehomeError("package_invalid", "package exceeds maximum entry count limit")

    package_id = str(uuid.uuid4())
    manifest = PackageManifest(
        format=FORMAT_NAME,
        schema_version=V2_SCHEMA_VERSION,
        package_id=package_id,
        created_at=dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        source_os=inventory.source_os,
        source_arch=inventory.source_arch,
        source_device_id=request.source_device_id,
        source_gemini_home=inventory.gemini_home,
        mode="full",
        parent_checkpoint=parent_package_id,
        counts=counts,
        projects=packaged_projects,
        conversations=packaged_convs,
        exclusions=ExclusionSummary(
            excluded_files=excluded_files,
            excluded_bytes=excluded_bytes,
            rules=list(EXCLUSION_RULES),
        ),
        skills=packaged_skills,
        plugins=packaged_plugins,
        generated_images=packaged_images,
        include_mcp_config=include_mcp,
    )

    if base_v2 is not None and base_path_obj is not None:
        bytes_written, archive_hash, reused_files, updated_files = append_or_compact_v2_overlay(
            base_path_obj,
            out_path,
            base_v2,
            manifest,
            reused_entries,
            new_blobs,
        )
    else:
        bytes_written, archive_hash, reused_files, updated_files = write_v2_new_archive(
            out_path,
            manifest,
            new_blobs,
        )

    return CreatePackageReport(
        package_path=str(out_path),
        package_id=package_id,
        archive_hash=archive_hash,
        bytes_written=bytes_written,
        counts=counts,
        reused_files=reused_files,
        updated_files=updated_files,
        parent_package_id=parent_package_id,
    )


def inspect_package(package_path: str) -> PackagePreview:
    path = Path(package_path)
    if not path.is_file():
        raise RehomeError("package_invalid", f"package file not found: {path}")
    if is_v2_archive(path):
        return inspect_v2_package(path, verify_payloads=True)
    return _inspect_v1_zip(path, verify_payloads=True)


def inspect_package_metadata_fast(package_path: str) -> PackagePreview:
    path = Path(package_path)
    if not path.is_file():
        raise RehomeError("package_invalid", f"package file not found: {path}")
    if is_v2_archive(path):
        return inspect_v2_package(path, verify_payloads=False)
    return _inspect_v1_zip(path, verify_payloads=False)


def _inspect_v1_zip(path: Path, verify_payloads: bool) -> PackagePreview:
    archive_hash = sha256_file(path)
    with zipfile.ZipFile(path, "r") as zf:
        infos = zf.infolist()
        if len(infos) > MAX_ARCHIVE_ENTRIES:
            raise RehomeError("package_invalid", "archive exceeds maximum allowed entry count")

        seen_names: set[str] = set()
        payload_entries: list[str] = []
        for info in infos:
            if info.is_dir():
                continue
            norm = normalize_entry(info.filename)
            if norm != info.filename or norm in seen_names:
                raise RehomeError("package_invalid", f"duplicate or non-canonical archive entry: {info.filename}")
            seen_names.add(norm)
            if norm not in ("manifest.json", "checksums.sha256"):
                payload_entries.append(norm)

        if "manifest.json" not in seen_names or "checksums.sha256" not in seen_names:
            raise RehomeError("package_invalid", "package missing manifest.json or checksums.sha256")

        manifest_info = zf.getinfo("manifest.json")
        if manifest_info.file_size > MAX_CONTROL_FILE_BYTES:
            raise RehomeError("package_invalid", "manifest.json exceeds safety limit")
        checksums_info = zf.getinfo("checksums.sha256")
        if checksums_info.file_size > MAX_CHECKSUM_FILE_BYTES:
            raise RehomeError("package_invalid", "checksums.sha256 exceeds safety limit")

        try:
            manifest_data = json.loads(zf.read("manifest.json").decode("utf-8"))
            manifest = PackageManifest.from_dict(manifest_data)
        except Exception as exc:
            raise RehomeError("package_invalid", f"invalid manifest.json: {exc}")

        if manifest.format != FORMAT_NAME:
            raise RehomeError(
                "package_invalid",
                f"unsupported package format {manifest.format!r}; expected {FORMAT_NAME!r}",
            )
        if manifest.schema_version != SCHEMA_VERSION:
            raise RehomeError(
                "package_invalid",
                f"unsupported package schema_version {manifest.schema_version}",
            )

        expected_hashes: dict[str, str] = {}
        raw_checksums = zf.read("checksums.sha256").decode("utf-8")
        for line in raw_checksums.splitlines():
            if not line.strip():
                continue
            if "  " not in line:
                raise RehomeError("package_invalid", f"malformed checksum line: {line[:80]}")
            digest, entry_name = line.split("  ", 1)
            norm = normalize_entry(entry_name)
            if len(digest) != 64:
                raise RehomeError("package_invalid", f"invalid SHA-256 digest for {norm}")
            expected_hashes[norm] = digest.lower()

        checksum_valid = set(expected_hashes.keys()) == set(payload_entries)
        forbidden_total = 0

        for entry in sorted(payload_entries):
            if is_forbidden_archive_entry(entry):
                forbidden_total += 1
            if verify_payloads and checksum_valid:
                h = hashlib.sha256()
                with zf.open(entry, "r") as stream:
                    while chunk := stream.read(BUF_SIZE):
                        h.update(chunk)
                if h.hexdigest().lower() != expected_hashes.get(entry):
                    checksum_valid = False

    return PackagePreview(
        package_path=str(path.resolve()),
        archive_hash=archive_hash,
        manifest=manifest,
        checksum_valid=checksum_valid,
        entries=sorted(payload_entries),
        forbidden_files_total=forbidden_total,
    )
