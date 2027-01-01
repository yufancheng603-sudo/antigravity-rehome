use crate::core::{
    backup::{
        ensure_applied_states, prepare_transaction, record_applied_mutation, rollback_prepared,
        update_status, PreparedTransaction,
    },
    bridge::{
        apply_file_source_for_transaction, merge_plugins_config, merge_summaries_and_agyhub,
        register_project_with_detected_cli, rewrite_conversation_db, rewrite_project_config_json,
    },
    error::{ErrorCode, RehomeError},
    models::{
        ChangeKind, PendingRecovery, ProjectRegistration, RecoveryStatus, RegistrationStatus,
        RestoreOptions, RestorePlan, RestoreReport, RollbackReport, SessionAction, SourceOs,
        TransactionHistory, TransactionSummary, VerificationReport,
    },
    package::{inspect_package_for_planning, sha256_file, VerifiedPackage},
    paths::{local_path_to_uri, normal_project_path, restore_target_root, PathRewriter},
    planner::{AGYHUB_PROTO_OPERATION, PLUGINS_CONFIG_SOURCE, SUMMARIES_METADATA_SOURCE},
    protobuf_wire::{parse_agyhub_summaries, rewrite_proto_bytes},
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const TEXT_REWRITE_EXTENSIONS: &[&str] = &["md", "json", "pbtxt", "txt", "jsonl"];

pub fn apply_restore(
    plan: RestorePlan,
    options: RestoreOptions,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load_exact(&plan)?;
    apply_server_plan(plan, options, register_project_with_detected_cli, |_, _| {})
}

pub fn apply_restore_by_id(
    plan_id: Uuid,
    options: RestoreOptions,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load(plan_id)?;
    apply_server_plan(plan, options, register_project_with_detected_cli, |_, _| {})
}

pub fn apply_restore_by_id_observed(
    plan_id: Uuid,
    options: RestoreOptions,
    observer: impl FnMut(Uuid, RecoveryStatus),
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load(plan_id)?;
    apply_server_plan(plan, options, register_project_with_detected_cli, observer)
}

pub fn apply_restore_with_registrar(
    plan: RestorePlan,
    options: RestoreOptions,
    registrar: impl FnMut(SourceOs, &Path) -> RegistrationStatus,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load_exact(&plan)?;
    apply_server_plan(plan, options, registrar, |_, _| {})
}

fn apply_server_plan(
    plan: RestorePlan,
    options: RestoreOptions,
    mut registrar: impl FnMut(SourceOs, &Path) -> RegistrationStatus,
    mut observer: impl FnMut(Uuid, RecoveryStatus),
) -> Result<RestoreReport, RehomeError> {
    if !options.antigravity_closed_confirmed {
        return Err(RehomeError::new(
            ErrorCode::AntigravityRunning,
            "restore requires confirmation that Antigravity Desktop has been completely closed",
        ));
    }
    validate_plan(&plan)?;
    let verified = inspect_package_for_planning(&plan.package_path)?;
    validate_package_identity(&plan, &verified)?;
    if verified.preview.forbidden_files_total > 0 {
        return Err(RehomeError::new(
            ErrorCode::PackageInvalid,
            "restore package contains forbidden files",
        ));
    }

    let mut transaction = prepare_transaction(&plan, &options.backup_root)?;
    observer(transaction.journal.transaction_id, RecoveryStatus::Prepared);

    let result = apply_transaction(&plan, &options, &verified, &mut transaction, &mut registrar);
    match result {
        Ok(report) => {
            observer(report.transaction_id, RecoveryStatus::Committed);
            Ok(report)
        }
        Err(error) => match rollback_prepared(&mut transaction) {
            Ok(_) => {
                observer(
                    transaction.journal.transaction_id,
                    RecoveryStatus::RolledBack,
                );
                Err(error)
            }
            Err(rollback_error) => {
                observer(
                    transaction.journal.transaction_id,
                    RecoveryStatus::RollbackFailed,
                );
                Err(RehomeError::new(
                    ErrorCode::RollbackFailed,
                    format!(
                        "restore failed: {}; automatic rollback failed: {}",
                        error.message, rollback_error.message
                    ),
                ))
            }
        },
    }
}

pub fn rollback(transaction_id: Uuid) -> Result<RollbackReport, RehomeError> {
    crate::core::backup::rollback(transaction_id)
}

pub fn list_transactions() -> Result<Vec<TransactionSummary>, RehomeError> {
    crate::core::backup::list_transactions()
}

pub fn list_transaction_history() -> Result<TransactionHistory, RehomeError> {
    crate::core::backup::list_transaction_history()
}

pub fn transaction_summary(
    transaction_id: Uuid,
) -> Result<Option<TransactionSummary>, RehomeError> {
    crate::core::backup::transaction_summary(transaction_id)
}

pub fn recover_incomplete_transactions() -> Result<Vec<PendingRecovery>, RehomeError> {
    crate::core::backup::recover_incomplete_transactions()
}

fn apply_transaction(
    plan: &RestorePlan,
    options: &RestoreOptions,
    verified: &VerifiedPackage,
    transaction: &mut PreparedTransaction,
    registrar: &mut impl FnMut(SourceOs, &Path) -> RegistrationStatus,
) -> Result<RestoreReport, RehomeError> {
    update_status(transaction, RecoveryStatus::Applying)?;
    let transaction_id = transaction.journal.transaction_id;

    let mapping_pairs: Vec<(String, String)> = plan
        .reference_rewrites
        .iter()
        .map(|rw| (rw.from.clone(), rw.to.clone()))
        .collect();
    let rewriter = PathRewriter::new(&mapping_pairs, plan.target_os);

    let mut archive = verified.open_archive()?;
    let mut restored_files = 0_u64;
    let mut restored_bytes = 0_u64;

    // 1. Apply non-bridge file operations (projects, project configs, conversations, brain, skills, plugins)
    for operation in &plan.operations {
        if !matches!(operation.action, ChangeKind::Add | ChangeKind::Update)
            || is_bridge_merge_operation(&operation.package_source)
        {
            continue;
        }
        let mut raw_data = Vec::new();
        archive
            .by_name(&operation.package_source)
            .map_err(|e| restore_failed(format!("could not read payload {}: {e}", operation.package_source)))?
            .read_to_end(&mut raw_data)
            .map_err(|e| restore_failed(format!("could not read payload bytes: {e}")))?;

        let final_data = if operation.category == "project_config" {
            rewrite_project_config_json(&raw_data, &plan.project_targets, &rewriter, plan.target_os)?
        } else if matches!(
            operation.category.as_str(),
            "brain_file" | "companion_file" | "plugin_file" | "config_file"
        ) && is_text_rewrite_target(&operation.target)
            && !rewriter.is_noop()
            && rewriter.may_match_bytes(&raw_data)
        {
            match std::str::from_utf8(&raw_data) {
                Ok(text) => rewriter.rewrite_text(text).into_bytes(),
                Err(_) => raw_data,
            }
        } else {
            raw_data
        };

        let mut staged = NamedTempFile::new()
            .map_err(|e| restore_failed(format!("could not stage restored file: {e}")))?;
        staged
            .as_file_mut()
            .write_all(&final_data)
            .map_err(|e| restore_failed(format!("could not write staged file: {e}")))?;
        staged
            .as_file()
            .sync_all()
            .map_err(|e| restore_failed(format!("could not flush staged file: {e}")))?;

        let root = restore_target_root(
            &plan.target_gemini_home,
            &plan.projects_root,
            &operation.package_source,
            &operation.target,
        )?;
        apply_file_source_for_transaction(&root, operation, staged.path(), transaction_id)?;

        // For conversation DBs, clear stale WAL/SHM and rewrite Protobuf BLOBs in-place
        if operation.category == "conversation_db" {
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = operation.target.as_os_str().to_owned();
                sidecar.push(suffix);
                let _ = fs::remove_file(Path::new(&sidecar));
            }
            let _ = rewrite_conversation_db(&operation.target, &rewriter)?;
        }

        record_applied_mutation(transaction, &operation.target)?;
        restored_files += 1;
        restored_bytes = restored_bytes.saturating_add(
            fs::metadata(&operation.target)
                .map(|m| m.len())
                .unwrap_or(final_data.len() as u64),
        );
    }

    // 2. Merge conversation_summaries.db + agyhub_summaries_proto.pb
    let active_cids: HashSet<Uuid> = plan
        .sessions
        .iter()
        .filter(|s| s.action != SessionAction::Skip)
        .map(|s| s.target_task_id)
        .collect();
    let (merged_summaries, _) =
        merge_summaries_and_agyhub(plan, &mut archive, &active_cids, &rewriter, |target| {
            record_applied_mutation(transaction, target)
        })?;
    if merged_summaries > 0 {
        restored_files += 2;
    }

    // 3. Merge config/config.json plugins
    merge_plugins_config(plan, &mut archive, |target| {
        record_applied_mutation(transaction, target)
    })?;

    update_status(transaction, RecoveryStatus::Verifying)?;
    let mut verification = verify_restore(plan, verified, &active_cids, &rewriter)?;
    // Re-record SQLite targets after read-only verification in case WAL/SHM touched
    if let Some(sdb) = &plan.bridge_verification.summaries_database {
        record_applied_mutation(transaction, sdb)?;
    }

    if !data_verification_passed(&verification) {
        return Err(restore_failed(format!(
            "restore verification did not pass: {verification:?}"
        )));
    }
    ensure_applied_states(transaction)?;
    update_status(transaction, RecoveryStatus::Committed)?;

    let registrations = register_projects(plan, options, verified, registrar);
    verification.app_registration_valid = options.register_projects
        && !registrations.is_empty()
        && registrations
            .iter()
            .all(|r| r.status == RegistrationStatus::Registered);
    verification.app_visible_ready = false;

    Ok(RestoreReport {
        transaction_id,
        package_id: plan.package_id,
        completed_at: timestamp(),
        restored_files,
        restored_bytes,
        registrations,
        verification,
    })
}

