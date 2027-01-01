use crate::core::{
    error::{ErrorCode, RehomeError},
    models::{PlannedOperation, RegistrationStatus, RestorePlan, SourceOs},
    paths::{local_path_to_uri, normal_project_path, PathRewriter},
    planner::{AGYHUB_PROTO_OPERATION, PLUGINS_CONFIG_SOURCE, SUMMARIES_METADATA_SOURCE},
    protobuf_wire::{inline_proto_media, merge_agyhub_summaries, rewrite_proto_bytes},
    stable_fs::PinnedParent,
    v2_archive::V2EntryReader,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rusqlite::{params, types::Value as SqlValue, Connection};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs, io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::NamedTempFile;
use uuid::Uuid;
use zip::ZipArchive;

pub const SUMMARIES_SCHEMA_DDL: &str = r#"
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
"#;

pub(crate) fn validate_restore_target(root: &Path, target: &Path) -> Result<(), RehomeError> {
    validate_restore_target_ancestry(root, target)?;
    if let Ok(meta) = fs::symlink_metadata(target) {
        if metadata_is_link_or_reparse(&meta) || !meta.is_file() {
            return Err(restore_failed(format!(
                "restore target is not a regular file: {}",
                target.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_restore_target_ancestry(
    root: &Path,
    target: &Path,
) -> Result<(), RehomeError> {
    if !target.starts_with(root) {
        return Err(restore_failed(format!(
            "restore target escapes planned root: {}",
            target.display()
        )));
    }
    let rel = target
        .strip_prefix(root)
        .map_err(|_| restore_failed("restore target escapes planned root"))?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component);
        if current == target {
            break;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if metadata_is_link_or_reparse(&meta) || !meta.is_dir() {
                    return Err(restore_failed(format!(
                        "restore ancestor is not a regular directory: {}",
                        current.display()
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(restore_failed(format!(
                    "could not inspect restore ancestor {}: {e}",
                    current.display()
                )))
            }
        }
    }
    Ok(())
}

pub(crate) fn apply_file_source_for_transaction(
    root: &Path,
    operation: &PlannedOperation,
    staged_path: &Path,
    _transaction_id: Uuid,
) -> Result<(), RehomeError> {
    validate_restore_target_ancestry(root, &operation.target)?;
    let parent = operation
        .target
        .parent()
        .ok_or_else(|| restore_failed("restore target has no parent"))?;
    fs::create_dir_all(parent)
        .map_err(|e| restore_failed(format!("could not create restore directory: {e}")))?;
    validate_restore_target(root, &operation.target)?;
    let name = operation
        .target
        .file_name()
        .ok_or_else(|| restore_failed("restore target has no file name"))?;
    let pinned = PinnedParent::open(parent)
        .map_err(|e| restore_failed(format!("could not pin restore parent: {e}")))?;
    pinned
        .replace_file(staged_path, name)
        .map_err(|e| restore_failed(format!("could not replace restored file: {e}")))?;
    pinned
        .sync()
        .map_err(|e| restore_failed(format!("could not sync restore directory: {e}")))
}

pub(crate) enum PackagePayloadReader {
    V1Zip(ZipArchive<fs::File>),
    V2Archive(V2EntryReader),
}

impl PackagePayloadReader {
    pub(crate) fn read_optional(&mut self, name: &str) -> Result<Option<Vec<u8>>, RehomeError> {
        match self {
            PackagePayloadReader::V1Zip(zip) => read_optional_zip_bytes(zip, name),
            PackagePayloadReader::V2Archive(reader) => reader.read_optional(name),
        }
    }
}

fn create_dir_all_long_safe(path: &Path) -> io::Result<()> {
    match fs::create_dir_all(path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => {
            let s = path.to_string_lossy();
            if !s.starts_with(r"\\?\") {
                let norm = s.replace('/', "\\");
                let extended = if let Some(unc) = norm.strip_prefix(r"\\") {
                    format!(r"\\?\UNC\{unc}")
                } else {
                    format!(r"\\?\{norm}")
                };
                fs::create_dir_all(extended)
            } else {
                fs::create_dir_all(path)
            }
        }
        #[cfg(not(windows))]
        Err(e) => Err(e),
    }
}

pub(crate) fn apply_bytes_for_transaction_fast(
    root: &Path,
    operation: &PlannedOperation,
    bytes: &[u8],
) -> Result<(), RehomeError> {
    validate_restore_target_ancestry(root, &operation.target)?;
    let parent = operation
        .target
        .parent()
        .ok_or_else(|| restore_failed("restore target has no parent"))?;
    create_dir_all_long_safe(parent)
        .map_err(|e| restore_failed(format!("could not create restore directory: {e}")))?;
    validate_restore_target(root, &operation.target)?;
    let name = operation
        .target
        .file_name()
        .ok_or_else(|| restore_failed("restore target has no file name"))?;
    let pinned = PinnedParent::open(parent)
        .map_err(|e| restore_failed(format!("could not pin restore parent: {e}")))?;
    pinned
        .replace_bytes_fast(name, bytes)
        .map_err(|e| restore_failed(format!("could not replace restored file: {e}")))
}

pub(crate) fn rewrite_conversation_db(
    db_path: &Path,
    rewriter: &PathRewriter,
    media_cas: &HashMap<String, Vec<u8>>,
) -> Result<u64, RehomeError> {
    let conn = Connection::open(db_path).map_err(|e| {
        restore_failed(format!(
            "could not open restored conversation DB {}: {e}",
            db_path.display()
        ))
    })?;
    let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
    if rewriter.is_noop() && media_cas.is_empty() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;");
        return Ok(0);
    }
    let mut rewritten = 0_u64;

    // Collect all blob updates first, then commit them in ONE single SQLite transaction
    // (avoiding hundreds of per-row autocommit fsyncs!).
    let mut tmb_updates: Vec<(Vec<u8>, String)> = Vec::new();
    if !rewriter.is_noop() {
        if let Ok(mut stmt) =
            conn.prepare("SELECT id, data FROM trajectory_metadata_blob WHERE data IS NOT NULL")
        {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))
            {
                for row in rows.flatten() {
                    let (new_blob, changed) = rewrite_proto_bytes(&row.1, rewriter)?;
                    if changed {
                        tmb_updates.push((new_blob, row.0));
                        rewritten += 1;
                    }
                }
            }
        }
    }

    let cols = [
        "metadata",
        "error_details",
        "permissions",
        "task_details",
        "render_info",
        "step_payload",
    ];
    let mut step_updates: Vec<(i64, Vec<(&str, Vec<u8>)>)> = Vec::new();
    {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT idx, metadata, error_details, permissions, task_details, render_info, step_payload FROM steps",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<Vec<u8>>>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                    r.get::<_, Option<Vec<u8>>>(3)?,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                    r.get::<_, Option<Vec<u8>>>(5)?,
                    r.get::<_, Option<Vec<u8>>>(6)?,
                ))
            }) {
                for row in rows.flatten() {
                    let idx = row.0;
                    let blobs = [row.1, row.2, row.3, row.4, row.5, row.6];
                    let mut changed_cols = Vec::new();
                    for (col_name, maybe_blob) in cols.iter().zip(blobs.into_iter()) {
                        if let Some(blob) = maybe_blob {
                            let (after_inline, inlined) = if !media_cas.is_empty()
                                && matches!(*col_name, "metadata" | "render_info" | "step_payload")
                            {
                                inline_proto_media(&blob, media_cas)?
                            } else {
                                (blob, false)
                            };
                            let (final_blob, path_changed) = if !rewriter.is_noop() {
                                rewrite_proto_bytes(&after_inline, rewriter)?
                            } else {
                                (after_inline, false)
                            };
                            if inlined || path_changed {
                                changed_cols.push((*col_name, final_blob));
                                rewritten += 1;
                            }
                        }
                    }
                    if !changed_cols.is_empty() {
                        step_updates.push((idx, changed_cols));
                    }
                }
            }
        }
    }

    let aux_tables = [
        "gen_metadata",
        "executor_metadata",
        "parent_references",
        "battle_mode_infos",
    ];
    let mut aux_updates: Vec<(&str, Vec<(Vec<u8>, i64)>)> = Vec::new();
    if !rewriter.is_noop() || !media_cas.is_empty() {
        for tbl in aux_tables {
            let can_have_media =
                !media_cas.is_empty() && matches!(tbl, "gen_metadata" | "executor_metadata");
            if rewriter.is_noop() && !can_have_media {
                continue;
            }
            let mut updates: Vec<(Vec<u8>, i64)> = Vec::new();
            if let Ok(mut stmt) = conn.prepare(&format!("SELECT idx, data FROM {tbl} WHERE data IS NOT NULL")) {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))) {
                    for row in rows.flatten() {
                        let (after_inline, inlined) = if can_have_media {
                            inline_proto_media(&row.1, media_cas)?
                        } else {
                            (row.1, false)
                        };
                        let (final_blob, path_changed) = if !rewriter.is_noop() {
                            rewrite_proto_bytes(&after_inline, rewriter)?
                        } else {
                            (after_inline, false)
                        };
                        if inlined || path_changed {
                            updates.push((final_blob, row.0));
                            rewritten += 1;
                        }
                    }
                }
            }
            if !updates.is_empty() {
                aux_updates.push((tbl, updates));
            }
        }
    }

    if rewritten > 0 {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| restore_failed(format!("could not start conversation DB transaction: {e}")))?;
        if !tmb_updates.is_empty() {
            let mut stmt = tx
                .prepare("UPDATE trajectory_metadata_blob SET data = ?1 WHERE id = ?2")
                .map_err(|e| restore_failed(format!("could not prepare tmb update: {e}")))?;
            for (blob, id) in tmb_updates {
                stmt.execute(params![blob, id]).map_err(|e| {
                    restore_failed(format!("could not update trajectory_metadata_blob: {e}"))
                })?;
            }
        }
        for (idx, col_changes) in step_updates {
            for (col_name, blob) in col_changes {
                tx.execute(
                    &format!("UPDATE steps SET {col_name} = ?1 WHERE idx = ?2"),
                    params![blob, idx],
                )
                .map_err(|e| restore_failed(format!("could not update steps.{col_name}: {e}")))?;
            }
        }
        for (tbl, updates) in aux_updates {
            if tbl == "gen_metadata" {
                let mut stmt = tx
                    .prepare("UPDATE gen_metadata SET data = ?1, size = ?2 WHERE idx = ?3")
                    .map_err(|e| restore_failed(format!("could not prepare gen_metadata update: {e}")))?;
                for (blob, idx) in updates {
                    stmt.execute(params![blob, blob.len() as i64, idx])
                        .map_err(|e| restore_failed(format!("could not update gen_metadata: {e}")))?;
                }
            } else {
                let mut stmt = tx
                    .prepare(&format!("UPDATE {tbl} SET data = ?1 WHERE idx = ?2"))
                    .map_err(|e| restore_failed(format!("could not prepare {tbl} update: {e}")))?;
                for (blob, idx) in updates {
                    stmt.execute(params![blob, idx])
                        .map_err(|e| restore_failed(format!("could not update {tbl}: {e}")))?;
                }
            }
        }
        tx.commit()
            .map_err(|e| restore_failed(format!("could not commit conversation DB rewrite: {e}")))?;
    }

    // Fold any WAL journal back into the main .db file so verification & rollback never see stray -wal/-shm sidecars.
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;");
    Ok(rewritten)
}

