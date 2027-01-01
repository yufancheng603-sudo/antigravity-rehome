use crate::core::{
    discovery::current_source_os,
    error::{ErrorCode, RehomeError},
    models::{
        BridgeVerificationRequirements, ChangeKind, FileConflictResolution, PackagePreview,
        PlannedOperation, PlannedSession, ReferenceRewrite, ReferenceRewriteKind, RestorePlan,
        SessionAction, SourceOs, TargetInventory,
    },
    package::{inspect_package_metadata_fast, sha256_file},
    paths::{
        agents_skills_root, allocate_project_dir_names, canonical_path_key, normal_project_path,
        normalize_entry, uri_to_local_path,
    },
};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const SUMMARIES_METADATA_SOURCE: &str = "antigravity/metadata/summaries.json";
pub const AGYHUB_PROTO_OPERATION: &str = "antigravity/metadata/agyhub_summaries.pb";
pub const PLUGINS_CONFIG_SOURCE: &str = "antigravity/metadata/plugins_config.json";
const METADATA_PREFIX: &str = "antigravity/metadata/";

pub fn build_restore_plan(
    package: &PackagePreview,
    target: &TargetInventory,
    projects_root: &Path,
) -> Result<RestorePlan, RehomeError> {
    build_restore_plan_with_conflict_resolution(package, target, projects_root, None)
}

