"""Discovery of local Google Antigravity (~/.gemini) projects, conversations, skills, plugins, and images."""

from __future__ import annotations

import json
import os
import platform
import sqlite3
import uuid
from pathlib import Path
from typing import Optional

from .exclusions import is_forbidden_plugin_path, is_forbidden_project_path
from .models import (
    AntigravityInventory,
    ContentCounts,
    ConversationClassification,
    ConversationEntry,
    OptionalContentEntry,
    ProjectEntry,
    RehomeError,
)
from .paths import canonical_path_key, current_source_os, uri_to_local_path

IMAGE_EXTENSIONS = {".png", ".jpg", ".jpeg", ".webp"}


def resolve_gemini_home(override_home: Optional[str] = None) -> Path:
    if override_home:
        candidate = Path(override_home)
    elif os.environ.get("ANTIGRAVITY_GEMINI_HOME"):
        candidate = Path(os.environ["ANTIGRAVITY_GEMINI_HOME"])
    else:
        home = Path.home()
        candidate = home / ".gemini"
    if not candidate.exists() or not candidate.is_dir():
        raise RehomeError(
            "antigravity_not_found",
            f"Antigravity home directory does not exist: {candidate}",
        )
    return candidate.resolve()


def _dir_size_filtered(root: Path, plugin_mode: bool = False) -> tuple[int, int]:
    files_count = 0
    total_bytes = 0
    if not root.is_dir():
        return 0, 0
    for dp, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dp, root)
        # Prune forbidden dirs early for speed
        kept_dirs: list[str] = []
        for d in dirnames:
            full = Path(dp) / d
            if full.is_symlink():
                continue
            rel = d if rel_dir == "." else f"{rel_dir}/{d}"
            checker = is_forbidden_plugin_path if plugin_mode else is_forbidden_project_path
            if not checker(rel):
                kept_dirs.append(d)
        dirnames[:] = kept_dirs
        for fn in filenames:
            full = Path(dp) / fn
            if full.is_symlink():
                continue
            rel = fn if rel_dir == "." else f"{rel_dir}/{fn}"
            if plugin_mode:
                if is_forbidden_plugin_path(rel, full):
                    continue
            else:
                if is_forbidden_project_path(rel):
                    continue
            try:
                total_bytes += full.stat().st_size
                files_count += 1
            except OSError:
                pass
    return files_count, total_bytes


def _discover_projects(config_dir: Path, warnings: list[str]) -> list[ProjectEntry]:
    projects_dir = config_dir / "projects"
    projects: list[ProjectEntry] = []
    if not projects_dir.is_dir():
        return projects

    for fp in sorted(projects_dir.glob("*.json")):
        if fp.is_symlink():
            continue
        try:
            data = json.loads(fp.read_text(encoding="utf-8"))
        except Exception as exc:
            warnings.append(f"Could not parse project file {fp.name}: {exc}")
            continue
        project_id = str(data.get("id") or fp.stem)
        name = str(data.get("name") or project_id)
        resources = (data.get("projectResources") or {}).get("resources") or []
        folder_uri: Optional[str] = None
        for res in resources:
            if isinstance(res, dict) and res.get("folderUri"):
                folder_uri = str(res["folderUri"])
                break
        is_sidecar_only = bool(data.get("sidecar")) and folder_uri is None
        source_path = uri_to_local_path(folder_uri) if folder_uri else ""
        source_available = False
        if source_path:
            p = Path(source_path)
            try:
                source_available = p.exists() and p.is_dir() and not p.is_symlink()
                if source_available:
                    source_path = str(p.resolve())
            except OSError:
                source_available = False

        projects.append(
            ProjectEntry(
                project_id=project_id,
                name=name,
                source_path=source_path,
                source_available=source_available,
                archive_path=f"projects/{project_id}/files",
                config_archive_path=f"antigravity/config/projects/{fp.name}",
                folder_uri=folder_uri,
                is_workspace_only=bool(data.get("isWorkspaceOnly", False)),
                is_sidecar_only=is_sidecar_only,
            )
        )
    return projects