pub(crate) fn rewrite_project_config_json(
    raw_bytes: &[u8],
    project_targets: &BTreeMap<Uuid, PathBuf>,
    rewriter: &PathRewriter,
    target_os: SourceOs,
) -> Result<Vec<u8>, RehomeError> {
    let mut val: Value = serde_json::from_slice(raw_bytes)
        .map_err(|e| restore_failed(format!("invalid project config JSON: {e}")))?;
    let pid = val
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let target_dir = pid.and_then(|id| project_targets.get(&id));

    if let Some(resources) = val
        .pointer_mut("/projectResources/resources")
        .and_then(Value::as_array_mut)
    {
        for res in resources {
            if let Some(obj) = res.as_object_mut() {
                if let Some(Value::String(uri)) = obj.get("folderUri") {
                    let next_uri = if let Some(dir) = target_dir {
                        let norm = normal_project_path(dir)
                            .unwrap_or_else(|_| dir.to_string_lossy().into_owned());
                        local_path_to_uri(&norm, target_os, true)
                    } else {
                        rewriter.rewrite_text(uri)
                    };
                    obj.insert("folderUri".to_owned(), Value::String(next_uri));
                }
            }
        }
    }

    serde_json::to_vec_pretty(&val)
        .map_err(|e| restore_failed(format!("could not serialize project config JSON: {e}")))
}

