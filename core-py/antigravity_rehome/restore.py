"""Transactional restore, SQLite+FTS5+Protobuf merge, verification, and rollback for Antigravity ReHome."""

from __future__ import annotations

import base64
import datetime as dt
import json
import os
import shutil
import sqlite3
import subprocess
import uuid
from pathlib import Path
from typing import Any, Optional

from .models import (
    RehomeError,
    RestoreOptions,
    RestorePlan,
    RestoreReport,
    RollbackReport,
    VerificationReport,
)
from .package import inspect_package, inspect_package_metadata_fast, sha256_file
from .paths import PathRewriter, local_path_to_uri, uri_to_local_path
from .protobuf_wire import inline_proto_media, merge_agyhub_summaries, parse_agyhub_summaries, rewrite_proto_bytes
from .v2_archive import UnifiedPackageReader

# Exact DDL observed in Antigravity's conversation_summaries.db
SUMMARIES_SCHEMA_DDL = """
CREATE TABLE IF NOT EXISTS `conversation_summaries` (
    `conversation_id` text,
    `title` text NOT NULL DEFAULT "",
    `preview` text NOT NULL DEFAULT "",
    `step_count` integer NOT NULL DEFAULT 0,
    `last_modified_time` datetime NOT NULL,
    `workspace_uris` text NOT NULL,
    `status` text NOT NULL DEFAULT "",
    `source` text NOT NULL DEFAULT "",
    `project_id` text NOT NULL DEFAULT "",
    `agent_name` text NOT NULL DEFAULT "",
    `parent_conversation_id` text NOT NULL DEFAULT "",
    `nesting_depth` integer NOT NULL DEFAULT 0,
    `battle_id` text NOT NULL DEFAULT "",
    `winning_conversation_id` text NOT NULL DEFAULT "",
    `not_fully_idle` numeric NOT NULL DEFAULT false,
    `killed` numeric NOT NULL DEFAULT false,
    `last_user_input_time` datetime NOT NULL,
    `last_user_input_step_index` integer NOT NULL DEFAULT -1,
    `app_data_dir` text NOT NULL DEFAULT "",
    `raw_summary` blob,
    `group_id` text NOT NULL DEFAULT "",
    PRIMARY KEY (`conversation_id`)
);
CREATE INDEX IF NOT EXISTS `idx_conversation_summaries_last_user_input_time`
    ON `conversation_summaries`(`last_user_input_time`);
CREATE INDEX IF NOT EXISTS `idx_conversation_summaries_last_modified_time`
    ON `conversation_summaries`(`last_modified_time`);
CREATE TABLE IF NOT EXISTS search_schema_version (version INTEGER PRIMARY KEY);
CREATE VIRTUAL TABLE IF NOT EXISTS conversations_fts USING fts5(
    conversation_id UNINDEXED,
    chunk_index UNINDEXED,
    chunk_first_step UNINDEXED,
    chunk_last_step UNINDEXED,
    last_modified_time UNINDEXED,
    step_count UNINDEXED,
    last_step_created_at UNINDEXED,
    archived UNINDEXED,
    user_step_byte_offsets UNINDEXED,
    agent_step_byte_offsets UNINDEXED,
    title,
    workspace,
    project,
    user_body,
    agent_body,
    tokenize = 'unicode61 remove_diacritics 2',
    prefix = '1 2 3'
);
CREATE TABLE IF NOT EXISTS conversation_parents (
    conversation_id TEXT PRIMARY KEY,
    parent_id TEXT NOT NULL
) WITHOUT ROWID;
"""

TEXT_REWRITE_EXTENSIONS = {".md", ".json", ".pbtxt", ".txt", ".jsonl"}


def _now_iso() -> str:
    return dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _is_antigravity_running() -> bool:
    try:
        if os.name == "nt":
            out = subprocess.check_output(
                ["tasklist", "/FI", "IMAGENAME eq Antigravity.exe"],
                text=True,
                stderr=subprocess.DEVNULL,
            )
            return "Antigravity.exe" in out
        out = subprocess.check_output(["pgrep", "-i", "Antigravity"], text=True, stderr=subprocess.DEVNULL)
        return bool(out.strip())
    except Exception:
        return False


