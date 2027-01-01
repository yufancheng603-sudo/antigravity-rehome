"""Packaging (.rehome ZIP export) and verification/inspection for Antigravity ReHome."""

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

MAX_ARCHIVE_ENTRIES = 100_000
MAX_CONTROL_FILE_BYTES = 4 * 1024 * 1024
MAX_CHECKSUM_FILE_BYTES = 64 * 1024 * 1024
BUF_SIZE = 64 * 1024


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(BUF_SIZE):
            h.update(chunk)
    return h.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sqlite_online_snapshot(src_db: Path, dst_db: Path) -> None:
    """Safely snapshot a live WAL-mode SQLite DB into a clean standalone file using SQLite Backup API."""
    dst_db.parent.mkdir(parents=True, exist_ok=True)
    src = sqlite3.connect(f"file:{src_db}?mode=ro", uri=True)
    try:
        dst = sqlite3.connect(str(dst_db))
        try:
            src.backup(dst)
            dst.commit()
        finally:
            dst.close()
    finally:
        src.close()


class _PayloadCollector:
    def __init__(self, staging_root: Path):
        self.staging_root = staging_root
        self.entries: dict[str, tuple[Path, str, int]] = {}  # archive_path -> (staged_file, sha256, size)

    def add_bytes(self, archive_path: str, data: bytes) -> str:
        norm = normalize_entry(archive_path)
        target = self.staging_root / norm
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
        digest = sha256_bytes(data)
        self.entries[norm] = (target, digest, len(data))
        return digest

    def add_copied_file(self, archive_path: str, source_file: Path) -> tuple[str, int]:
        norm = normalize_entry(archive_path)
        target = self.staging_root / norm
        target.parent.mkdir(parents=True, exist_ok=True)
        h = hashlib.sha256()
        total = 0
        with source_file.open("rb") as src, target.open("wb") as dst:
            while chunk := src.read(BUF_SIZE):
                dst.write(chunk)
                h.update(chunk)
                total += len(chunk)
        digest = h.hexdigest()
        self.entries[norm] = (target, digest, total)
        return digest, total

    def register_staged_file(self, archive_path: str, staged_file: Path) -> tuple[str, int]:
        norm = normalize_entry(archive_path)
        digest = sha256_file(staged_file)
        size = staged_file.stat().st_size
        self.entries[norm] = (staged_file, digest, size)
        return digest, size