fn rewrite_workspace_uris_json(
    raw_json: &str,
    rewriter: &PathRewriter,
    project_target_dir: Option<&PathBuf>,
    target_os: SourceOs,
) -> String {
    if raw_json.is_empty() {
        return String::new();
    }
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw_json) else {
        return rewriter.rewrite_text(raw_json);
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(u) = item.as_str() {
            let mut next = rewriter.rewrite_text(u);
            if next == u {
                if let Some(dir) = project_target_dir {
                    let norm = normal_project_path(dir)
                        .unwrap_or_else(|_| dir.to_string_lossy().into_owned());
                    next = local_path_to_uri(&norm, target_os, true);
                }
            }
            out.push(Value::String(next));
        }
    }
    serde_json::to_string(&Value::Array(out)).unwrap_or_else(|_| raw_json.to_owned())
}

pub(crate) fn merge_summaries_and_agyhub(
    plan: &RestorePlan,
    reader: &mut PackagePayloadReader,
    active_cids: &HashSet<Uuid>,
    rewriter: &PathRewriter,
    mut record_mutation: impl FnMut(&Path) -> Result<(), RehomeError>,
) -> Result<(usize, u64), RehomeError> {
    if active_cids.is_empty() {
        return Ok((0, 0));
    }
    let Some(summaries_bytes) = reader.read_optional(SUMMARIES_METADATA_SOURCE)? else {
        return Ok((0, 0));
    };
    let summaries_rows: Vec<Value> = serde_json::from_slice(&summaries_bytes)
        .map_err(|e| restore_failed(format!("invalid summaries.json: {e}")))?;
    let fts_rows: Vec<Value> = reader
        .read_optional("antigravity/metadata/fts.json")?
        .map(|b| serde_json::from_slice(&b))
        .transpose()
        .map_err(|e| restore_failed(format!("invalid fts.json: {e}")))?
        .unwrap_or_default();
    let parent_rows: Vec<Value> = reader
        .read_optional("antigravity/metadata/parents.json")?
        .map(|b| serde_json::from_slice(&b))
        .transpose()
        .map_err(|e| restore_failed(format!("invalid parents.json: {e}")))?
        .unwrap_or_default();

    let agy_dir = plan.target_gemini_home.join("antigravity");
    fs::create_dir_all(&agy_dir)
        .map_err(|e| restore_failed(format!("could not create antigravity dir: {e}")))?;
    let sdb_path = agy_dir.join("conversation_summaries.db");
    let pb_path = agy_dir.join("agyhub_summaries_proto.pb");

    let active_strings: HashSet<String> = active_cids.iter().map(Uuid::to_string).collect();
    let dir_name_by_pid: HashMap<String, String> = plan
        .reference_rewrites
        .iter()
        .filter_map(|rw| Some((rw.project_id?.to_string(), rw.target_dir_name.clone()?)))
        .collect();

    let mut rewritten_raw_summaries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut rewritten_blobs = 0_u64;
    let mut merged_count = 0_usize;
    let mut pid_by_cid: HashMap<String, String> = HashMap::new();

    {
        let conn = Connection::open(&sdb_path).map_err(|e| {
            restore_failed(format!("could not open target conversation_summaries.db: {e}"))
        })?;
        let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
        conn.execute_batch(SUMMARIES_SCHEMA_DDL)
            .map_err(|e| restore_failed(format!("could not initialize summaries schema: {e}")))?;
        let _ = conn.execute("INSERT OR IGNORE INTO search_schema_version(version) VALUES (3)", []);

        // Batch ALL summaries, FTS5 chunks, and parent-link rows in ONE single SQLite transaction!
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| restore_failed(format!("could not begin summaries transaction: {e}")))?;

        {
            let mut summary_stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO conversation_summaries (
                        conversation_id, title, preview, step_count, last_modified_time,
                        workspace_uris, status, source, project_id, agent_name,
                        parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                        not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                        app_data_dir, raw_summary, group_id
                    ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
                )
                .map_err(|e| restore_failed(format!("could not prepare summary insert: {e}")))?;

            for row in &summaries_rows {
                let cid = row
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !active_strings.contains(&cid) {
                    continue;
                }
                let pid_str = row
                    .get("project_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                pid_by_cid.insert(cid.clone(), pid_str.clone());
                let target_proj_dir = Uuid::parse_str(&pid_str)
                    .ok()
                    .and_then(|id| plan.project_targets.get(&id));

                let mut raw_blob: Option<Vec<u8>> = None;
                if let Some(raw_arc) = row.get("raw_summary_archive_path").and_then(Value::as_str) {
                    if let Some(orig) = reader.read_optional(raw_arc)? {
                        let (new_blob, changed) = rewrite_proto_bytes(&orig, rewriter)?;
                        if changed {
                            rewritten_blobs += 1;
                        }
                        rewritten_raw_summaries.insert(cid.clone(), new_blob.clone());
                        raw_blob = Some(new_blob);
                    }
                }

                let wuris = rewrite_workspace_uris_json(
                    row.get("workspace_uris").and_then(Value::as_str).unwrap_or_default(),
                    rewriter,
                    target_proj_dir,
                    plan.target_os,
                );
                summary_stmt
                    .execute(params![
                        cid,
                        json_str(row, "title", ""),
                        json_str(row, "preview", ""),
                        json_i64(row, "step_count", 0),
                        json_str(row, "last_modified_time", ""),
                        wuris,
                        json_str(row, "status", "CASCADE_RUN_STATUS_IDLE"),
                        json_str(row, "source", ""),
                        pid_str,
                        json_str(row, "agent_name", ""),
                        json_str(row, "parent_conversation_id", ""),
                        json_i64(row, "nesting_depth", 0),
                        json_str(row, "battle_id", ""),
                        json_str(row, "winning_conversation_id", ""),
                        json_bool_i64(row, "not_fully_idle"),
                        json_bool_i64(row, "killed"),
                        json_str(row, "last_user_input_time", ""),
                        json_i64(row, "last_user_input_step_index", -1),
                        json_str(row, "app_data_dir", "antigravity"),
                        raw_blob,
                        json_str(row, "group_id", ""),
                    ])
                    .map_err(|e| restore_failed(format!("could not merge summary row {cid}: {e}")))?;
                merged_count += 1;
            }
        }

        if !fts_rows.is_empty() {
            let mut fts_cids: HashSet<String> = HashSet::new();
            for r in &fts_rows {
                if let Some(cid) = r.get("conversation_id").and_then(Value::as_str) {
                    if active_strings.contains(cid) {
                        fts_cids.insert(cid.to_owned());
                    }
                }
            }
            {
                let mut del_stmt = tx
                    .prepare("DELETE FROM conversations_fts WHERE conversation_id = ?1")
                    .map_err(|e| restore_failed(format!("could not prepare FTS delete: {e}")))?;
                for cid in &fts_cids {
                    del_stmt
                        .execute(params![cid])
                        .map_err(|e| restore_failed(format!("could not clear stale FTS rows: {e}")))?;
                }
            }
            {
                let mut ins_stmt = tx
                    .prepare(
                        "INSERT INTO conversations_fts (
                            conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                            last_modified_time, step_count, last_step_created_at, archived,
                            user_step_byte_offsets, agent_step_byte_offsets,
                            title, workspace, project, user_body, agent_body
                        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                    )
                    .map_err(|e| restore_failed(format!("could not prepare FTS insert: {e}")))?;
                for r in &fts_rows {
                    let cid = r
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !active_strings.contains(cid) {
                        continue;
                    }
                    let mut ws_val = json_str(r, "workspace", "").to_owned();
                    if !ws_val.is_empty() {
                        if let Some(pid) = pid_by_cid.get(cid) {
                            if let Some(dir_name) = dir_name_by_pid.get(pid) {
                                ws_val = dir_name.clone();
                            }
                        }
                    }
                    ins_stmt
                        .execute(params![
                            cid,
                            json_i64(r, "chunk_index", 0),
                            json_i64(r, "chunk_first_step", 0),
                            json_i64(r, "chunk_last_step", 0),
                            json_to_sql_value(r.get("last_modified_time")),
                            json_i64(r, "step_count", 0),
                            json_to_sql_value(r.get("last_step_created_at")),
                            json_i64(r, "archived", 0),
                            json_to_sql_value(r.get("user_step_byte_offsets")),
                            json_to_sql_value(r.get("agent_step_byte_offsets")),
                            json_str(r, "title", ""),
                            ws_val,
                            json_str(r, "project", ""),
                            json_str(r, "user_body", ""),
                            json_str(r, "agent_body", ""),
                        ])
                        .map_err(|e| restore_failed(format!("could not insert FTS row: {e}")))?;
                }
            }
        }

        if !parent_rows.is_empty() {
            let mut parent_stmt = tx
                .prepare("INSERT OR REPLACE INTO conversation_parents (conversation_id, parent_id) VALUES (?1, ?2)")
                .map_err(|e| restore_failed(format!("could not prepare parents insert: {e}")))?;
            for pr in &parent_rows {
                let cid = json_str(pr, "conversation_id", "");
                let pid = json_str(pr, "parent_id", "");
                if active_strings.contains(cid) || active_strings.contains(pid) {
                    parent_stmt
                        .execute(params![cid, pid])
                        .map_err(|e| restore_failed(format!("could not merge conversation_parents: {e}")))?;
                }
            }
        }

        tx.commit()
            .map_err(|e| restore_failed(format!("could not commit summaries merge: {e}")))?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode = DELETE;");
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = sdb_path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = fs::remove_file(Path::new(&sidecar));
    }
    record_mutation(&sdb_path)?;

    // Merge agyhub_summaries_proto.pb atomically
    let existing_pb = if pb_path.is_file() {
        fs::read(&pb_path).map_err(|e| {
            restore_failed(format!("could not read target agyhub_summaries_proto.pb: {e}"))
        })?
    } else {
        Vec::new()
    };
    let merged_pb = merge_agyhub_summaries(&existing_pb, &rewritten_raw_summaries)?;
    let mut staged = NamedTempFile::new_in(&agy_dir)
        .map_err(|e| restore_failed(format!("could not stage agyhub_summaries_proto.pb: {e}")))?;
    io::Write::write_all(staged.as_file_mut(), &merged_pb)
        .map_err(|e| restore_failed(format!("could not write staged agyhub_summaries_proto.pb: {e}")))?;
    staged
        .as_file()
        .sync_all()
        .map_err(|e| restore_failed(format!("could not flush agyhub_summaries_proto.pb: {e}")))?;
    let pb_op = plan
        .operations
        .iter()
        .find(|op| op.package_source == AGYHUB_PROTO_OPERATION)
        .ok_or_else(|| restore_failed("missing planned agyhub_summaries_proto.pb operation"))?;
    apply_file_source_for_transaction(&plan.target_gemini_home, pb_op, staged.path(), Uuid::nil())?;
    record_mutation(&pb_path)?;

    Ok((merged_count, rewritten_blobs))
}