pub fn build_restore_plan_with_conflict_resolution(
    package: &PackagePreview,
    target: &TargetInventory,
    projects_root: &Path,
    conflict_resolution: Option<FileConflictResolution>,
) -> Result<RestorePlan, RehomeError> {
    let verified = inspect_package_metadata_fast(&package.package_path, |_| {})?;
    if !verified.preview.checksum_valid {
        return Err(RehomeError::new(
            ErrorCode::ChecksumMismatch,
            "package checksum verification failed",
        ));
    }
    if verified.preview.forbidden_files_total > 0 {
        return Err(RehomeError::new(
            ErrorCode::PackageInvalid,
            "package contains forbidden files",
        ));
    }
    if !verified
        .preview
        .archive_hash
        .eq_ignore_ascii_case(&package.archive_hash)
    {
        return Err(RehomeError::new(
            ErrorCode::PackageInvalid,
            "package archive changed after restore planning",
        ));
    }

    let target_os = target.target_os;
    let native_os = current_source_os();
    let target_home = if target_os == native_os {
        fs::canonicalize(&target.gemini_home).unwrap_or_else(|_| target.gemini_home.clone())
    } else {
        target.gemini_home.clone()
    };
    let proj_root = if target_os == native_os {
        fs::canonicalize(projects_root).unwrap_or_else(|_| projects_root.to_path_buf())
    } else {
        projects_root.to_path_buf()
    };

    let th_key = canonical_path_key(&target_home.to_string_lossy());
    let pr_key = canonical_path_key(&proj_root.to_string_lossy());
    if th_key == pr_key
        || th_key.starts_with(&format!("{pr_key}/"))
        || pr_key.starts_with(&format!("{th_key}/"))
    {
        return Err(restore_failed(
            "target Antigravity home and projects root must not overlap",
        ));
    }

    let manifest = &verified.preview.manifest;
    let project_tuples: Vec<(Uuid, String, String)> = manifest
        .projects
        .iter()
        .map(|p| (p.project_id, p.name.clone(), p.source_path.clone()))
        .collect();
    let dir_names = allocate_project_dir_names(&project_tuples);

    let mut project_targets: BTreeMap<Uuid, PathBuf> = BTreeMap::new();
    let mut rewrites: Vec<ReferenceRewrite> = Vec::new();

    for proj in &manifest.projects {
        let dir_name = &dir_names[&proj.project_id];
        let dst_dir = join_relative(&proj_root, dir_name, target_os)?;
        let dst_str =
            normal_project_path(&dst_dir).unwrap_or_else(|_| dst_dir.to_string_lossy().into_owned());
        project_targets.insert(proj.project_id, dst_dir);

        let mut seen_src = HashSet::new();
        let mut candidates = Vec::new();
        if !proj.source_path.is_empty() {
            candidates.push(proj.source_path.clone());
        }
        if let Some(uri) = &proj.folder_uri {
            if let Some(lp) = uri_to_local_path(uri) {
                candidates.push(lp);
            }
        }
        for src_cand in candidates {
            if seen_src.insert(canonical_path_key(&src_cand)) {
                rewrites.push(ReferenceRewrite {
                    kind: ReferenceRewriteKind::ProjectPath,
                    from: src_cand,
                    to: dst_str.clone(),
                    project_id: Some(proj.project_id),
                    target_dir_name: Some(dir_name.clone()),
                });
            }
        }
    }

    if !manifest.source_gemini_home.is_empty() {
        let dst_home_str = normal_project_path(&target_home)
            .unwrap_or_else(|_| target_home.to_string_lossy().into_owned());
        rewrites.push(ReferenceRewrite {
            kind: ReferenceRewriteKind::GeminiHome,
            from: manifest.source_gemini_home.clone(),
            to: dst_home_str,
            project_id: None,
            target_dir_name: None,
        });
    }

    let mut operations = Vec::new();
    let mut sessions = Vec::new();
    let mut required_bytes = 0_u64;
    let mut consumed = HashSet::new();

    // 1. Project files
    for proj in &manifest.projects {
        let dst_dir = &project_targets[&proj.project_id];
        let prefix = format!("{}/", proj.archive_path);
        for (source, payload) in &verified.payloads {
            let Some(rel) = source.strip_prefix(&prefix) else {
                continue;
            };
            let target_file = join_relative(dst_dir, rel, target_os)?;
            let op = classify_target(
                source,
                target_file,
                &payload.content_hash,
                target_os == native_os,
                conflict_resolution,
                "project_file",
            )?;
            if matches!(op.action, ChangeKind::Add | ChangeKind::Update) {
                required_bytes = required_bytes.saturating_add(payload.size_bytes);
            }
            operations.push(op);
            consumed.insert(source.clone());
        }
    }

    // 2. Conversations (.db)
    for conv in &manifest.conversations {
        let payload = verified.payloads.get(&conv.archive_path).ok_or_else(|| {
            RehomeError::new(
                ErrorCode::PackageInvalid,
                "manifest conversation references a missing payload",
            )
        })?;
        let rel = conv
            .archive_path
            .strip_prefix("antigravity/")
            .ok_or_else(|| restore_failed("malformed conversation archive path"))?;
        let target_db = join_relative(&target_home.join("antigravity"), rel, target_os)?;
        let (action_s, op) = if target_os != native_os || !target_db.exists() {
            required_bytes = required_bytes.saturating_add(payload.size_bytes);
            (
                SessionAction::Import,
                PlannedOperation {
                    package_source: conv.archive_path.clone(),
                    target: target_db.clone(),
                    expected_previous_hash: None,
                    action: ChangeKind::Add,
                    rollback_required: true,
                    category: "conversation_db".to_owned(),
                },
            )
        } else {
            let prev = sha256_file(&target_db)?;
            if prev.eq_ignore_ascii_case(&payload.content_hash) && rewrites.is_empty() {
                (
                    SessionAction::Skip,
                    PlannedOperation {
                        package_source: conv.archive_path.clone(),
                        target: target_db.clone(),
                        expected_previous_hash: Some(prev),
                        action: ChangeKind::Unchanged,
                        rollback_required: false,
                        category: "conversation_db".to_owned(),
                    },
                )
            } else {
                match conflict_resolution {
                    Some(FileConflictResolution::KeepExisting) => (
                        SessionAction::Skip,
                        PlannedOperation {
                            package_source: conv.archive_path.clone(),
                            target: target_db.clone(),
                            expected_previous_hash: Some(prev),
                            action: ChangeKind::Preserve,
                            rollback_required: false,
                            category: "conversation_db".to_owned(),
                        },
                    ),
                    Some(FileConflictResolution::UsePackage) => {
                        required_bytes = required_bytes.saturating_add(payload.size_bytes);
                        (
                            SessionAction::Update,
                            PlannedOperation {
                                package_source: conv.archive_path.clone(),
                                target: target_db.clone(),
                                expected_previous_hash: Some(prev),
                                action: ChangeKind::Update,
                                rollback_required: true,
                                category: "conversation_db".to_owned(),
                            },
                        )
                    }
                    None => (
                        SessionAction::Update,
                        PlannedOperation {
                            package_source: conv.archive_path.clone(),
                            target: target_db.clone(),
                            expected_previous_hash: Some(prev),
                            action: ChangeKind::Conflict,
                            rollback_required: false,
                            category: "conversation_db".to_owned(),
                        },
                    ),
                }
            }
        };
        operations.push(op);
        sessions.push(PlannedSession {
            package_source: conv.archive_path.clone(),
            target: target_db,
            source_task_id: conv.task_id,
            target_task_id: conv.task_id,
            title: conv.title.clone(),
            source_content_hash: payload.content_hash.clone(),
            expected_final_content_hash: payload.content_hash.clone(),
            action: action_s,
        });
        consumed.insert(conv.archive_path.clone());
    }

    // 3. Remaining regular files (project JSONs, brain, annotations, chapter_titles, voice_chats, skills, plugins, mcp)
    for (source, payload) in &verified.payloads {
        if consumed.contains(source) || source.starts_with(METADATA_PREFIX) {
            continue;
        }
        let (target_file, category) = if let Some(rel) = source.strip_prefix("antigravity/config/projects/") {
            (
                join_relative(&target_home.join("config").join("projects"), rel, target_os)?,
                "project_config",
            )
        } else if let Some(rel) = source.strip_prefix("antigravity/config/") {
            let cat = if rel.starts_with("plugins/") {
                "plugin_file"
            } else if rel.starts_with("skills/") {
                "skill_file"
            } else {
                "config_file"
            };
            (join_relative(&target_home.join("config"), rel, target_os)?, cat)
        } else if let Some(rel) = source.strip_prefix("antigravity/") {
            let cat = if rel.starts_with("brain/") {
                "brain_file"
            } else {
                "companion_file"
            };
            (join_relative(&target_home.join("antigravity"), rel, target_os)?, cat)
        } else if let Some(rel) = source.strip_prefix("agents/skills/") {
            let skills_root = agents_skills_root(&target_home)?;
            (join_relative(&skills_root, rel, target_os)?, "skill_file")
        } else {
            return Err(RehomeError::new(
                ErrorCode::PackageInvalid,
                format!("unrecognized package namespace: {source}"),
            ));
        };

        let op = classify_target(
            source,
            target_file,
            &payload.content_hash,
            target_os == native_os,
            conflict_resolution,
            category,
        )?;
        if matches!(op.action, ChangeKind::Add | ChangeKind::Update) {
            required_bytes = required_bytes.saturating_add(payload.size_bytes);
        }
        operations.push(op);
        consumed.insert(source.clone());
    }

    // 4. Bridge merge operations (summaries DB, agyhub_summaries_proto.pb, config.json) so backup.rs snapshots them!
    let mut bridge_verification = BridgeVerificationRequirements::default();
    let has_active_sessions = sessions.iter().any(|s| s.action != SessionAction::Skip);
    if has_active_sessions && verified.payloads.contains_key(SUMMARIES_METADATA_SOURCE) {
        let sdb_target = target_home
            .join("antigravity")
            .join("conversation_summaries.db");
        let (sdb_action, sdb_prev) = target_merge_state(&sdb_target, target_os == native_os)?;
        operations.push(PlannedOperation {
            package_source: SUMMARIES_METADATA_SOURCE.to_owned(),
            target: sdb_target.clone(),
            expected_previous_hash: sdb_prev,
            action: sdb_action,
            rollback_required: true,
            category: "bridge_summaries_db".to_owned(),
        });
        bridge_verification.summaries_database = Some(sdb_target);

        let pb_target = target_home
            .join("antigravity")
            .join("agyhub_summaries_proto.pb");
        let (pb_action, pb_prev) = target_merge_state(&pb_target, target_os == native_os)?;
        operations.push(PlannedOperation {
            package_source: AGYHUB_PROTO_OPERATION.to_owned(),
            target: pb_target.clone(),
            expected_previous_hash: pb_prev,
            action: pb_action,
            rollback_required: true,
            category: "bridge_agyhub_pb".to_owned(),
        });
        bridge_verification.agyhub_proto = Some(pb_target);
    }

    if verified.payloads.contains_key(PLUGINS_CONFIG_SOURCE) {
        let cfg_target = target_home.join("config").join("config.json");
        let (cfg_action, cfg_prev) = target_merge_state(&cfg_target, target_os == native_os)?;
        operations.push(PlannedOperation {
            package_source: PLUGINS_CONFIG_SOURCE.to_owned(),
            target: cfg_target.clone(),
            expected_previous_hash: cfg_prev,
            action: cfg_action,
            rollback_required: true,
            category: "bridge_config_json".to_owned(),
        });
        bridge_verification.config_json = Some(cfg_target);
    }

    let conflict_count = operations
        .iter()
        .filter(|op| op.action == ChangeKind::Conflict)
        .count() as u64;

    let plan = RestorePlan {
        plan_id: Uuid::new_v4(),
        package_path: verified.preview.package_path,
        package_id: manifest.package_id,
        archive_hash: verified.preview.archive_hash,
        target_gemini_home: target_home,
        target_os,
        projects_root: proj_root,
        operations,
        sessions,
        reference_rewrites: rewrites,
        project_targets,
        bridge_verification,
        conflict_count,
        required_bytes,
    };
    crate::core::plan_store::store(&plan)?;
    Ok(plan)
}