class _TransactionJournal:
    def __init__(self, backup_root: Path, plan: RestorePlan):
        self.transaction_id = str(uuid.uuid4())
        self.tx_dir = backup_root / f"tx-{self.transaction_id}"
        self.files_dir = self.tx_dir / "files"
        self.journal_path = self.tx_dir / "journal.json"
        self.tx_dir.mkdir(parents=True, exist_ok=True)
        self.files_dir.mkdir(parents=True, exist_ok=True)
        self.status = "prepared"
        self.recorded: dict[str, dict[str, Any]] = {}  # target_path -> {existed, backup_rel}
        self.plan = plan
        self._flush()

    def _flush(self) -> None:
        payload = {
            "transaction_id": self.transaction_id,
            "package_id": self.plan.package_id,
            "created_at": _now_iso(),
            "status": self.status,
            "target_gemini_home": self.plan.target_gemini_home,
            "projects_root": self.plan.projects_root,
            "mutations": self.recorded,
        }
        tmp = self.journal_path.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
        tmp.replace(self.journal_path)

    def set_status(self, status: str) -> None:
        self.status = status
        self._flush()

    def snapshot_before_write(self, target: Path) -> None:
        key = str(target)
        if key in self.recorded:
            return
        if target.exists() and target.is_file():
            b_name = f"{len(self.recorded):06d}-{target.name}"
            b_path = self.files_dir / b_name
            shutil.copy2(target, b_path)
            self.recorded[key] = {"existed": True, "backup_file": str(b_path)}
        else:
            self.recorded[key] = {"existed": False, "backup_file": None}
        # Also record SQLite WAL/SHM companions if target is a .db
        if target.suffix == ".db":
            for suffix in ("-wal", "-shm"):
                comp = Path(f"{target}{suffix}")
                comp_key = str(comp)
                if comp_key not in self.recorded:
                    if comp.exists() and comp.is_file():
                        b_name = f"{len(self.recorded):06d}-{comp.name}"
                        b_path = self.files_dir / b_name
                        shutil.copy2(comp, b_path)
                        self.recorded[comp_key] = {"existed": True, "backup_file": str(b_path)}
                    else:
                        self.recorded[comp_key] = {"existed": False, "backup_file": None}
        self._flush()


def _rollback_from_journal(journal_path: Path) -> RollbackReport:
    data = json.loads(journal_path.read_text(encoding="utf-8"))
    tx_id = data["transaction_id"]
    mutations: dict[str, dict[str, Any]] = data.get("mutations", {})
    restored_files = 0
    removed_files = 0

    for target_str, info in reversed(list(mutations.items())):
        target = Path(target_str)
        if info.get("existed"):
            b_path = Path(info["backup_file"])
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(b_path, target)
            restored_files += 1
        else:
            if target.exists():
                target.unlink()
                removed_files += 1

    data["status"] = "rolled_back"
    data["rolled_back_at"] = _now_iso()
    journal_path.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    return RollbackReport(
        transaction_id=tx_id,
        completed_at=_now_iso(),
        restored_files=restored_files,
        removed_files=removed_files,
        success=True,
    )


def rollback(backup_root: str, transaction_id: str) -> RollbackReport:
    jp = Path(backup_root) / f"tx-{transaction_id}" / "journal.json"
    if not jp.is_file():
        raise RehomeError("rollback_failed", f"transaction journal not found: {jp}")
    return _rollback_from_journal(jp)


