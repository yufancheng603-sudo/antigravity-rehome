use crate::core::{
    backup::{
        ensure_applied_states, prepare_transaction, record_applied_mutation,
        record_applied_mutation_with_hash, rollback_prepared, update_status, PreparedTransaction,
    },
    bridge::{
        apply_bytes_for_transaction_fast, merge_plugins_config, merge_summaries_and_agyhub,
        register_project_with_detected_cli, rewrite_conversation_db, rewrite_project_config_json,
        PackagePayloadReader,
    },
    error::{ErrorCode, RehomeError},
    models::{
        ChangeKind, MigrationProgress, PendingRecovery, PlannedOperation, ProgressPhase,
        ProjectRegistration, RecoveryStatus, RegistrationStatus, RestoreOptions, RestorePlan,
        RestoreReport, RollbackReport, SessionAction, SourceOs, TransactionHistory,
        TransactionSummary, VerificationReport,
    },
    package::{
        inspect_package_for_planning_with_progress, sha256_bytes, sha256_file,
        sha256_file_observed, VerifiedPackage, VerifyProgress,
    },
    paths::{local_path_to_uri, normal_project_path, restore_target_root, PathRewriter},
    planner::{AGYHUB_PROTO_OPERATION, PLUGINS_CONFIG_SOURCE, SUMMARIES_METADATA_SOURCE},
    progress::ProgressTracker,
    protobuf_wire::{parse_agyhub_summaries, rewrite_proto_bytes},
    v2_archive::{
        compute_v2_merkle_hash, decode_apng_to_png, is_v2_archive,
        read_and_decode_block, read_v2_metadata_fast, V2BlockRecord, V2EntryReader, V2EntryRecord,
    },
};
use chrono::{SecondsFormat, Utc};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

const TEXT_REWRITE_EXTENSIONS: &[&str] = &["md", "json", "pbtxt", "txt", "jsonl"];
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

pub fn apply_restore(
    plan: RestorePlan,
    options: RestoreOptions,
) -> Result<RestoreReport, RehomeError> {
    apply_restore_observed(plan, options, |_| {})
}

pub fn apply_restore_observed(
    plan: RestorePlan,
    options: RestoreOptions,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load_exact(&plan)?;
    apply_server_plan(
        plan,
        options,
        register_project_with_detected_cli,
        |_, _| {},
        on_progress,
    )
}

pub fn apply_restore_by_id(
    plan_id: Uuid,
    options: RestoreOptions,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load(plan_id)?;
    apply_server_plan(
        plan,
        options,
        register_project_with_detected_cli,
        |_, _| {},
        |_| {},
    )
}

pub fn apply_restore_by_id_observed(
    plan_id: Uuid,
    options: RestoreOptions,
    observer: impl FnMut(Uuid, RecoveryStatus),
) -> Result<RestoreReport, RehomeError> {
    apply_restore_by_id_with_progress(plan_id, options, observer, |_| {})
}

pub fn apply_restore_by_id_with_progress(
    plan_id: Uuid,
    options: RestoreOptions,
    observer: impl FnMut(Uuid, RecoveryStatus),
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load(plan_id)?;
    apply_server_plan(
        plan,
        options,
        register_project_with_detected_cli,
        observer,
        on_progress,
    )
}

pub fn apply_restore_with_registrar(
    plan: RestorePlan,
    options: RestoreOptions,
    registrar: impl FnMut(SourceOs, &Path) -> RegistrationStatus,
) -> Result<RestoreReport, RehomeError> {
    let plan = crate::core::plan_store::load_exact(&plan)?;
    apply_server_plan(plan, options, registrar, |_, _| {}, |_| {})
}