pub(crate) fn merge_plugins_config(
    plan: &RestorePlan,
    reader: &mut PackagePayloadReader,
    mut record_mutation: impl FnMut(&Path) -> Result<(), RehomeError>,
) -> Result<(), RehomeError> {
    let Some(raw) = reader.read_optional(PLUGINS_CONFIG_SOURCE)? else {
        return Ok(());
    };
    let imported: Map<String, Value> = serde_json::from_slice(&raw)
        .map_err(|e| restore_failed(format!("invalid plugins_config.json: {e}")))?;
    if imported.is_empty() {
        return Ok(());
    }

    let cfg_dir = plan.target_gemini_home.join("config");
    fs::create_dir_all(&cfg_dir)
        .map_err(|e| restore_failed(format!("could not create config dir: {e}")))?;
    let cfg_path = cfg_dir.join("config.json");

    let mut existing: Value = if cfg_path.is_file() {
        fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| Value::Object(Map::new()))
    } else {
        Value::Object(Map::new())
    };
    let root_obj = existing
        .as_object_mut()
        .ok_or_else(|| restore_failed("target config.json is not a JSON object"))?;
    let plugins_val = root_obj
        .entry("plugins".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(plugins_map) = plugins_val.as_object_mut() {
        for (name, val) in imported {
            plugins_map.insert(name, val);
        }
    }
    let bytes = serde_json::to_vec_pretty(&existing)
        .map_err(|e| restore_failed(format!("could not serialize merged config.json: {e}")))?;
    let mut staged = NamedTempFile::new_in(&cfg_dir)
        .map_err(|e| restore_failed(format!("could not stage config.json: {e}")))?;
    io::Write::write_all(staged.as_file_mut(), &bytes)
        .map_err(|e| restore_failed(format!("could not write staged config.json: {e}")))?;
    staged
        .as_file()
        .sync_all()
        .map_err(|e| restore_failed(format!("could not flush config.json: {e}")))?;

    let cfg_op = plan
        .operations
        .iter()
        .find(|op| op.package_source == PLUGINS_CONFIG_SOURCE)
        .ok_or_else(|| restore_failed("missing planned config.json merge operation"))?;
    apply_file_source_for_transaction(&plan.target_gemini_home, cfg_op, staged.path(), Uuid::nil())?;
    record_mutation(&cfg_path)?;
    Ok(())
}