fn validate_plan(plan: &RestorePlan) -> Result<(), RehomeError> {
    if !plan.package_path.is_absolute()
        || !plan.target_gemini_home.is_absolute()
        || !plan.projects_root.is_absolute()
    {
        return Err(restore_failed("restore plan paths must be absolute"));
    }
    if plan.conflict_count > 0
        || plan
            .operations
            .iter()
            .any(|op| op.action == ChangeKind::Conflict)
    {
        return Err(RehomeError::new(
            ErrorCode::ProjectConflict,
            "restore plan contains unresolved conflicts",
        ));
    }
    if plan.target_gemini_home.starts_with(&plan.projects_root)
        || plan.projects_root.starts_with(&plan.target_gemini_home)
    {
        return Err(restore_failed("restore roots must not overlap"));
    }
    Ok(())
}

fn validate_package_identity(
    plan: &RestorePlan,
    verified: &VerifiedPackage,
) -> Result<(), RehomeError> {
    if verified.preview.manifest.package_id != plan.package_id
        || !verified
            .preview
            .archive_hash
            .eq_ignore_ascii_case(&plan.archive_hash)
    {
        return Err(RehomeError::new(
            ErrorCode::PackageInvalid,
            "restore plan package identity does not match the package",
        ));
    }
    for op in &plan.operations {
        if op.package_source == AGYHUB_PROTO_OPERATION {
            continue;
        }
        if !verified.payloads.contains_key(&op.package_source) {
            return Err(RehomeError::new(
                ErrorCode::PackageInvalid,
                format!("restore operation references missing payload: {}", op.package_source),
            ));
        }
    }
    Ok(())
}