def _export_summaries_metadata(
    summaries_db_path: Path,
    selected_cids: set[str],
    collector: _PayloadCollector,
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
                blob_archive = f"antigravity/metadata/raw_summaries/{cid}.pb"
                collector.add_bytes(blob_archive, bytes(raw))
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


def create_package(request: CreatePackageRequest) -> CreatePackageReport:
    out_path = Path(request.output_path)
    if out_path.exists() and not request.replace_existing:
        raise RehomeError("package_invalid", f"output package already exists: {out_path}")
    if out_path.suffix.lower() != ".rehome":
        raise RehomeError("package_invalid", "output package path must end with .rehome")

    inventory = discover_antigravity(request.gemini_home)
    agy_dir = Path(inventory.antigravity_dir)
    cfg_dir = Path(inventory.config_dir)

    project_by_id = {p.project_id: p for p in inventory.projects}
    conv_by_id = {c.task_id: c for c in inventory.conversations}
    skill_by_id = {s.content_id: s for s in inventory.skills}
    plugin_by_id = {p.content_id: p for p in inventory.plugins}
    image_by_id = {img.content_id: img for img in inventory.generated_images}

    # Validate selections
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

    # Expand selected conversations to automatically include child/subagent trajectories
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

    # Ensure output path is NOT inside any selected project folder
    out_resolved_parent = out_path.parent.resolve()
    for pid in selected_project_ids:
        proj_root = Path(project_by_id[pid].source_path).resolve()
        if out_resolved_parent == proj_root or proj_root in out_resolved_parent.parents:
            raise RehomeError(
                "package_invalid",
                f"save .rehome package outside selected project directory: {proj_root}",
            )

    out_path.parent.mkdir(parents=True, exist_ok=True)
    counts = ContentCounts()
    excluded_files = 0
    excluded_bytes = 0

    with tempfile.TemporaryDirectory(prefix="agy-rehome-stage-") as stage_tmp:
        stage_root = Path(stage_tmp)
        collector = _PayloadCollector(stage_root)

        # 1. Stage selected projects (files + project config JSONs)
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
                    archive_path = f"projects/{pid}/files/{rel.replace(os.sep, '/')}"
                    _, sz = collector.add_copied_file(archive_path, full)
                    p_files += 1
                    p_bytes += sz

            # Include project JSON metadata
            if proj.config_archive_path:
                cfg_file = cfg_dir / "projects" / Path(proj.config_archive_path).name
                if cfg_file.is_file() and not cfg_file.is_symlink():
                    collector.add_copied_file(proj.config_archive_path, cfg_file)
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

        # 2. Stage selected conversations (clean SQLite snapshots + brain + annotations + voice + chapters)
        packaged_convs: list[ConversationEntry] = []
        for cid in sorted(selected_conv_ids):
            conv = conv_by_id[cid]
            src_db = agy_dir / "conversations" / f"{cid}.db"
            staged_db = stage_root / conv.archive_path
            sqlite_online_snapshot(src_db, staged_db)
            digest, _ = collector.register_staged_file(conv.archive_path, staged_db)

            # Also include the conversation's project config JSON if not yet included
            if conv.project_id and conv.project_id not in packaged_project_configs:
                proj = project_by_id.get(conv.project_id)
                if proj and proj.config_archive_path:
                    cfg_file = cfg_dir / "projects" / Path(proj.config_archive_path).name
                    if cfg_file.is_file() and not cfg_file.is_symlink():
                        collector.add_copied_file(proj.config_archive_path, cfg_file)
                        packaged_project_configs.add(conv.project_id)

            # Companion files: annotations, chapter_titles, voice_chats
            for sub_rel in [
                f"annotations/{cid}.pbtxt",
                f"chapter_titles/{cid}.pb",
                f"voice_chats/{cid}.json",
                f"voice_chats/{cid}.meta",
            ]:
                companion = agy_dir / sub_rel
                if companion.is_file() and not companion.is_symlink():
                    collector.add_copied_file(f"antigravity/{sub_rel}", companion)

            # Brain directory (artifacts, scratch, .user_uploaded; exclude .tempmediaStorage & browser_sandbox)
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
                        collector.add_copied_file(f"antigravity/brain/{cid}/{rel.replace(os.sep, '/')}", full)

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

        # 3. Export summary DB metadata rows for selected conversations
        if inventory.summaries_db_path and selected_conv_ids:
            summaries_rows, fts_rows, parent_rows = _export_summaries_metadata(
                Path(inventory.summaries_db_path),
                selected_conv_ids,
                collector,
            )
            collector.add_bytes(
                "antigravity/metadata/summaries.json",
                json.dumps(summaries_rows, ensure_ascii=False, indent=2).encode("utf-8"),
            )
            if fts_rows:
                collector.add_bytes(
                    "antigravity/metadata/fts.json",
                    json.dumps(fts_rows, ensure_ascii=False).encode("utf-8"),
                )
            if parent_rows:
                collector.add_bytes(
                    "antigravity/metadata/parents.json",
                    json.dumps(parent_rows, ensure_ascii=False, indent=2).encode("utf-8"),
                )

        # 4. Stage selected skills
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
                    collector.add_copied_file(f"{arc_prefix}/{rel.replace(os.sep, '/')}", full)
            packaged_skills.append(sk.name)
            counts.skills += 1

        # 5. Stage selected plugins + their config.json registration entries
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
                    collector.add_copied_file(f"{arc_prefix}/{rel.replace(os.sep, '/')}", full)
            if isinstance(full_cfg.get("plugins"), dict) and pl.name in full_cfg["plugins"]:
                plugins_cfg_export[pl.name] = full_cfg["plugins"][pl.name]
            packaged_plugins.append(pl.name)
            counts.plugins += 1

        if plugins_cfg_export:
            collector.add_bytes(
                "antigravity/metadata/plugins_config.json",
                json.dumps(plugins_cfg_export, ensure_ascii=False, indent=2).encode("utf-8"),
            )

        # 6. Optional standalone generated images (if user selected images without selecting their conversation)
        packaged_images: list[str] = []
        for img_id in request.generated_image_ids:
            if img_id not in image_by_id:
                raise RehomeError("package_invalid", f"unknown generated image ID: {img_id}")
            img = image_by_id[img_id]
            arc = f"antigravity/{img.relative_path}"
            if arc not in collector.entries:
                collector.add_copied_file(arc, Path(img.source_path))
            packaged_images.append(img.relative_path)
            counts.generated_images += 1

        # 7. Optional user mcp_config.json
        include_mcp = False
        if request.include_mcp_config and inventory.mcp_config_path:
            mcp_path = Path(inventory.mcp_config_path)
            if mcp_path.is_file() and not mcp_path.is_symlink():
                collector.add_copied_file("antigravity/config/mcp_config.json", mcp_path)
                include_mcp = True

        # 8. Build checksums.sha256 and manifest.json
        if len(collector.entries) + 2 > MAX_ARCHIVE_ENTRIES:
            raise RehomeError("package_invalid", "package exceeds maximum entry count limit")

        checksum_lines = [
            f"{digest}  {arc_path}\n"
            for arc_path, (_, digest, _) in sorted(collector.entries.items())
        ]
        checksums_bytes = "".join(checksum_lines).encode("utf-8")
        if len(checksums_bytes) > MAX_CHECKSUM_FILE_BYTES:
            raise RehomeError("package_invalid", "checksums.sha256 exceeds size limit")

        package_id = str(uuid.uuid4())
        manifest = PackageManifest(
            format=FORMAT_NAME,
            schema_version=SCHEMA_VERSION,
            package_id=package_id,
            created_at=dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            source_os=inventory.source_os,
            source_arch=inventory.source_arch,
            source_device_id=request.source_device_id,
            source_gemini_home=inventory.gemini_home,
            mode="full",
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
        manifest_bytes = json.dumps(manifest.to_dict(), ensure_ascii=False, indent=2).encode("utf-8")
        if len(manifest_bytes) > MAX_CONTROL_FILE_BYTES:
            raise RehomeError("package_invalid", "manifest.json exceeds size limit")

        # 9. Write ZIP atomically
        tmp_zip = out_path.with_name(f".{out_path.name}.{uuid.uuid4().hex[:8]}.tmp")
        try:
            with zipfile.ZipFile(tmp_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
                for arc_path in sorted(collector.entries.keys()):
                    staged_file, _, _ = collector.entries[arc_path]
                    zf.write(staged_file, arcname=arc_path)
                zf.writestr("checksums.sha256", checksums_bytes)
                zf.writestr("manifest.json", manifest_bytes)
            if out_path.exists() and request.replace_existing:
                out_path.unlink()
            shutil.move(str(tmp_zip), str(out_path))
        finally:
            if tmp_zip.exists():
                tmp_zip.unlink(missing_ok=True)

    archive_hash = sha256_file(out_path)
    bytes_written = out_path.stat().st_size
    return CreatePackageReport(
        package_path=str(out_path),
        package_id=package_id,
        archive_hash=archive_hash,
        bytes_written=bytes_written,
        counts=counts,
    )


def inspect_package(package_path: str) -> PackagePreview:
    path = Path(package_path)
    if not path.is_file():
        raise RehomeError("package_invalid", f"package file not found: {path}")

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

        # Parse & verify checksums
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
            if checksum_valid:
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