def _rewrite_conversation_db(db_path: Path, rewriter: PathRewriter, media_cas: Optional[dict[str, bytes]] = None) -> int:
    """Re-inline media_cas and rewrite Protobuf BLOB columns in a restored conversation SQLite DB."""
    if rewriter.is_noop and not media_cas:
        return 0
    rewritten_count = 0
    conn = sqlite3.connect(str(db_path))
    try:
        cur = conn.cursor()

        # 1. trajectory_metadata_blob
        if not rewriter.is_noop:
            cur.execute("SELECT id, data FROM trajectory_metadata_blob WHERE data IS NOT NULL")
            updates = []
            for row_id, blob in cur.fetchall():
                new_blob, changed = rewrite_proto_bytes(bytes(blob), rewriter)
                if changed:
                    updates.append((new_blob, row_id))
                    rewritten_count += 1
            if updates:
                cur.executemany("UPDATE trajectory_metadata_blob SET data = ? WHERE id = ?", updates)

        # 2. steps table BLOB columns
        step_cols = ["metadata", "error_details", "permissions", "task_details", "render_info", "step_payload"]
        cur.execute(f"SELECT idx, {', '.join(step_cols)} FROM steps")
        for row in cur.fetchall():
            idx = row[0]
            col_updates: dict[str, bytes] = {}
            for col_name, blob in zip(step_cols, row[1:]):
                if blob is None:
                    continue
                cur_bytes = bytes(blob)
                changed = False
                if col_name in ("metadata", "render_info", "step_payload") and media_cas:
                    cur_bytes, inlined = inline_proto_media(cur_bytes, media_cas)
                    changed = changed or inlined
                if not rewriter.is_noop:
                    cur_bytes, rw_ch = rewrite_proto_bytes(cur_bytes, rewriter)
                    changed = changed or rw_ch
                if changed:
                    col_updates[col_name] = cur_bytes
                    rewritten_count += 1
            if col_updates:
                set_clause = ", ".join(f"{c} = ?" for c in col_updates.keys())
                cur.execute(
                    f"UPDATE steps SET {set_clause} WHERE idx = ?",
                    list(col_updates.values()) + [idx],
                )

        # 3. gen_metadata, executor_metadata, parent_references, battle_mode_infos
        if not rewriter.is_noop or media_cas:
            for tbl in ("gen_metadata", "executor_metadata", "parent_references", "battle_mode_infos"):
                can_media = bool(media_cas) and tbl in ("gen_metadata", "executor_metadata")
                if rewriter.is_noop and not can_media:
                    continue
                try:
                    cur.execute(f"SELECT idx, data FROM {tbl} WHERE data IS NOT NULL")
                except sqlite3.OperationalError:
                    continue
                tbl_updates = []
                for idx, blob in cur.fetchall():
                    cur_bytes = bytes(blob)
                    changed = False
                    if can_media and media_cas:
                        cur_bytes, inlined = inline_proto_media(cur_bytes, media_cas)
                        changed = changed or inlined
                    if not rewriter.is_noop:
                        cur_bytes, rw_ch = rewrite_proto_bytes(cur_bytes, rewriter)
                        changed = changed or rw_ch
                    if changed:
                        tbl_updates.append((cur_bytes, idx))
                        rewritten_count += 1
                if tbl_updates:
                    if tbl == "gen_metadata":
                        cur.executemany(
                            "UPDATE gen_metadata SET data = ?, size = ? WHERE idx = ?",
                            [(b, len(b), i) for b, i in tbl_updates],
                        )
                    else:
                        cur.executemany(f"UPDATE {tbl} SET data = ? WHERE idx = ?", tbl_updates)

        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        conn.execute("PRAGMA journal_mode = DELETE")
        check = cur.execute("PRAGMA quick_check").fetchone()
        if not check or check[0] != "ok":
            raise RehomeError("restore_failed", f"conversation DB integrity check failed: {db_path}")
    finally:
        conn.close()
    for suffix in ("-wal", "-shm"):
        comp = Path(f"{db_path}{suffix}")
        if comp.exists():
            comp.unlink(missing_ok=True)
    return rewritten_count