pub fn register_project_with_detected_cli(
    target_os: SourceOs,
    project: &Path,
) -> RegistrationStatus {
    let candidates = antigravity_cli_candidates(target_os);
    let Some(cmd) = candidates.into_iter().find(|p| p.is_file()) else {
        return match target_os {
            SourceOs::Macos => RegistrationStatus::CommandUnavailable,
            SourceOs::Windows => RegistrationStatus::ManualOpenRequired,
        };
    };
    let Ok(project_str) = normal_project_path(project) else {
        return RegistrationStatus::ManualOpenRequired;
    };
    match Command::new(&cmd).arg(&project_str).spawn() {
        Ok(_) => RegistrationStatus::Registered,
        Err(error) => RegistrationStatus::InvocationFailed {
            message: format!("could not launch {}: {error}", cmd.display()),
        },
    }
}

fn antigravity_cli_candidates(target_os: SourceOs) -> Vec<PathBuf> {
    let mut out = Vec::new();
    match target_os {
        SourceOs::Windows => {
            if let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                out.push(local.join("Programs").join("Antigravity").join("Antigravity.exe"));
                out.push(local.join("antigravity").join("bin").join("agy.exe"));
            }
            if let Some(home) = env::var_os("USERPROFILE").map(PathBuf::from) {
                out.push(home.join(".gemini").join("antigravity").join("bin").join("agy.exe"));
            }
        }
        SourceOs::Macos => {
            out.push(PathBuf::from("/Applications/Antigravity.app/Contents/MacOS/Antigravity"));
            if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
                out.push(home.join("Applications/Antigravity.app/Contents/MacOS/Antigravity"));
                out.push(home.join(".gemini/antigravity/bin/agy"));
            }
        }
    }
    out
}