fn apply_server_plan(
    plan: RestorePlan,
    options: RestoreOptions,
    mut registrar: impl FnMut(SourceOs, &Path) -> RegistrationStatus,
    mut observer: impl FnMut(Uuid, RecoveryStatus),
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<RestoreReport, RehomeError> {
    if !options.antigravity_closed_confirmed {
        return Err(RehomeError::new(
            ErrorCode::AntigravityRunning,
            "restore requires confirmation that Antigravity Desktop has been completely closed",
        ));
    }
    validate_plan(&plan)?;
    let mut tracker = ProgressTracker::new(ProgressPhase::Preparing, on_progress);
    let verified = inspect_package_for_planning_with_progress(&plan.package_path, |ev| match ev {
        VerifyProgress::ArchiveHashStart {
            file_name,
            total_bytes,
        } => {
            tracker.enter_phase_with_totals(
                ProgressPhase::Preparing,
                1.0,
                4.0,
                1,
                total_bytes,
                Some(file_name),
            );
        }
        VerifyProgress::ArchiveHashBytes(n) => tracker.advance_bytes(n),
        VerifyProgress::Totals { files, bytes } => {
            tracker.enter_phase_with_totals(
                ProgressPhase::Preparing,
                4.0,
                12.0,
                files,
                bytes,
                None,
            );
        }
        VerifyProgress::Bytes(n) => tracker.advance_bytes(n),
        VerifyProgress::FileDone(name) => tracker.complete_file(name, 0),
    })?;
    validate_package_identity(&plan, &verified)?;
    if verified.preview.forbidden_files_total > 0 {
        return Err(RehomeError::new(
            ErrorCode::PackageInvalid,
            "restore package contains forbidden files",
        ));
    }

    let backup_targets = plan
        .operations
        .iter()
        .filter(|op| op.target.exists())
        .count() as u64;
    tracker.enter_phase_with_totals(
        ProgressPhase::BackingUp,
        12.0,
        18.0,
        backup_targets,
        0,
        Some("backup snapshot".to_owned()),
    );
    let mut transaction = prepare_transaction(&plan, &options.backup_root)?;
    observer(transaction.journal.transaction_id, RecoveryStatus::Prepared);

    let result = apply_transaction(
        &plan,
        &options,
        &verified,
        &mut transaction,
        &mut registrar,
        &mut tracker,
    );
    match result {
        Ok(report) => {
            tracker.finish();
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

struct AppliedOpOutcome {
    target: PathBuf,
    hash: String,
    len: u64,
}

fn apply_single_payload_bytes(
    plan: &RestorePlan,
    rewriter: &PathRewriter,
    media_cas: &HashMap<String, Vec<u8>>,
    operation: &PlannedOperation,
    raw_data: &[u8],
    known_unchanged_hash: Option<&str>,
) -> Result<AppliedOpOutcome, RehomeError> {
    let mut rewritten_buf: Option<Vec<u8>> = None;
    let final_slice: &[u8] = if operation.category == "project_config" {
        let out = rewrite_project_config_json(raw_data, &plan.project_targets, rewriter, plan.target_os)?;
        rewritten_buf = Some(out);
        rewritten_buf.as_deref().unwrap()
    } else if matches!(
        operation.category.as_str(),
        "brain_file" | "companion_file" | "plugin_file" | "config_file"
    ) && is_text_rewrite_target(&operation.target)
        && !rewriter.is_noop()
        && rewriter.may_match_bytes(raw_data)
    {
        match std::str::from_utf8(raw_data) {
            Ok(text) => {
                let next = rewriter.rewrite_text(text);
                if next != text {
                    rewritten_buf = Some(next.into_bytes());
                    rewritten_buf.as_deref().unwrap()
                } else {
                    raw_data
                }
            }
            Err(_) => raw_data,
        }
    } else {
        raw_data
    };

    let root = restore_target_root(
        &plan.target_gemini_home,
        &plan.projects_root,
        &operation.package_source,
        &operation.target,
    )?;
    apply_bytes_for_transaction_fast(&root, operation, final_slice)?;

    if operation.category == "conversation_db" {
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = operation.target.as_os_str().to_owned();
            sidecar.push(suffix);
            let _ = fs::remove_file(Path::new(&sidecar));
        }
        let _ = rewrite_conversation_db(&operation.target, rewriter, media_cas)?;
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = operation.target.as_os_str().to_owned();
            sidecar.push(suffix);
            let _ = fs::remove_file(Path::new(&sidecar));
        }
        let hash = sha256_file(&operation.target)?;
        let len = fs::metadata(&operation.target)
            .map(|m| m.len())
            .unwrap_or(final_slice.len() as u64);
        Ok(AppliedOpOutcome {
            target: operation.target.clone(),
            hash,
            len,
        })
    } else {
        let len = final_slice.len() as u64;
        let hash = if rewritten_buf.is_none() {
            match known_unchanged_hash {
                Some(h) => h.to_owned(),
                None => sha256_bytes(final_slice),
            }
        } else {
            sha256_bytes(final_slice)
        };
        Ok(AppliedOpOutcome {
            target: operation.target.clone(),
            hash,
            len,
        })
    }
}

fn apply_transaction<F: FnMut(MigrationProgress) + Send>(
    plan: &RestorePlan,
    options: &RestoreOptions,
    verified: &VerifiedPackage,
    transaction: &mut PreparedTransaction,
    registrar: &mut impl FnMut(SourceOs, &Path) -> RegistrationStatus,
    tracker: &mut ProgressTracker<F>,
) -> Result<RestoreReport, RehomeError> {
    update_status(transaction, RecoveryStatus::Applying)?;
    let transaction_id = transaction.journal.transaction_id;

    let mapping_pairs: Vec<(String, String)> = plan
        .reference_rewrites
        .iter()
        .map(|rw| (rw.from.clone(), rw.to.clone()))
        .collect();
    let rewriter = PathRewriter::new(&mapping_pairs, plan.target_os);

    let writable_ops: Vec<&PlannedOperation> = plan
        .operations
        .iter()
        .filter(|op| {
            matches!(op.action, ChangeKind::Add | ChangeKind::Update)
                && !is_bridge_merge_operation(&op.package_source)
        })
        .collect();
    let restore_total_files = writable_ops.len() as u64;
    let restore_total_bytes: u64 = writable_ops
        .iter()
        .map(|op| {
            verified
                .payloads
                .get(&op.package_source)
                .map(|p| p.size_bytes)
                .unwrap_or(0)
        })
        .fold(0_u64, u64::saturating_add);
    tracker.enter_phase_with_totals(
        ProgressPhase::Restoring,
        18.0,
        82.0,
        restore_total_files,
        restore_total_bytes,
        None,
    );

    let pkg_is_v2 = is_v2_archive(&plan.package_path)?;
    let mut restored_files = 0_u64;
    let mut restored_bytes = 0_u64;
    let mut applied_file_hashes: HashMap<PathBuf, (String, u64)> =
        HashMap::with_capacity(writable_ops.len());

    let mut payload_reader: PackagePayloadReader;

    if pkg_is_v2 {
        // 16-CORE SINGLE-PASS PARALLEL RESTORE FOR `.rehome` v2 (`ARH2`):
        // Each Zstd solid block is decoded EXACTLY ONCE:
        // - Pass 1: Non-conversation blocks decode in parallel -> simultaneously emit media_cas blobs
        //           AND write Brain/Project/Plugin files (sharing decoded APNG PNGs if deduplicated!).
        // - Pass 2: Conversation-DB blocks decode once -> re-inline media_cas + rewrite Protobuf DBs
        //           in parallel across ALL CPU cores!
        let parsed = read_v2_metadata_fast(&plan.package_path)?;
        let blocks_by_id: HashMap<u32, V2BlockRecord> = parsed
            .index
            .blocks
            .iter()
            .map(|b| (b.block_id, b.clone()))
            .collect();
        let entries_by_path: HashMap<String, V2EntryRecord> = parsed
            .index
            .entries
            .iter()
            .map(|e| (e.path.clone(), e.clone()))
            .collect();

        let media_prefix = "antigravity/metadata/media_cas/";
        let mut media_by_block: HashMap<u32, Vec<V2EntryRecord>> = HashMap::new();
        for e in &parsed.index.entries {
            if e.path.starts_with(media_prefix) {
                media_by_block.entry(e.block_id).or_default().push(e.clone());
            }
        }

        let mut ops_by_block: HashMap<u32, Vec<(&PlannedOperation, V2EntryRecord)>> =
            HashMap::new();
        for op in &writable_ops {
            let entry = entries_by_path.get(&op.package_source).cloned().ok_or_else(|| {
                restore_failed(format!(
                    "v2 archive missing planned entry {}",
                    op.package_source
                ))
            })?;
            ops_by_block.entry(entry.block_id).or_default().push((*op, entry));
        }

        let mut all_block_ids: HashSet<u32> = ops_by_block.keys().copied().collect();
        all_block_ids.extend(media_by_block.keys().copied());

        // Partition blocks: blocks WITHOUT conversation_db run first (populating media_cas
        // while writing Brain/Project files in a single decode!), then blocks WITH conversation_db.
        let mut phase1_blocks: Vec<V2BlockRecord> = Vec::new();
        let mut phase2_blocks: Vec<V2BlockRecord> = Vec::new();
        for bid in all_block_ids {
            let blk = blocks_by_id
                .get(&bid)
                .cloned()
                .ok_or_else(|| restore_failed(format!("v2 archive missing block {bid}")))?;
            let has_conv = ops_by_block
                .get(&bid)
                .is_some_and(|ops| ops.iter().any(|(op, _)| op.category == "conversation_db"));
            if has_conv {
                phase2_blocks.push(blk);
            } else {
                phase1_blocks.push(blk);
            }
        }
        phase1_blocks.sort_by_key(|b| b.offset);
        phase2_blocks.sort_by_key(|b| b.offset);

        let mut media_cas: HashMap<String, Vec<u8>> = HashMap::new();
        let empty_media: HashMap<String, Vec<u8>> = HashMap::new();
        let mut all_outcomes: Vec<AppliedOpOutcome> = Vec::with_capacity(writable_ops.len());
        let tracker_mtx = Mutex::new(&mut *tracker);

        // Phase 1: Decode each non-DB block ONCE -> decode shared APNG records ONCE -> populate media_cas & write files!
        for block in &phase1_blocks {
            let raw = read_and_decode_block(&plan.package_path, block, false)?;
            let media_entries = media_by_block.get(&block.block_id).map(Vec::as_slice).unwrap_or(&[]);
            let op_entries = ops_by_block.get(&block.block_id).map(Vec::as_slice).unwrap_or(&[]);

            // Deduplicate APNG decoding by (offset_in_block, size) within this block so an image
            // shared by BOTH brain/ AND media_cas/ is zlib-encoded ONLY ONCE!
            let mut apng_keys: HashSet<(u64, u64)> = HashSet::new();
            for e in media_entries {
                if e.unpacked_png {
                    apng_keys.insert((e.offset_in_block, e.size));
                }
            }
            for (_, e) in op_entries {
                if e.unpacked_png {
                    apng_keys.insert((e.offset_in_block, e.size));
                }
            }
            let apng_key_vec: Vec<(u64, u64)> = apng_keys.into_iter().collect();
            let decoded_apngs_vec: Result<Vec<((u64, u64), Vec<u8>)>, RehomeError> = apng_key_vec
                .par_iter()
                .map(|&(off, sz)| {
                    let s = off as usize;
                    let e = s + sz as usize;
                    Ok(((off, sz), decode_apng_to_png(&raw[s..e])?))
                })
                .collect();
            let decoded_apngs: HashMap<(u64, u64), Vec<u8>> =
                decoded_apngs_vec?.into_iter().collect();

            for e in media_entries {
                let key = Path::new(&e.path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let bytes = if e.unpacked_png {
                    decoded_apngs[&(e.offset_in_block, e.size)].clone()
                } else {
                    let s = e.offset_in_block as usize;
                    raw[s..s + e.size as usize].to_vec()
                };
                media_cas.insert(key, bytes);
            }

            let outcomes: Result<Vec<AppliedOpOutcome>, RehomeError> = op_entries
                .par_iter()
                .map(|(op, entry)| {
                    let (payload_bytes, known_hash): (&[u8], Option<&str>) = if entry.unpacked_png {
                        (
                            decoded_apngs[&(entry.offset_in_block, entry.size)].as_slice(),
                            None,
                        )
                    } else {
                        let s = entry.offset_in_block as usize;
                        (&raw[s..s + entry.size as usize], Some(entry.sha256.as_str()))
                    };
                    let outcome = apply_single_payload_bytes(
                        plan,
                        &rewriter,
                        &empty_media,
                        op,
                        payload_bytes,
                        known_hash,
                    )?;
                    if let Ok(mut t) = tracker_mtx.lock() {
                        t.advance_bytes(entry.disk_size());
                        t.complete_file(op.package_source.clone(), 0);
                    }
                    Ok(outcome)
                })
                .collect();
            all_outcomes.extend(outcomes?);
        }

        // Phase 2: Decode conversation-DB blocks ONCE -> extract any co-located media_cas first,
        // then write files & re-inline/rewrite all conversation DBs in parallel across ALL CPU cores!
        for block in &phase2_blocks {
            let raw = read_and_decode_block(&plan.package_path, block, false)?;
            if let Some(media_entries) = media_by_block.get(&block.block_id) {
                for e in media_entries {
                    let key = Path::new(&e.path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let s = e.offset_in_block as usize;
                    let slice = &raw[s..s + e.size as usize];
                    let bytes = if e.unpacked_png {
                        decode_apng_to_png(slice)?
                    } else {
                        slice.to_vec()
                    };
                    media_cas.insert(key, bytes);
                }
            }
            let op_entries = ops_by_block.get(&block.block_id).map(Vec::as_slice).unwrap_or(&[]);
            let outcomes: Result<Vec<AppliedOpOutcome>, RehomeError> = op_entries
                .par_iter()
                .map(|(op, entry)| {
                    let s = entry.offset_in_block as usize;
                    let slice = &raw[s..s + entry.size as usize];
                    let decoded_png = if entry.unpacked_png {
                        Some(decode_apng_to_png(slice)?)
                    } else {
                        None
                    };
                    let payload_bytes = decoded_png.as_deref().unwrap_or(slice);
                    let known_hash = if entry.unpacked_png {
                        None
                    } else {
                        Some(entry.sha256.as_str())
                    };
                    let outcome = apply_single_payload_bytes(
                        plan,
                        &rewriter,
                        &media_cas,
                        op,
                        payload_bytes,
                        known_hash,
                    )?;
                    if let Ok(mut t) = tracker_mtx.lock() {
                        t.advance_bytes(entry.disk_size());
                        t.complete_file(op.package_source.clone(), 0);
                    }
                    Ok(outcome)
                })
                .collect();
            all_outcomes.extend(outcomes?);
        }
        drop(tracker_mtx);

        for out in all_outcomes {
            record_applied_mutation_with_hash(transaction, &out.target, Some(out.hash.clone()))?;
            restored_files += 1;
            restored_bytes = restored_bytes.saturating_add(out.len);
            applied_file_hashes.insert(out.target, (out.hash, out.len));
        }
        payload_reader = PackagePayloadReader::V2Archive(V2EntryReader::from_index(
            plan.package_path.clone(),
            parsed.index,
        ));
    } else {
        // Legacy v1 ZIP path (sequential archive reads + parallel conversation DB rewriting)
        let mut archive = verified.open_archive()?;
        let mut stream_buf = vec![0_u8; STREAM_BUFFER_BYTES];
        let mut conv_ops: Vec<&PlannedOperation> = Vec::new();

        let empty_media_cas: HashMap<String, Vec<u8>> = HashMap::new();
        for operation in writable_ops {
            tracker.set_phase(
                ProgressPhase::Restoring,
                Some(operation.package_source.clone()),
            );
            let expected_size = verified
                .payloads
                .get(&operation.package_source)
                .map(|p| p.size_bytes)
                .unwrap_or(0);
            let mut raw_data = Vec::with_capacity(expected_size.min(8 * 1024 * 1024) as usize);
            {
                let mut zentry = archive.by_name(&operation.package_source).map_err(|e| {
                    restore_failed(format!(
                        "could not read payload {}: {e}",
                        operation.package_source
                    ))
                })?;
                loop {
                    let n = zentry.read(&mut stream_buf).map_err(|e| {
                        restore_failed(format!("could not read payload bytes: {e}"))
                    })?;
                    if n == 0 {
                        break;
                    }
                    raw_data.extend_from_slice(&stream_buf[..n]);
                    tracker.advance_bytes(n as u64);
                }
            }

            if operation.category == "conversation_db" {
                let root = restore_target_root(
                    &plan.target_gemini_home,
                    &plan.projects_root,
                    &operation.package_source,
                    &operation.target,
                )?;
                apply_bytes_for_transaction_fast(&root, operation, &raw_data)?;
                conv_ops.push(operation);
            } else {
                let expected_hash = verified
                    .payloads
                    .get(&operation.package_source)
                    .map(|p| p.content_hash.as_str());
                let out = apply_single_payload_bytes(
                    plan,
                    &rewriter,
                    &empty_media_cas,
                    operation,
                    &raw_data,
                    expected_hash,
                )?;
                record_applied_mutation_with_hash(transaction, &out.target, Some(out.hash.clone()))?;
                restored_files += 1;
                restored_bytes = restored_bytes.saturating_add(out.len);
                applied_file_hashes.insert(out.target, (out.hash, out.len));
                tracker.complete_file(operation.package_source.clone(), 0);
            }
        }

        // Rewrite all legacy-ZIP conversation DBs in parallel across all CPU cores!
        if !conv_ops.is_empty() {
            tracker.set_phase(ProgressPhase::Rewriting, None);
            let tracker_mtx = Mutex::new(&mut *tracker);
            let conv_outcomes: Result<Vec<AppliedOpOutcome>, RehomeError> = conv_ops
                .par_iter()
                .map(|op| {
                    for suffix in ["-wal", "-shm"] {
                        let mut sidecar = op.target.as_os_str().to_owned();
                        sidecar.push(suffix);
                        let _ = fs::remove_file(Path::new(&sidecar));
                    }
                    let _ = rewrite_conversation_db(&op.target, &rewriter, &empty_media_cas)?;
                    for suffix in ["-wal", "-shm"] {
                        let mut sidecar = op.target.as_os_str().to_owned();
                        sidecar.push(suffix);
                        let _ = fs::remove_file(Path::new(&sidecar));
                    }
                    let hash = sha256_file(&op.target)?;
                    let len = fs::metadata(&op.target).map(|m| m.len()).unwrap_or(0);
                    if let Ok(mut t) = tracker_mtx.lock() {
                        t.complete_file(op.package_source.clone(), 0);
                    }
                    Ok(AppliedOpOutcome {
                        target: op.target.clone(),
                        hash,
                        len,
                    })
                })
                .collect();
            drop(tracker_mtx);
            for out in conv_outcomes? {
                record_applied_mutation_with_hash(transaction, &out.target, Some(out.hash.clone()))?;
                restored_files += 1;
                restored_bytes = restored_bytes.saturating_add(out.len);
                applied_file_hashes.insert(out.target, (out.hash, out.len));
            }
        }

        payload_reader = PackagePayloadReader::V1Zip(archive);
    }

    // 2. Merge conversation_summaries.db + agyhub_summaries_proto.pb
    let active_cids: HashSet<Uuid> = plan
        .sessions
        .iter()
        .filter(|s| s.action != SessionAction::Skip)
        .map(|s| s.target_task_id)
        .collect();
    let merge_steps = if active_cids.is_empty() { 1 } else { 3 };
    tracker.enter_phase_with_totals(
        ProgressPhase::Merging,
        82.0,
        88.0,
        merge_steps,
        0,
        Some("antigravity/conversation_summaries.db".to_owned()),
    );
    let (merged_summaries, _) =
        merge_summaries_and_agyhub(plan, &mut payload_reader, &active_cids, &rewriter, |target| {
            record_applied_mutation(transaction, target)
        })?;
    if merged_summaries > 0 {
        restored_files += 2;
        tracker.complete_file("antigravity/conversation_summaries.db", 0);
        tracker.complete_file("antigravity/agyhub_summaries_proto.pb", 0);
    }

    // 3. Merge config/config.json plugins
    tracker.set_current_item("config/config.json");
    merge_plugins_config(plan, &mut payload_reader, |target| {
        record_applied_mutation(transaction, target)
    })?;
    tracker.complete_file("config/config.json", 0);

    update_status(transaction, RecoveryStatus::Verifying)?;
    let mut verification = verify_restore(
        plan,
        verified,
        &active_cids,
        &rewriter,
        &applied_file_hashes,
        pkg_is_v2,
        tracker,
    )?;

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
                format!(
                    "restore operation references missing payload: {}",
                    op.package_source
                ),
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
        .is_some_and(|ext| {
            TEXT_REWRITE_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Opens a SQLite DB in strictly immutable read-only mode so SQLite NEVER creates `-wal`/`-shm`
/// sidecars during post-restore verification (preventing rollback conflicts on WAL-mode DBs!).
fn open_sqlite_immutable_ro(path: &Path) -> rusqlite::Result<Connection> {
    let raw = path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw).replace('\\', "/");
    let encoded: String = clean
        .chars()
        .map(|c| match c {
            '?' => "%3F".to_owned(),
            '#' => "%23".to_owned(),
            '%' => "%25".to_owned(),
            _ => c.to_string(),
        })
        .collect();
    let uri = if encoded.starts_with('/') {
        format!("file:{encoded}?mode=ro&immutable=1")
    } else {
        format!("file:/{encoded}?mode=ro&immutable=1")
    };
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(&uri, flags)
}

#[allow(clippy::too_many_arguments)]
fn verify_restore<F: FnMut(MigrationProgress) + Send>(
    plan: &RestorePlan,
    verified: &VerifiedPackage,
    active_cids: &HashSet<Uuid>,
    rewriter: &PathRewriter,
    applied_file_hashes: &HashMap<PathBuf, (String, u64)>,
    pkg_is_v2: bool,
    tracker: &mut ProgressTracker<F>,
) -> Result<VerificationReport, RehomeError> {
    let pkg_name = plan
        .package_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("package.rehome")
        .to_owned();
    let current_archive_hash = if pkg_is_v2 {
        // Merkle hash check over footer + metadata index (< 1ms!)
        compute_v2_merkle_hash(&plan.package_path)?
    } else {
        let pkg_len = fs::metadata(&plan.package_path).map(|m| m.len()).unwrap_or(0);
        tracker.enter_phase_with_totals(
            ProgressPhase::Verifying,
            88.0,
            92.0,
            1,
            pkg_len,
            Some(pkg_name.clone()),
        );
        let h = sha256_file_observed(&plan.package_path, |n| {
            tracker.advance_bytes(n);
        })?;
        tracker.complete_file(pkg_name, 0);
        h
    };
    let package_checksum_valid = verified.preview.checksum_valid
        && verified.preview.manifest.package_id == plan.package_id
        && current_archive_hash.eq_ignore_ascii_case(&plan.archive_hash);
    let forbidden_files_absent = verified.preview.forbidden_files_total == 0;

    let verify_targets = plan
        .operations
        .iter()
        .filter(|op| !is_bridge_merge_operation(&op.package_source) && op.action != ChangeKind::Conflict)
        .count() as u64
        + active_cids.len() as u64;
    tracker.enter_phase_with_totals(
        ProgressPhase::Verifying,
        92.0,
        99.0,
        verify_targets,
        0,
        None,
    );

    let mut files_valid = true;
    let mut project_files_valid = true;
    let mut project_configs_valid = true;

    for op in &plan.operations {
        if is_bridge_merge_operation(&op.package_source) || op.action == ChangeKind::Conflict {
            continue;
        }
        tracker.set_current_item(op.package_source.clone());
        if op.action == ChangeKind::Preserve {
            if let Some(expected) = &op.expected_previous_hash {
                if sha256_optional(&op.target)?
                    .is_none_or(|actual| !actual.eq_ignore_ascii_case(expected))
                {
                    files_valid = false;
                }
            }
            tracker.complete_file(op.package_source.clone(), 0);
            continue;
        }
        let meta = fs::symlink_metadata(&op.target).ok();
        if meta
            .as_ref()
            .is_none_or(|m| m.file_type().is_symlink() || !m.is_file())
        {
            files_valid = false;
            if op.category == "project_file" {
                project_files_valid = false;
            } else if op.category == "project_config" {
                project_configs_valid = false;
            }
            tracker.complete_file(op.package_source.clone(), 0);
            continue;
        }
        if op.category == "project_file" {
            let expected = &verified.payloads[&op.package_source].content_hash;
            let actual_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let verified_ok = if let Some((written_hash, written_len)) =
                applied_file_hashes.get(&op.target)
            {
                actual_len == *written_len && written_hash.eq_ignore_ascii_case(expected)
            } else {
                sha256_optional(&op.target)?
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
            };
            if !verified_ok {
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
        tracker.complete_file(op.package_source.clone(), 0);
    }

    // Verify all restored conversation SQLite DBs IN PARALLEL using immutable read-only handles!
    let active_sessions: Vec<_> = plan
        .sessions
        .iter()
        .filter(|s| active_cids.contains(&s.target_task_id))
        .collect();
    let tracker_mtx = Mutex::new(&mut *tracker);
    let session_checks: Vec<(bool, bool)> = active_sessions
        .par_iter()
        .map(|session| {
            let session_label = format!("antigravity/conversations/{}.db", session.target_task_id);
            if !session.target.is_file() {
                if let Ok(mut t) = tracker_mtx.lock() {
                    t.complete_file(session_label, 0);
                }
                return (false, true);
            }
            let Ok(conn) = open_sqlite_immutable_ro(&session.target) else {
                if let Ok(mut t) = tracker_mtx.lock() {
                    t.complete_file(session_label, 0);
                }
                return (false, true);
            };
            let integrity = conn
                .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
                .ok();
            let s_ok = integrity.as_deref() == Some("ok");
            let mut p_ok = true;
            if !rewriter.is_noop() {
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL",
                ) {
                    if let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)) {
                        for blob in rows.flatten() {
                            if let Ok((_, true)) = rewrite_proto_bytes(&blob, rewriter) {
                                p_ok = false;
                            }
                        }
                    }
                }
            }
            if let Ok(mut t) = tracker_mtx.lock() {
                t.complete_file(session_label, 0);
            }
            (s_ok, p_ok)
        })
        .collect();
    drop(tracker_mtx);

    let sessions_valid = session_checks.iter().all(|(s, _)| *s);
    let path_mapping_valid = session_checks.iter().all(|(_, p)| *p);

    let mut summaries_db_valid = true;
    let mut agyhub_proto_valid = true;
    if let Some(sdb) = &plan.bridge_verification.summaries_database {
        match open_sqlite_immutable_ro(sdb) {
            Ok(conn) => {
                if conn
                    .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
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