def _rewrite_project_config_json(
    raw_bytes: bytes,
    project_targets: dict[str, str],
    rewriter: PathRewriter,
    target_os: str,
) -> bytes:
    data = json.loads(raw_bytes.decode("utf-8"))
    pid = str(data.get("id") or "")
    target_dir = project_targets.get(pid)
    resources = (data.get("projectResources") or {}).get("resources")
    if isinstance(resources, list):
        for res in resources:
            if isinstance(res, dict) and isinstance(res.get("folderUri"), str):
                if target_dir:
                    res["folderUri"] = local_path_to_uri(target_dir, target_os, encode_colon=True)  # type: ignore[arg-type]
                else:
                    res["folderUri"] = rewriter.rewrite_text(res["folderUri"])
    # Also rewrite permission grant path references if any
    encoded = json.dumps(data, ensure_ascii=False, indent=2)
    return encoded.encode("utf-8")


def _rewrite_workspace_uris_json(raw_json: str, rewriter: PathRewriter, project_target_dir: Optional[str], target_os: str) -> str:
    if not raw_json:
        return raw_json
    try:
        uris = json.loads(raw_json)
    except Exception:
        return rewriter.rewrite_text(raw_json)
    if not isinstance(uris, list):
        return raw_json
    new_uris: list[str] = []
    for u in uris:
        if not isinstance(u, str):
            continue
        rewritten = rewriter.rewrite_text(u)
        if rewritten == u and project_target_dir:
            rewritten = local_path_to_uri(project_target_dir, target_os, encode_colon=True)  # type: ignore[arg-type]
        new_uris.append(rewritten)
    return json.dumps(new_uris, ensure_ascii=False)