def _discover_conversations(
    agy_dir: Path,
    projects: list[ProjectEntry],
    warnings: list[str],
) -> tuple[list[ConversationEntry], Optional[str], Optional[str]]:
    summaries_db = agy_dir / "conversation_summaries.db"
    agyhub_pb = agy_dir / "agyhub_summaries_proto.pb"
    convs_dir = agy_dir / "conversations"
    brain_dir = agy_dir / "brain"

    summaries_db_str = str(summaries_db) if summaries_db.is_file() else None
    agyhub_pb_str = str(agyhub_pb) if agyhub_pb.is_file() else None

    project_by_id = {p.project_id: p for p in projects}
    project_by_path = {
        canonical_path_key(p.source_path): p.project_id
        for p in projects
        if p.source_path
    }

    summary_rows: dict[str, dict] = {}
    parent_map: dict[str, str] = {}  # child_id -> parent_id
    children_map: dict[str, list[str]] = {}  # parent_id -> [child_ids]

    if summaries_db.is_file():
        try:
            conn = sqlite3.connect(f"file:{summaries_db}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            cur = conn.cursor()
            cur.execute(
                """
                SELECT conversation_id, title, preview, step_count, last_modified_time,
                       workspace_uris, project_id, agent_name, parent_conversation_id, nesting_depth
                FROM conversation_summaries
                """
            )
            for row in cur.fetchall():
                cid = str(row["conversation_id"])
                summary_rows[cid] = dict(row)
                if row["parent_conversation_id"]:
                    pid = str(row["parent_conversation_id"])
                    parent_map[cid] = pid
                    children_map.setdefault(pid, []).append(cid)
            try:
                cur.execute("SELECT conversation_id, parent_id FROM conversation_parents")
                for row in cur.fetchall():
                    cid = str(row["conversation_id"])
                    pid = str(row["parent_id"])
                    parent_map.setdefault(cid, pid)
                    if cid not in children_map.get(pid, []):
                        children_map.setdefault(pid, []).append(cid)
            except sqlite3.OperationalError:
                pass
            conn.close()
        except Exception as exc:
            warnings.append(f"Could not read conversation_summaries.db: {exc}")

    # Collect all conversation DB files
    db_files: dict[str, Path] = {}
    if convs_dir.is_dir():
        for fp in sorted(convs_dir.glob("*.db")):
            if not fp.is_symlink():
                db_files[fp.stem] = fp

    all_ids = sorted(set(summary_rows.keys()) | set(db_files.keys()))
    conversations: list[ConversationEntry] = []

    for cid in all_ids:
        if cid not in db_files:
            warnings.append(f"Summary entry {cid} has no conversation database file; skipped")
            continue
        row = summary_rows.get(cid)
        workspace_uris: list[str] = []
        project_id: Optional[str] = None
        title = "Antigravity conversation"
        updated_at = ""
        step_count = 0
        agent_name: Optional[str] = None
        nesting_depth = 0

        if row:
            raw_uris = row.get("workspace_uris") or ""
            if raw_uris:
                try:
                    parsed = json.loads(raw_uris)
                    if isinstance(parsed, list):
                        workspace_uris = [str(u) for u in parsed if u]
                except Exception:
                    pass
            project_id = (row.get("project_id") or "").strip() or None
            if project_id and project_id not in project_by_id:
                project_id = None
            title = (row.get("title") or row.get("preview") or "").strip()[:120] or "Antigravity conversation"
            updated_at = str(row.get("last_modified_time") or "")
            step_count = int(row.get("step_count") or 0)
            agent_name = (row.get("agent_name") or "").strip() or None
            nesting_depth = int(row.get("nesting_depth") or 0)

        # Fallback: associate project via workspace URI
        if not project_id and workspace_uris:
            for uri in workspace_uris:
                lp = uri_to_local_path(uri)
                if lp and canonical_path_key(lp) in project_by_path:
                    project_id = project_by_path[canonical_path_key(lp)]
                    break

        parent_id = parent_map.get(cid)
        child_ids = sorted(children_map.get(cid, []))
        classification = None
        if parent_id or child_ids or nesting_depth > 0 or agent_name:
            classification = ConversationClassification(
                parent_task_id=parent_id,
                child_task_ids=child_ids,
                nesting_depth=nesting_depth,
                agent_name=agent_name,
            )

        has_brain = (brain_dir / cid).is_dir()
        conversations.append(
            ConversationEntry(
                task_id=cid,
                project_id=project_id,
                title=title,
                updated_at=updated_at,
                content_hash="",  # Computed on pack for speed
                archive_path=f"antigravity/conversations/{cid}.db",
                workspace_uris=workspace_uris,
                step_count=step_count,
                has_brain=has_brain,
                classification=classification,
            )
        )

    return conversations, summaries_db_str, agyhub_pb_str


def _discover_skills(config_dir: Path, gemini_home: Path) -> list[OptionalContentEntry]:
    skills: list[OptionalContentEntry] = []
    seen_rel: set[str] = set()

    def scan_root(root: Path, prefix: str) -> None:
        if not root.is_dir():
            return
        for skill_md in sorted(root.rglob("SKILL.md")):
            if skill_md.is_symlink():
                continue
            skill_dir = skill_md.parent
            try:
                rel = skill_dir.relative_to(root).as_posix()
            except ValueError:
                continue
            rel_key = f"{prefix}/{rel}"
            if rel_key in seen_rel:
                continue
            seen_rel.add(rel_key)
            _, size_bytes = _dir_size_filtered(skill_dir, plugin_mode=False)
            content_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"skill:{rel_key}"))
            skills.append(
                OptionalContentEntry(
                    content_id=content_id,
                    name=skill_dir.name,
                    source_path=str(skill_dir),
                    relative_path=rel_key,
                    size_bytes=size_bytes,
                )
            )

    scan_root(config_dir / "skills", "config/skills")
    agents_skills = gemini_home.parent / ".agents" / "skills"
    if agents_skills.is_dir():
        scan_root(agents_skills, ".agents/skills")
    return skills