fn target_merge_state(
    target: &Path,
    inspect_local: bool,
) -> Result<(ChangeKind, Option<String>), RehomeError> {
    if !inspect_local {
        return Ok((ChangeKind::Add, None));
    }
    match fs::symlink_metadata(target) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            Ok((ChangeKind::Update, Some(sha256_file(target)?)))
        }
        Ok(_) => Err(restore_failed(format!(
            "merge target is not a regular file: {}",
            target.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((ChangeKind::Add, None)),
        Err(e) => Err(restore_failed(format!(
            "could not inspect merge target {}: {e}",
            target.display()
        ))),
    }
}

fn classify_target(
    package_source: &str,
    target_path: PathBuf,
    expected_hash: &str,
    inspect_local: bool,
    conflict_resolution: Option<FileConflictResolution>,
    category: &str,
) -> Result<PlannedOperation, RehomeError> {
    if !inspect_local {
        return Ok(PlannedOperation {
            package_source: package_source.to_owned(),
            target: target_path,
            expected_previous_hash: None,
            action: ChangeKind::Add,
            rollback_required: true,
            category: category.to_owned(),
        });
    }
    match fs::symlink_metadata(&target_path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PlannedOperation {
            package_source: package_source.to_owned(),
            target: target_path,
            expected_previous_hash: None,
            action: ChangeKind::Add,
            rollback_required: true,
            category: category.to_owned(),
        }),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Ok(PlannedOperation {
            package_source: package_source.to_owned(),
            target: target_path,
            expected_previous_hash: None,
            action: ChangeKind::Conflict,
            rollback_required: false,
            category: category.to_owned(),
        }),
        Ok(_) => {
            let prev = sha256_file(&target_path)?;
            if prev.eq_ignore_ascii_case(expected_hash) {
                return Ok(PlannedOperation {
                    package_source: package_source.to_owned(),
                    target: target_path,
                    expected_previous_hash: Some(prev),
                    action: ChangeKind::Unchanged,
                    rollback_required: false,
                    category: category.to_owned(),
                });
            }
            let (action, rollback_required) = match conflict_resolution {
                Some(FileConflictResolution::KeepExisting) => (ChangeKind::Preserve, false),
                Some(FileConflictResolution::UsePackage) => (ChangeKind::Update, true),
                None => (ChangeKind::Conflict, false),
            };
            Ok(PlannedOperation {
                package_source: package_source.to_owned(),
                target: target_path,
                expected_previous_hash: Some(prev),
                action,
                rollback_required,
                category: category.to_owned(),
            })
        }
        Err(e) => Err(restore_failed(format!(
            "could not inspect target {}: {e}",
            target_path.display()
        ))),
    }
}

fn join_relative(root: &Path, relative: &str, target_os: SourceOs) -> Result<PathBuf, RehomeError> {
    let norm = normalize_entry(Path::new(relative))?;
    if target_os == current_source_os() {
        Ok(norm
            .split('/')
            .fold(root.to_path_buf(), |acc, part| acc.join(part)))
    } else if target_os == SourceOs::Macos {
        let base = root.to_string_lossy().replace('\\', "/");
        let base = base.trim_end_matches('/');
        Ok(PathBuf::from(format!("{base}/{norm}")))
    } else {
        let base = root.to_string_lossy().replace('/', "\\");
        let base = base.trim_end_matches('\\');
        let rel_win = norm.replace('/', "\\");
        Ok(PathBuf::from(format!("{base}\\{rel_win}")))
    }
}

fn restore_failed(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::RestoreFailed, message)
}