def _merge_summaries_and_agyhub(
    plan: RestorePlan,
    reader: UnifiedPackageReader,
    active_cids: set[str],
    rewriter: PathRewriter,
    journal: _TransactionJournal,
) -> tuple[int, int]:
    """Merge selected summary rows into conversation_summaries.db and agyhub_summaries_proto.pb."""
    if not reader.has("antigravity/metadata/summaries.json") or not active_cids:
        return 0, 0

    summaries_rows = json.loads(reader.read("antigravity/metadata/summaries.json").decode("utf-8"))
    fts_rows = (
        json.loads(reader.read("antigravity/metadata/fts.json").decode("utf-8"))
        if reader.has("antigravity/metadata/fts.json")
        else []
    )
    parent_rows = (
        json.loads(reader.read("antigravity/metadata/parents.json").decode("utf-8"))
        if reader.has("antigravity/metadata/parents.json")
        else []
    )

    agy_dir = Path(plan.target_gemini_home) / "antigravity"
    agy_dir.mkdir(parents=True, exist_ok=True)
    summaries_db = agy_dir / "conversation_summaries.db"
    agyhub_pb = agy_dir / "agyhub_summaries_proto.pb"

    journal.snapshot_before_write(summaries_db)
    journal.snapshot_before_write(agyhub_pb)

    rewritten_raw_summaries: dict[str, bytes] = {}
    rewritten_blobs = 0
    merged_count = 0

    # Prepare workspace dir-name map for FTS workspace column updates
    dir_name_by_pid = {
        rw.project_id: rw.target_dir_name
        for rw in plan.reference_rewrites
        if rw.project_id and rw.target_dir_name
    }

    conn = sqlite3.connect(str(summaries_db))
    try:
        conn.executescript(SUMMARIES_SCHEMA_DDL)
        cur = conn.cursor()
        cur.execute("INSERT OR IGNORE INTO search_schema_version(version) VALUES (3)")

        cols = [
            "conversation_id",
            "title",
            "preview",
            "step_count",
            "last_modified_time",
            "workspace_uris",
            "status",
            "source",
            "project_id",
            "agent_name",
            "parent_conversation_id",
            "nesting_depth",
            "battle_id",
            "winning_conversation_id",
            "not_fully_idle",
            "killed",
            "last_user_input_time",
            "last_user_input_step_index",
            "app_data_dir",
            "raw_summary",
            "group_id",
        ]
        placeholders = ",".join("?" for _ in cols)
        insert_sql = f"INSERT OR REPLACE INTO conversation_summaries ({','.join(cols)}) VALUES ({placeholders})"

        pid_by_cid: dict[str, str] = {}
        for row in summaries_rows:
            cid = str(row["conversation_id"])
            if cid not in active_cids:
                continue
            pid = str(row.get("project_id") or "")
            pid_by_cid[cid] = pid
            target_proj_dir = plan.project_targets.get(pid)

            raw_blob: Optional[bytes] = None
            raw_arc = row.get("raw_summary_archive_path")
            if raw_arc and reader.has(raw_arc):
                orig_blob = reader.read(raw_arc)
                new_blob, changed = rewrite_proto_bytes(orig_blob, rewriter)
                if changed:
                    rewritten_blobs += 1
                raw_blob = new_blob
                rewritten_raw_summaries[cid] = new_blob

            new_wuris = _rewrite_workspace_uris_json(
                str(row.get("workspace_uris") or ""),
                rewriter,
                target_proj_dir,
                plan.target_os,
            )
            values = [
                cid,
                row.get("title", ""),
                row.get("preview", ""),
                int(row.get("step_count", 0)),
                row.get("last_modified_time", ""),
                new_wuris,
                row.get("status", "CASCADE_RUN_STATUS_IDLE"),
                row.get("source", ""),
                pid,
                row.get("agent_name", ""),
                row.get("parent_conversation_id", ""),
                int(row.get("nesting_depth", 0)),
                row.get("battle_id", ""),
                row.get("winning_conversation_id", ""),
                int(bool(row.get("not_fully_idle", False))),
                int(bool(row.get("killed", False))),
                row.get("last_user_input_time", ""),
                int(row.get("last_user_input_step_index", -1)),
                row.get("app_data_dir", "antigravity"),
                raw_blob,
                row.get("group_id", ""),
            ]
            cur.execute(insert_sql, values)
            merged_count += 1

        # Merge FTS5 rows
        if fts_rows:
            fts_cids = sorted({str(r["conversation_id"]) for r in fts_rows if str(r["conversation_id"]) in active_cids})
            for cid in fts_cids:
                cur.execute("DELETE FROM conversations_fts WHERE conversation_id = ?", (cid,))
            fts_cols = [
                "conversation_id",
                "chunk_index",
                "chunk_first_step",
                "chunk_last_step",
                "last_modified_time",
                "step_count",
                "last_step_created_at",
                "archived",
                "user_step_byte_offsets",
                "agent_step_byte_offsets",
                "title",
                "workspace",
                "project",
                "user_body",
                "agent_body",
            ]
            fts_sql = f"INSERT INTO conversations_fts ({','.join(fts_cols)}) VALUES ({','.join('?' for _ in fts_cols)})"
            for r in fts_rows:
                cid = str(r["conversation_id"])
                if cid not in active_cids:
                    continue
                ws_val = r.get("workspace", "")
                if ws_val and pid_by_cid.get(cid) in dir_name_by_pid:
                    ws_val = dir_name_by_pid[pid_by_cid[cid]]
                def _decode_fts_val(val: Any) -> Any:
                    if isinstance(val, dict) and "__bytes_b64__" in val:
                        return base64.b64decode(val["__bytes_b64__"])
                    return val

                cur.execute(
                    fts_sql,
                    [
                        cid,
                        r.get("chunk_index", 0),
                        r.get("chunk_first_step", 0),
                        r.get("chunk_last_step", 0),
                        r.get("last_modified_time", 0),
                        r.get("step_count", 0),
                        r.get("last_step_created_at", 0),
                        r.get("archived", 0),
                        _decode_fts_val(r.get("user_step_byte_offsets", "")),
                        _decode_fts_val(r.get("agent_step_byte_offsets", "")),
                        r.get("title", ""),
                        ws_val,
                        r.get("project", ""),
                        r.get("user_body", ""),
                        r.get("agent_body", ""),
                    ],
                )

        # Merge conversation_parents
        for pr in parent_rows:
            cid = str(pr["conversation_id"])
            pid = str(pr["parent_id"])
            if cid in active_cids or pid in active_cids:
                cur.execute(
                    "INSERT OR REPLACE INTO conversation_parents (conversation_id, parent_id) VALUES (?, ?)",
                    (cid, pid),
                )

        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        conn.execute("PRAGMA journal_mode = DELETE")
        check = cur.execute("PRAGMA quick_check").fetchone()
        if not check or check[0] != "ok":
            raise RehomeError("restore_failed", "conversation_summaries.db integrity check failed")
    finally:
        conn.close()
    for suffix in ("-wal", "-shm"):
        comp = Path(f"{summaries_db}{suffix}")
        if comp.exists():
            comp.unlink(missing_ok=True)

    # Merge agyhub_summaries_proto.pb
    existing_pb = agyhub_pb.read_bytes() if agyhub_pb.is_file() else b""
    merged_pb = merge_agyhub_summaries(existing_pb, rewritten_raw_summaries)
    tmp_pb = agyhub_pb.with_suffix(".pb.tmp")
    tmp_pb.write_bytes(merged_pb)
    tmp_pb.replace(agyhub_pb)

    return merged_count, rewritten_blobs