fn is_bridge_merge_operation(source: &str) -> bool {
    matches!(
        source,
        SUMMARIES_METADATA_SOURCE | AGYHUB_PROTO_OPERATION | PLUGINS_CONFIG_SOURCE
    )
}

fn is_text_rewrite_target(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| TEXT_REWRITE_EXTENSIONS.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
}

fn verify_restore(
    plan: &RestorePlan,
    verified: &VerifiedPackage,
    active_cids: &HashSet<Uuid>,
    rewriter: &PathRewriter,
) -> Result<VerificationReport, RehomeError> {
    let current = inspect_package_for_planning(&plan.package_path)?;
    let package_checksum_valid = current.preview.checksum_valid
        && current.preview.manifest.package_id == plan.package_id
        && current
            .preview
            .archive_hash
            .eq_ignore_ascii_case(&plan.archive_hash);
    let forbidden_files_absent = current.preview.forbidden_files_total == 0;

    let mut files_valid = true;
    let mut project_files_valid = true;
    let mut project_configs_valid = true;

    for op in &plan.operations {
        if is_bridge_merge_operation(&op.package_source) || op.action == ChangeKind::Conflict {
            continue;
        }
        if op.action == ChangeKind::Preserve {
            if let Some(expected) = &op.expected_previous_hash {
                if sha256_optional(&op.target)?
                    .is_none_or(|actual| !actual.eq_ignore_ascii_case(expected))
                {
                    files_valid = false;
                }
            }
            continue;
        }
        if !op.target.is_file() {
            files_valid = false;
            if op.category == "project_file" {
                project_files_valid = false;
            } else if op.category == "project_config" {
                project_configs_valid = false;
            }
            continue;
        }
        if op.category == "project_file" {
            let expected = &verified.payloads[&op.package_source].content_hash;
            if sha256_optional(&op.target)?
                .is_none_or(|actual| !actual.eq_ignore_ascii_case(expected))
            {
                project_files_valid = false;
                files_valid = false;
            }
        } else if op.category == "project_config" {
            let ok = fs::read_to_string(&op.target)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|val| {
                    let pid = val
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|s| Uuid::parse_str(s).ok());
                    if let Some(target_dir) = pid.and_then(|id| plan.project_targets.get(&id)) {
                        let norm = normal_project_path(target_dir)
                            .unwrap_or_else(|_| target_dir.to_string_lossy().into_owned());
                        let expected_uri = local_path_to_uri(&norm, plan.target_os, true);
                        val.pointer("/projectResources/resources")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| {
                                arr.iter().any(|r| {
                                    r.get("folderUri").and_then(Value::as_str)
                                        == Some(expected_uri.as_str())
                                })
                            })
                    } else {
                        true
                    }
                });
            if !ok {
                project_configs_valid = false;
            }
        }
    }

    let mut sessions_valid = true;
    let mut path_mapping_valid = true;
    for session in &plan.sessions {
        if !active_cids.contains(&session.target_task_id) {
            continue;
        }
        if !session.target.is_file() {
            sessions_valid = false;
            continue;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let Ok(conn) = Connection::open_with_flags(&session.target, flags) else {
            sessions_valid = false;
            continue;
        };
        let integrity = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .ok();
        if integrity.as_deref() != Some("ok") {
            sessions_valid = false;
        }
        if !rewriter.is_noop() {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                    for blob in rows.flatten() {
                        if let Ok((_, true)) = rewrite_proto_bytes(&blob, rewriter) {
                            path_mapping_valid = false;
                        }
                    }
                }
            }
        }
    }

    let mut summaries_db_valid = true;
    let mut agyhub_proto_valid = true;
    if let Some(sdb) = &plan.bridge_verification.summaries_database {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        match Connection::open_with_flags(sdb, flags) {
            Ok(conn) => {
                if conn
                    .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .ok()
                    .as_deref()
                    != Some("ok")
                {
                    summaries_db_valid = false;
                }
            }
            Err(_) => summaries_db_valid = false,
        }
    }
    if let Some(pb) = &plan.bridge_verification.agyhub_proto {
        match fs::read(pb).ok().and_then(|b| parse_agyhub_summaries(&b).ok()) {
            Some(entries) if !entries.is_empty() => {}
            _ => agyhub_proto_valid = false,
        }
    }

    Ok(VerificationReport {
        package_checksum_valid,
        files_valid,
        sessions_valid,
        summaries_db_valid,
        agyhub_proto_valid,
        path_mapping_valid,
        forbidden_files_absent,
        project_files_valid,
        project_configs_valid,
        app_registration_valid: false,
        app_visible_ready: false,
    })
}