def _discover_plugins(config_dir: Path) -> list[OptionalContentEntry]:
    plugins: list[OptionalContentEntry] = []
    plugins_dir = config_dir / "plugins"
    if not plugins_dir.is_dir():
        return plugins

    registered: set[str] = set()
    cfg_path = config_dir / "config.json"
    if cfg_path.is_file():
        try:
            cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
            if isinstance(cfg.get("plugins"), dict):
                registered = set(cfg["plugins"].keys())
        except Exception:
            pass

    for entry in sorted(plugins_dir.iterdir()):
        if not entry.is_dir() or entry.is_symlink():
            continue
        name = entry.name
        has_manifest = (
            (entry / "plugin.json").is_file()
            or (entry / ".claude-plugin" / "plugin.json").is_file()
            or (entry / "manifest.json").is_file()
            or (entry / "mcp_config.json").is_file()
            or (entry / "skills").is_dir()
            or name in registered
        )
        if not has_manifest:
            continue
        _, size_bytes = _dir_size_filtered(entry, plugin_mode=True)
        content_id = str(uuid.uuid5(uuid.NAMESPACE_URL, f"plugin:{name}"))
        plugins.append(
            OptionalContentEntry(
                content_id=content_id,
                name=name,
                source_path=str(entry),
                relative_path=f"config/plugins/{name}",
                size_bytes=size_bytes,
            )
        )
    return plugins


def _discover_generated_images(agy_dir: Path) -> list[OptionalContentEntry]:
    images: list[OptionalContentEntry] = []
    brain_dir = agy_dir / "brain"
    if not brain_dir.is_dir():
        return images
    for conv_dir in sorted(brain_dir.iterdir()):
        if not conv_dir.is_dir() or conv_dir.is_symlink():
            continue
        cid = conv_dir.name
        for child in sorted(conv_dir.iterdir()):
            if child.is_symlink() or not child.is_file():
                continue
            if child.suffix.lower() not in IMAGE_EXTENSIONS:
                continue
            try:
                sz = child.stat().st_size
            except OSError:
                continue
            rel = f"brain/{cid}/{child.name}"
            images.append(
                OptionalContentEntry(
                    content_id=str(uuid.uuid5(uuid.NAMESPACE_URL, f"image:{rel}")),
                    name=child.name,
                    source_path=str(child),
                    relative_path=rel,
                    size_bytes=sz,
                    conversation_id=cid,
                )
            )
    return images


def discover_antigravity(override_home: Optional[str] = None) -> AntigravityInventory:
    gemini_home = resolve_gemini_home(override_home)
    agy_dir = gemini_home / "antigravity"
    config_dir = gemini_home / "config"
    if not agy_dir.is_dir() and not config_dir.is_dir():
        raise RehomeError(
            "antigravity_not_found",
            f"Neither antigravity/ nor config/ exists under {gemini_home}",
        )

    warnings: list[str] = []
    projects = _discover_projects(config_dir, warnings)
    conversations, summaries_db, agyhub_pb = _discover_conversations(agy_dir, projects, warnings)
    skills = _discover_skills(config_dir, gemini_home)
    plugins = _discover_plugins(config_dir)
    generated_images = _discover_generated_images(agy_dir)
    mcp_config = config_dir / "mcp_config.json"

    counts = ContentCounts(
        projects=len([p for p in projects if not p.is_sidecar_only]),
        project_files=0,
        conversations=len(conversations),
        skills=len(skills),
        plugins=len(plugins),
        generated_images=len(generated_images),
        sqlite_threads=len(conversations),
    )

    return AntigravityInventory(
        gemini_home=str(gemini_home),
        antigravity_dir=str(agy_dir),
        config_dir=str(config_dir),
        source_os=current_source_os(),
        source_arch=platform.machine().lower() or "unknown",
        source_device_id="00000000-0000-0000-0000-000000000000",
        counts=counts,
        projects=projects,
        conversations=conversations,
        summaries_db_path=summaries_db,
        agyhub_proto_path=agyhub_pb,
        mcp_config_path=str(mcp_config) if mcp_config.is_file() else None,
        skills=skills,
        plugins=plugins,
        generated_images=generated_images,
        warnings=warnings,
    )