def _merge_plugins_config_json(
    plan: RestorePlan,
    reader: UnifiedPackageReader,
    journal: _TransactionJournal,
) -> None:
    if not reader.has("antigravity/metadata/plugins_config.json"):
        return
    imported = json.loads(reader.read("antigravity/metadata/plugins_config.json").decode("utf-8"))
    if not isinstance(imported, dict) or not imported:
        return
    cfg_path = Path(plan.target_gemini_home) / "config" / "config.json"
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    journal.snapshot_before_write(cfg_path)

    existing: dict[str, Any] = {}
    if cfg_path.is_file():
        try:
            existing = json.loads(cfg_path.read_text(encoding="utf-8"))
        except Exception:
            existing = {}
    plugins_map = existing.setdefault("plugins", {})
    if isinstance(plugins_map, dict):
        for name, entry in imported.items():
            plugins_map[name] = entry
    tmp = cfg_path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(existing, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(cfg_path)


def _verify_restore(
    plan: RestorePlan,
    active_cids: set[str],
    rewriter: PathRewriter,
) -> VerificationReport:
    verified = inspect_package_metadata_fast(plan.package_path)
    pkg_ok = verified.checksum_valid and verified.archive_hash.lower() == plan.archive_hash.lower()
    forbidden_absent = verified.forbidden_files_total == 0

    files_ok = True
    project_files_ok = True
    project_configs_ok = True

    with UnifiedPackageReader(plan.package_path) as reader:
        expected_hashes = {k: v[0] for k, v in reader.entry_metadata_map().items()}

    for op in plan.operations:
        target = Path(op.target)
        if op.action == "preserve":
            if op.expected_previous_hash and (
                not target.is_file() or sha256_file(target).lower() != op.expected_previous_hash.lower()
            ):
                files_ok = False
            continue
        if op.action not in ("add", "update", "unchanged"):
            continue
        if not target.is_file():
            files_ok = False
            if op.category == "project_file":
                project_files_ok = False
            elif op.category == "project_config":
                project_configs_ok = False
            continue
        # Plain unmodified files must match exact package SHA-256
        if op.category == "project_file":
            if sha256_file(target).lower() != expected_hashes[op.package_source]:
                project_files_ok = False
                files_ok = False
        elif op.category == "project_config":
            try:
                cfg = json.loads(target.read_text(encoding="utf-8"))
                pid = str(cfg.get("id") or "")
                if pid in plan.project_targets:
                    expected_uri = local_path_to_uri(plan.project_targets[pid], plan.target_os, encode_colon=True)
                    uris = [
                        r.get("folderUri")
                        for r in (cfg.get("projectResources") or {}).get("resources", [])
                        if isinstance(r, dict)
                    ]
                    if expected_uri not in uris:
                        project_configs_ok = False
            except Exception:
                project_configs_ok = False

    # Verify restored conversation SQLite DBs
    conversations_ok = True
    path_mapping_ok = True
    for conv in plan.conversations:
        if conv.task_id not in active_cids:
            continue
        db_p = Path(conv.target_db)
        if not db_p.is_file():
            conversations_ok = False
            continue
        try:
            conn = sqlite3.connect(f"file:{db_p}?mode=ro&immutable=1", uri=True)
            check = conn.execute("PRAGMA quick_check").fetchone()
            if not check or check[0] != "ok":
                conversations_ok = False
            # Verify no unrewritten migrated source project URI remains in trajectory_metadata_blob
            for (blob,) in conn.execute("SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL"):
                if not rewriter.is_noop and rewriter.may_match_bytes(bytes(blob)):
                    # Check if rewriting again would still change anything
                    _, still_changes = rewrite_proto_bytes(bytes(blob), rewriter)
                    if still_changes:
                        path_mapping_ok = False
            conn.close()
        except Exception:
            conversations_ok = False

    # Verify conversation_summaries.db and agyhub_summaries_proto.pb
    summaries_ok = True
    agyhub_ok = True
    agy_dir = Path(plan.target_gemini_home) / "antigravity"
    if active_cids:
        sdb = agy_dir / "conversation_summaries.db"
        if sdb.is_file():
            try:
                conn = sqlite3.connect(f"file:{sdb}?mode=ro&immutable=1", uri=True)
                check = conn.execute("PRAGMA quick_check").fetchone()
                if not check or check[0] != "ok":
                    summaries_ok = False
                cur = conn.cursor()
                cur.execute("SELECT conversation_id, workspace_uris, raw_summary FROM conversation_summaries")
                found = {r[0]: (r[1], r[2]) for r in cur.fetchall()}
                for cid in active_cids:
                    if cid in found:
                        wuris, raw_b = found[cid]
                        if not rewriter.is_noop and wuris and rewriter.rewrite_text(wuris) != wuris:
                            path_mapping_ok = False
                        if raw_b and not rewriter.is_noop:
                            _, still_changes = rewrite_proto_bytes(bytes(raw_b), rewriter)
                            if still_changes:
                                path_mapping_ok = False
                conn.close()
            except Exception:
                summaries_ok = False

        pb_p = agy_dir / "agyhub_summaries_proto.pb"
        if pb_p.is_file():
            try:
                entries = parse_agyhub_summaries(pb_p.read_bytes())
                pb_ids = {cid for cid, _ in entries}
                for cid, raw_b in entries:
                    if cid in active_cids and raw_b and not rewriter.is_noop:
                        _, still_changes = rewrite_proto_bytes(raw_b, rewriter)
                        if still_changes:
                            path_mapping_ok = False
                if not pb_ids:
                    agyhub_ok = False
            except Exception:
                agyhub_ok = False

    return VerificationReport(
        package_checksum_valid=pkg_ok,
        files_valid=files_ok,
        conversations_valid=conversations_ok,
        summaries_db_valid=summaries_ok,
        agyhub_proto_valid=agyhub_ok,
        path_mapping_valid=path_mapping_ok,
        forbidden_files_absent=forbidden_absent,
        project_files_valid=project_files_ok,
        project_configs_valid=project_configs_ok,
    )


def apply_restore(plan: RestorePlan, options: RestoreOptions) -> RestoreReport:
    if not options.antigravity_closed_confirmed:
        raise RehomeError(
            "antigravity_running",
            "restore requires confirmation that Antigravity Desktop has been completely closed",
        )
    if not options.skip_process_check and _is_antigravity_running():
        raise RehomeError(
            "antigravity_running",
            "Antigravity appears to still be running; quit Antigravity completely before restoring",
        )
    if plan.conflict_count > 0 or any(op.action == "conflict" for op in plan.operations):
        raise RehomeError("project_conflict", "restore plan contains unresolved file conflicts")

    verified = inspect_package(plan.package_path)
    if not verified.checksum_valid or verified.archive_hash.lower() != plan.archive_hash.lower():
        raise RehomeError("package_invalid", "package integrity changed before restore")
    if verified.forbidden_files_total > 0:
        raise RehomeError("package_invalid", "package contains forbidden files")

    backup_root = Path(options.backup_root).resolve()
    journal = _TransactionJournal(backup_root, plan)

    rewriter = PathRewriter(
        [(rw.source_path, rw.target_path) for rw in plan.reference_rewrites],
        target_os=plan.target_os,
    )

    try:
        journal.set_status("applying")
        restored_files = 0
        restored_bytes = 0
        rewritten_blobs = 0
        active_cids: set[str] = {
            c.task_id for c in plan.conversations if c.action in ("import", "update")
        }

        with UnifiedPackageReader(plan.package_path) as reader:
            media_cas = reader.load_media_cas()
            # 1. Restore planned files
            for op in plan.operations:
                if op.action not in ("add", "update"):
                    continue
                target = Path(op.target)
                target.parent.mkdir(parents=True, exist_ok=True)
                journal.snapshot_before_write(target)

                raw_data = reader.read(op.package_source)
                if op.category == "project_config":
                    final_data = _rewrite_project_config_json(
                        raw_data, plan.project_targets, rewriter, plan.target_os
                    )
                    target.write_bytes(final_data)
                    restored_bytes += len(final_data)
                elif op.category in ("brain_file", "companion_file", "plugin_file", "config_file") and (
                    target.suffix.lower() in TEXT_REWRITE_EXTENSIONS
                ):
                    if not rewriter.is_noop and rewriter.may_match_bytes(raw_data):
                        try:
                            text = raw_data.decode("utf-8")
                            rewritten_text = rewriter.rewrite_text(text)
                            final_data = rewritten_text.encode("utf-8")
                        except UnicodeDecodeError:
                            final_data = raw_data
                    else:
                        final_data = raw_data
                    target.write_bytes(final_data)
                    restored_bytes += len(final_data)
                else:
                    target.write_bytes(raw_data)
                    restored_bytes += len(raw_data)

                # If this is a conversation SQLite DB, remove any stale WAL/SHM and rewrite Protobuf BLOBs
                if op.category == "conversation_db":
                    for suffix in ("-wal", "-shm"):
                        comp = Path(f"{target}{suffix}")
                        if comp.exists():
                            comp.unlink()
                    rewritten_blobs += _rewrite_conversation_db(target, rewriter, media_cas)

                restored_files += 1

            # 2. Merge conversation_summaries.db and agyhub_summaries_proto.pb
            merged_convs, summary_blobs = _merge_summaries_and_agyhub(
                plan, reader, active_cids, rewriter, journal
            )
            rewritten_blobs += summary_blobs

            # 3. Merge migrated plugins into target config/config.json
            _merge_plugins_config_json(plan, reader, journal)

        journal.set_status("verifying")
        verification = _verify_restore(plan, active_cids, rewriter)
        if not verification.all_passed:
            raise RehomeError(
                "restore_failed",
                f"post-restore verification failed: {verification}",
            )

        journal.set_status("committed")
        return RestoreReport(
            transaction_id=journal.transaction_id,
            package_id=plan.package_id,
            completed_at=_now_iso(),
            restored_files=restored_files,
            restored_bytes=restored_bytes,
            merged_conversations=merged_convs,
            rewritten_protobuf_blobs=rewritten_blobs,
            verification=verification,
        )
    except Exception as exc:
        journal.set_status("rolling_back")
        try:
            _rollback_from_journal(journal.journal_path)
        except Exception as rb_exc:
            journal.set_status("rollback_failed")
            raise RehomeError(
                "rollback_failed",
                f"restore failed ({exc}); automatic rollback also failed ({rb_exc})",
            ) from exc
        if isinstance(exc, RehomeError):
            raise
        raise RehomeError("restore_failed", str(exc)) from exc