fn read_optional_zip_bytes(
    zip: &mut ZipArchive<fs::File>,
    name: &str,
) -> Result<Option<Vec<u8>>, RehomeError> {
    match zip.by_name(name) {
        Ok(mut entry) => {
            let mut out = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut out)
                .map_err(|e| restore_failed(format!("could not read {name} from archive: {e}")))?;
            Ok(Some(out))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(restore_failed(format!("could not access {name}: {e}"))),
    }
}

fn json_str<'a>(val: &'a Value, key: &str, default: &'a str) -> &'a str {
    val.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn json_i64(val: &Value, key: &str, default: i64) -> i64 {
    val.get(key).and_then(Value::as_i64).unwrap_or(default)
}

fn json_bool_i64(val: &Value, key: &str) -> i64 {
    match val.get(key) {
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => i64::from(n.as_i64().unwrap_or(0) != 0),
        _ => 0,
    }
}

fn json_to_sql_value(val: Option<&Value>) -> SqlValue {
    match val {
        None | Some(Value::Null) => SqlValue::Null,
        Some(Value::Bool(b)) => SqlValue::Integer(i64::from(*b)),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else {
                SqlValue::Real(n.as_f64().unwrap_or(0.0))
            }
        }
        Some(Value::String(s)) => SqlValue::Text(s.clone()),
        Some(Value::Object(obj)) => {
            if let Some(Value::String(b64)) = obj.get("__bytes_b64__") {
                if let Ok(decoded) = BASE64.decode(b64) {
                    return SqlValue::Blob(decoded);
                }
            }
            SqlValue::Text(serde_json::to_string(obj).unwrap_or_default())
        }
        Some(other) => SqlValue::Text(other.to_string()),
    }
}

#[cfg(windows)]
fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_type().is_symlink()
        || metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
}

#[cfg(not(windows))]
fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn restore_failed(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::RestoreFailed, message)
}