fn data_verification_passed(report: &VerificationReport) -> bool {
    report.package_checksum_valid
        && report.files_valid
        && report.sessions_valid
        && report.summaries_db_valid
        && report.agyhub_proto_valid
        && report.path_mapping_valid
        && report.forbidden_files_absent
        && report.project_files_valid
        && report.project_configs_valid
}

fn register_projects(
    plan: &RestorePlan,
    options: &RestoreOptions,
    verified: &VerifiedPackage,
    registrar: &mut impl FnMut(SourceOs, &Path) -> RegistrationStatus,
) -> Vec<ProjectRegistration> {
    if !options.register_projects {
        return Vec::new();
    }
    verified
        .preview
        .manifest
        .projects
        .iter()
        .filter_map(|proj| {
            let project_path = plan.project_targets.get(&proj.project_id)?.clone();
            let status = registrar(plan.target_os, &project_path);
            Some(ProjectRegistration {
                project_id: proj.project_id,
                project_path,
                status,
            })
        })
        .collect()
}

fn sha256_optional(path: &Path) -> Result<Option<String>, RehomeError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => sha256_file(path).map(Some),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(restore_failed(format!(
            "could not inspect {}: {e}",
            path.display()
        ))),
    }
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn restore_failed(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::RestoreFailed, message)
}
