"""Restore planner: project path allocation, conflict detection, and reference rewrite calculation."""

from __future__ import annotations

import os
import uuid
import zipfile
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Optional

from .models import (
    AntigravityInventory,
    ChangeKind,
    FileConflictResolution,
    PackagePreview,
    PlannedConversation,
    PlannedOperation,
    ReferenceRewrite,
    RehomeError,
    RestorePlan,
    SourceOs,
)
from .package import inspect_package, sha256_file
from .paths import allocate_project_dir_names, canonical_path_key, current_source_os, join_target_path, uri_to_local_path

# Entries handled specially by the metadata/SQLite/Protobuf bridge rather than raw byte copy.
METADATA_PREFIX = "antigravity/metadata/"


def _read_checksum_map(package_path: str) -> dict[str, tuple[str, int]]:
    out: dict[str, tuple[str, int]] = {}
    with zipfile.ZipFile(package_path, "r") as zf:
        raw = zf.read("checksums.sha256").decode("utf-8")
        for line in raw.splitlines():
            if not line.strip():
                continue
            digest, entry = line.split("  ", 1)
            info = zf.getinfo(entry)
            out[entry] = (digest.lower(), info.file_size)
    return out


def _classify_target_file(
    package_source: str,
    target_path: Path,
    expected_hash: str,
    conflict_resolution: Optional[FileConflictResolution],
    category: str,
) -> PlannedOperation:
    if not target_path.exists() and not target_path.is_symlink():
        return PlannedOperation(
            package_source=package_source,
            target=str(target_path),
            expected_previous_hash=None,
            action="add",
            rollback_required=True,
            category=category,
        )
    if target_path.is_symlink() or not target_path.is_file():
        return PlannedOperation(
            package_source=package_source,
            target=str(target_path),
            expected_previous_hash=None,
            action="conflict",
            rollback_required=False,
            category=category,
        )
    prev_hash = sha256_file(target_path)
    if prev_hash.lower() == expected_hash.lower():
        return PlannedOperation(
            package_source=package_source,
            target=str(target_path),
            expected_previous_hash=prev_hash,
            action="unchanged",
            rollback_required=False,
            category=category,
        )
    action: ChangeKind
    rollback_required: bool
    if conflict_resolution == "keep_existing":
        action = "preserve"
        rollback_required = False
    elif conflict_resolution == "use_package":
        action = "update"
        rollback_required = True
    else:
        action = "conflict"
        rollback_required = False
    return PlannedOperation(
        package_source=package_source,
        target=str(target_path),
        expected_previous_hash=prev_hash,
        action=action,
        rollback_required=rollback_required,
        category=category,
    )


def build_restore_plan(
    package_preview: PackagePreview,
    target_gemini_home: str,
    projects_root: str,
    target_os: Optional[SourceOs] = None,
    conflict_resolution: Optional[FileConflictResolution] = None,
) -> RestorePlan:
    verified = inspect_package(package_preview.package_path)
    if not verified.checksum_valid:
        raise RehomeError("package_invalid", "package checksum verification failed")
    if verified.forbidden_files_total > 0:
        raise RehomeError("package_invalid", "package contains forbidden files")
    if verified.archive_hash.lower() != package_preview.archive_hash.lower():
        raise RehomeError("package_invalid", "package changed after inspection")

    t_os: SourceOs = target_os or current_source_os()
    native_os = current_source_os()
    if t_os == native_os:
        target_home_str = str(Path(target_gemini_home).resolve())
        proj_root_str = str(Path(projects_root).resolve())
    elif t_os == "macos":
        target_home_str = str(PurePosixPath(target_gemini_home.replace("\\", "/")))
        proj_root_str = str(PurePosixPath(projects_root.replace("\\", "/")))
    else:
        target_home_str = str(PureWindowsPath(target_gemini_home))
        proj_root_str = str(PureWindowsPath(projects_root))

    th_key = canonical_path_key(target_home_str)
    pr_key = canonical_path_key(proj_root_str)
    if th_key == pr_key or th_key.startswith(pr_key + "/") or pr_key.startswith(th_key + "/"):
        raise RehomeError("restore_failed", "target Gemini home and projects root must not overlap")
    target_home = Path(target_home_str)
    proj_root = Path(proj_root_str)

    manifest = verified.manifest
    payload_meta = _read_checksum_map(verified.package_path)

    # 1. Allocate deterministic project destination paths
    dir_names = allocate_project_dir_names(
        [(p.project_id, p.name, p.source_path) for p in manifest.projects]
    )
    project_targets: dict[str, str] = {}
    rewrites: list[ReferenceRewrite] = []

    for proj in manifest.projects:
        dir_name = dir_names[proj.project_id]
        dst_dir = join_target_path(proj_root_str, dir_name, t_os)
        project_targets[proj.project_id] = dst_dir
        seen_src: set[str] = set()
        candidates = [proj.source_path]
        if proj.folder_uri:
            uri_local = uri_to_local_path(proj.folder_uri)
            if uri_local:
                candidates.append(uri_local)
        for src_cand in candidates:
            if not src_cand:
                continue
            key = canonical_path_key(src_cand)
            if key in seen_src:
                continue
            seen_src.add(key)
            rewrites.append(
                ReferenceRewrite(
                    kind="project_path",
                    source_path=src_cand,
                    target_path=dst_dir,
                    project_id=proj.project_id,
                    target_dir_name=dir_name,
                )
            )

    if manifest.source_gemini_home:
        rewrites.append(
            ReferenceRewrite(
                kind="gemini_home",
                source_path=manifest.source_gemini_home,
                target_path=target_home_str,
            )
        )

    operations: list[PlannedOperation] = []
    conversations: list[PlannedConversation] = []
    required_bytes = 0
    consumed: set[str] = set()

    # 2. Plan project files
    for proj in manifest.projects:
        dst_dir = project_targets[proj.project_id]
        prefix = f"{proj.archive_path}/"
        for entry in verified.entries:
            if not entry.startswith(prefix):
                continue
            rel = entry[len(prefix) :]
            target_file_str = join_target_path(dst_dir, rel, t_os)
            digest, size = payload_meta[entry]
            if t_os != native_os:
                op = PlannedOperation(
                    package_source=entry,
                    target=target_file_str,
                    expected_previous_hash=None,
                    action="add",
                    rollback_required=True,
                    category="project_file",
                )
            else:
                op = _classify_target_file(entry, Path(target_file_str), digest, conflict_resolution, "project_file")
            operations.append(op)
            if op.action in ("add", "update"):
                required_bytes += size
            consumed.add(entry)

    # 3. Plan conversations (.db)
    for conv in manifest.conversations:
        entry = conv.archive_path
        rel = entry[len("antigravity/") :]
        target_db_str = join_target_path(join_target_path(target_home_str, "antigravity", t_os), rel, t_os)
        target_db = Path(target_db_str)
        digest, size = payload_meta[entry]
        if t_os != native_os or not target_db.exists():
            action_s = "import"
            op = PlannedOperation(
                package_source=entry,
                target=target_db_str,
                expected_previous_hash=None,
                action="add",
                rollback_required=True,
                category="conversation_db",
            )
            required_bytes += size
        else:
            prev_hash = sha256_file(target_db)
            if prev_hash.lower() == digest.lower() and not rewrites:
                action_s = "skip"
                op = PlannedOperation(
                    package_source=entry,
                    target=target_db_str,
                    expected_previous_hash=prev_hash,
                    action="unchanged",
                    rollback_required=False,
                    category="conversation_db",
                )
            elif conflict_resolution == "keep_existing":
                action_s = "skip"
                op = PlannedOperation(
                    package_source=entry,
                    target=target_db_str,
                    expected_previous_hash=prev_hash,
                    action="preserve",
                    rollback_required=False,
                    category="conversation_db",
                )
            elif conflict_resolution == "use_package":
                action_s = "update"
                op = PlannedOperation(
                    package_source=entry,
                    target=target_db_str,
                    expected_previous_hash=prev_hash,
                    action="update",
                    rollback_required=True,
                    category="conversation_db",
                )
                required_bytes += size
            else:
                action_s = "update"
                op = PlannedOperation(
                    package_source=entry,
                    target=target_db_str,
                    expected_previous_hash=prev_hash,
                    action="conflict",
                    rollback_required=False,
                    category="conversation_db",
                )
        operations.append(op)
        conversations.append(
            PlannedConversation(
                task_id=conv.task_id,
                package_source=entry,
                target_db=target_db_str,
                title=conv.title,
                action=action_s,
                source_content_hash=digest,
            )
        )
        consumed.add(entry)

    # 4. Plan remaining antigravity/* & agents/* files (project JSONs, brain, annotations, skills, plugins, mcp)
    for entry in verified.entries:
        if entry in consumed or entry.startswith(METADATA_PREFIX):
            continue
        digest, size = payload_meta[entry]
        if entry.startswith("antigravity/config/projects/"):
            rel = entry[len("antigravity/") :]
            target_str = join_target_path(target_home_str, rel, t_os)
            cat = "project_config"
        elif entry.startswith("antigravity/config/"):
            rel = entry[len("antigravity/") :]
            target_str = join_target_path(target_home_str, rel, t_os)
            cat = "plugin_file" if "/plugins/" in entry else ("skill_file" if "/skills/" in entry else "config_file")
        elif entry.startswith("antigravity/"):
            rel = entry[len("antigravity/") :]
            target_str = join_target_path(join_target_path(target_home_str, "antigravity", t_os), rel, t_os)
            cat = "brain_file" if rel.startswith("brain/") else "companion_file"
        elif entry.startswith("agents/skills/"):
            rel = entry[len("agents/skills/") :]
            parent_home = str(PurePosixPath(target_home_str).parent) if t_os == "macos" else str(PureWindowsPath(target_home_str).parent)
            target_str = join_target_path(join_target_path(parent_home, ".agents/skills", t_os), rel, t_os)
            cat = "skill_file"
        else:
            raise RehomeError("package_invalid", f"unrecognized package entry namespace: {entry}")

        if t_os != native_os:
            op = PlannedOperation(
                package_source=entry,
                target=target_str,
                expected_previous_hash=None,
                action="add",
                rollback_required=True,
                category=cat,
            )
        else:
            op = _classify_target_file(entry, Path(target_str), digest, conflict_resolution, cat)

        operations.append(op)
        if op.action in ("add", "update"):
            required_bytes += size
        consumed.add(entry)

    conflict_count = sum(1 for op in operations if op.action == "conflict")

    return RestorePlan(
        plan_id=str(uuid.uuid4()),
        package_path=verified.package_path,
        package_id=manifest.package_id,
        archive_hash=verified.archive_hash,
        target_gemini_home=target_home_str,
        target_os=t_os,
        projects_root=proj_root_str,
        operations=operations,
        conversations=conversations,
        reference_rewrites=rewrites,
        project_targets=project_targets,
        conflict_count=conflict_count,
        required_bytes=required_bytes,
    )
