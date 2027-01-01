use crate::core::{
    discovery::discover_antigravity_for_packaging,
    error::{ErrorCode, RehomeError},
    exclusions::{
        is_forbidden, is_forbidden_brain_path, is_forbidden_plugin_path, is_forbidden_project_path,
        EXCLUSION_RULES,
    },
    models::{
        AntigravityInventory, BasePackageMatch, ContentCounts, ConversationEntry,
        CreatePackageReport, CreatePackageRequest, ExclusionSummary, MigrationProgress,
        PackageManifest, PackageMode, PackagePreview, ProgressPhase, ProjectEntry,
    },
    paths::{normal_project_path, normalize_entry},
    progress::ProgressTracker,
    protobuf_wire::extract_proto_media,
    v2_archive::{
        append_or_compact_v2_overlay, encode_png_to_apng, inspect_v2_package, is_v2_archive,
        read_v2_metadata_fast, write_v2_new_archive, NewBlobInput, ParsedV2Metadata,
        V2EntryRecord, V2_SCHEMA_VERSION,
    },
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::{DateTime, SecondsFormat, Utc};
use rayon::prelude::*;
use rusqlite::{backup::Backup, types::ValueRef, Connection, OpenFlags};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;
use walkdir::WalkDir;
use zip::ZipArchive;

pub const FORMAT: &str = "antigravity-rehome";
pub const SCHEMA_VERSION: u32 = 1;
pub const CURRENT_SCHEMA_VERSION: u32 = V2_SCHEMA_VERSION;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_CONTROL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHECKSUM_FILE_BYTES: u64 = 64 * 1024 * 1024;
const STREAM_BUFFER_BYTES: usize = 256 * 1024;

pub(crate) enum VerifyProgress {
    ArchiveHashStart { file_name: String, total_bytes: u64 },
    ArchiveHashBytes(u64),
    Totals { files: u64, bytes: u64 },
    Bytes(u64),
    FileDone(String),
}

#[derive(Debug, Clone)]
pub(crate) struct VerifiedPayload {
    pub content_hash: String,
    pub size_bytes: u64,
}

#[derive(Debug)]
pub(crate) struct VerifiedPackage {
    pub preview: PackagePreview,
    pub payloads: BTreeMap<String, VerifiedPayload>,
}

impl VerifiedPackage {
    pub(crate) fn open_archive(&self) -> Result<ZipArchive<fs::File>, RehomeError> {
        let file = fs::File::open(&self.preview.package_path).map_err(|error| {
            package_invalid(format!("could not open package: {error}"))
        })?;
        ZipArchive::new(file)
            .map_err(|error| package_invalid(format!("invalid ZIP container: {error}")))
    }
}

pub fn create_package(request: CreatePackageRequest) -> Result<CreatePackageReport, RehomeError> {
    let (report, _) = create_package_with_overwrite(request, false, false, |_| {})?;
    Ok(report)
}

pub fn create_package_replacing(
    request: CreatePackageRequest,
) -> Result<CreatePackageReport, RehomeError> {
    create_package_replacing_observed(request, |_| {})
}

pub fn create_package_replacing_observed(
    request: CreatePackageRequest,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<CreatePackageReport, RehomeError> {
    let (report, _) = create_package_with_overwrite(request, true, false, on_progress)?;
    Ok(report)
}

pub(crate) fn create_and_verify_package_replacing_observed(
    request: CreatePackageRequest,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<(CreatePackageReport, PackagePreview), RehomeError> {
    let (report, preview) = create_package_with_overwrite(request, true, true, on_progress)?;
    let preview = preview.ok_or_else(|| package_invalid("package verification did not run"))?;
    Ok((report, preview))
}

pub fn match_base_package(
    base_package_path: &Path,
    inventory: &AntigravityInventory,
) -> Result<BasePackageMatch, RehomeError> {
    match_base_package_observed(base_package_path, inventory, |_| {})
}

pub fn match_base_package_observed(
    base_package_path: &Path,
    inventory: &AntigravityInventory,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<BasePackageMatch, RehomeError> {
    let mut tracker = ProgressTracker::new(ProgressPhase::Scanning, on_progress);
    let verified = inspect_package_metadata_fast(base_package_path, |ev| match ev {
        VerifyProgress::ArchiveHashStart {
            file_name,
            total_bytes,
        } => {
            tracker.enter_phase_with_totals(
                ProgressPhase::Scanning,
                2.0,
                45.0,
                1,
                total_bytes,
                Some(file_name),
            );
        }
        VerifyProgress::ArchiveHashBytes(n) => tracker.advance_bytes(n),
        VerifyProgress::Totals { files, bytes } => {
            tracker.enter_phase_with_totals(
                ProgressPhase::Verifying,
                45.0,
                85.0,
                files,
                bytes,
                None,
            );
        }
        VerifyProgress::Bytes(n) => tracker.advance_bytes(n),
        VerifyProgress::FileDone(name) => tracker.complete_file(name, 0),
    })?;
    if !verified.preview.checksum_valid {
        return Err(RehomeError::new(
            ErrorCode::ChecksumMismatch,
            "existing package checksum verification failed",
        ));
    }
    if verified.preview.forbidden_files_total > 0 {
        return Err(package_invalid("existing package contains forbidden files"));
    }
    if verified.preview.manifest.source_os != inventory.source_os {
        return Err(package_invalid(
            "existing package was created on a different operating system and cannot be incrementally updated here",
        ));
    }

    tracker.enter_phase_with_totals(
        ProgressPhase::Preparing,
        85.0,
        99.0,
        inventory.conversations.len() as u64,
        0,
        Some("manifest.json".to_owned()),
    );

    let manifest = &verified.preview.manifest;
    let base_created_at = DateTime::parse_from_rfc3339(&manifest.created_at)
        .ok()
        .map(|dt| dt.with_timezone(&Utc));
    let agy_dir = inventory.gemini_home.join("antigravity");

    let old_project_ids: HashSet<Uuid> = manifest.projects.iter().map(|p| p.project_id).collect();
    let mut matched_project_ids = Vec::new();
    let mut new_project_ids = Vec::new();
    for proj in &inventory.projects {
        if proj.is_sidecar_only || !proj.source_available {
            continue;
        }
        if old_project_ids.contains(&proj.project_id) {
            matched_project_ids.push(proj.project_id);
        } else {
            new_project_ids.push(proj.project_id);
        }
    }
    let missing_projects_count = old_project_ids
        .len()
        .saturating_sub(matched_project_ids.len());

    let old_convs: HashMap<Uuid, &ConversationEntry> = manifest
        .conversations
        .iter()
        .map(|c| (c.task_id, c))
        .collect();
    let mut matched_conversation_ids = Vec::new();
    let mut new_conversation_ids = Vec::new();
    let mut updated_conversation_ids = Vec::new();
    for conv in &inventory.conversations {
        if let Some(old_conv) = old_convs.get(&conv.task_id) {
            matched_conversation_ids.push(conv.task_id);
            let meta_changed =
                old_conv.updated_at != conv.updated_at || old_conv.step_count != conv.step_count;
            let file_newer = base_created_at.is_some_and(|created| {
                let src_db = agy_dir
                    .join("conversations")
                    .join(format!("{}.db", conv.task_id));
                let db_newer = fs::metadata(&src_db)
                    .and_then(|m| m.modified())
                    .map(|mt| DateTime::<Utc>::from(mt) > created + chrono::Duration::seconds(1))
                    .unwrap_or(false);
                let mut wal_os = src_db.as_os_str().to_owned();
                wal_os.push("-wal");
                let wal_newer = fs::metadata(Path::new(&wal_os))
                    .and_then(|m| m.modified())
                    .map(|mt| DateTime::<Utc>::from(mt) > created + chrono::Duration::seconds(1))
                    .unwrap_or(false);
                db_newer || wal_newer
            });
            if meta_changed || file_newer {
                updated_conversation_ids.push(conv.task_id);
            }
        } else {
            new_conversation_ids.push(conv.task_id);
        }
        tracker.complete_file(conv.archive_path.clone(), 0);
    }
    let missing_conversations_count = old_convs
        .len()
        .saturating_sub(matched_conversation_ids.len());

    let old_skills: HashSet<&str> = manifest.skills.iter().map(String::as_str).collect();
    let matched_skill_ids = inventory
        .skills
        .iter()
        .filter(|s| old_skills.contains(s.name.as_str()))
        .map(|s| s.content_id)
        .collect();

    let old_plugins: HashSet<&str> = manifest.plugins.iter().map(String::as_str).collect();
    let matched_plugin_ids = inventory
        .plugins
        .iter()
        .filter(|p| old_plugins.contains(p.name.as_str()))
        .map(|p| p.content_id)
        .collect();

    let old_images: HashSet<String> = manifest
        .generated_images
        .iter()
        .map(|s| s.replace('\\', "/"))
        .collect();
    let matched_generated_image_ids = inventory
        .generated_images
        .iter()
        .filter(|img| old_images.contains(&img.relative_path.replace('\\', "/")))
        .map(|img| img.content_id)
        .collect();

    let include_brain_logs = verified
        .preview
        .entries
        .iter()
        .any(|e| e.contains("/.system_generated/logs/"));

    tracker.finish();

    Ok(BasePackageMatch {
        package_path: verified.preview.package_path,
        package_id: manifest.package_id,
        archive_hash: verified.preview.archive_hash,
        created_at: manifest.created_at.clone(),
        source_os: manifest.source_os,
        previous_counts: manifest.counts.clone(),
        matched_project_ids,
        matched_conversation_ids,
        matched_skill_ids,
        matched_plugin_ids,
        matched_generated_image_ids,
        include_mcp_config: manifest.include_mcp_config && inventory.mcp_config_path.is_some(),
        include_brain_logs,
        new_conversation_ids,
        updated_conversation_ids,
        new_project_ids,
        missing_projects_count,
        missing_conversations_count,
    })
}

struct V2BaseLookup {
    package_path: PathBuf,
    parsed: ParsedV2Metadata,
    created_at_utc: Option<DateTime<Utc>>,
    entries_by_path: HashMap<String, V2EntryRecord>,
    conversations: HashMap<Uuid, ConversationEntry>,
}

impl V2BaseLookup {
    fn open(path: &Path) -> Result<Self, RehomeError> {
        let parsed = read_v2_metadata_fast(path)?;
        let created_at_utc = DateTime::parse_from_rfc3339(&parsed.index.manifest.created_at)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));
        let entries_by_path = parsed
            .index
            .entries
            .iter()
            .map(|e| (e.path.clone(), e.clone()))
            .collect();
        let conversations = parsed
            .index
            .manifest
            .conversations
            .iter()
            .map(|c| (c.task_id, c.clone()))
            .collect();
        Ok(Self {
            package_path: path.to_path_buf(),
            parsed,
            created_at_utc,
            entries_by_path,
            conversations,
        })
    }

    fn can_reuse_conversation_db(&self, conv: &ConversationEntry, src_db: &Path) -> bool {
        let Some(old_conv) = self.conversations.get(&conv.task_id) else {
            return false;
        };
        if !self.entries_by_path.contains_key(&conv.archive_path) {
            return false;
        }
        if old_conv.updated_at != conv.updated_at || old_conv.step_count != conv.step_count {
            return false;
        }
        let Some(base_created_at) = self.created_at_utc else {
            return false;
        };
        let cutoff = base_created_at - chrono::Duration::seconds(5);
        let Ok(db_mtime) = fs::metadata(src_db).and_then(|m| m.modified()) else {
            return false;
        };
        if DateTime::<Utc>::from(db_mtime) >= cutoff {
            return false;
        }
        let mut wal_os = src_db.as_os_str().to_owned();
        wal_os.push("-wal");
        if let Ok(wal_meta) = fs::metadata(Path::new(&wal_os)) {
            let Ok(wal_mtime) = wal_meta.modified() else {
                return false;
            };
            if DateTime::<Utc>::from(wal_mtime) >= cutoff {
                return false;
            }
        }
        true
    }
}

struct PendingLocalFile {
    archive_path: String,
    source_path: PathBuf,
    size: u64,
    candidate_reuse: Option<V2EntryRecord>,
}

fn create_package_with_overwrite(
    request: CreatePackageRequest,
    replace_existing: bool,
    verify_after_write: bool,
    on_progress: impl FnMut(MigrationProgress) + Send,
) -> Result<(CreatePackageReport, Option<PackagePreview>), RehomeError> {
    if request.output_path.exists() && !replace_existing {
        return Err(package_invalid(format!(
            "output package already exists: {}",
            request.output_path.display()
        )));
    }
    if !request
        .output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("rehome"))
    {
        return Err(package_invalid(
            "selected package must use the .rehome extension",
        ));
    }

    let mut tracker = ProgressTracker::new(ProgressPhase::Scanning, on_progress);
    tracker.enter_phase(ProgressPhase::Scanning, 2.0, 8.0, true, None);

    let inventory = discover_antigravity_for_packaging(Some(request.gemini_home.clone()))?;
    let agy_dir = inventory.gemini_home.join("antigravity");
    let cfg_dir = inventory.gemini_home.join("config");

    // Load v2 base metadata in ~2ms (or legacy v1 parent ID when upgrading from v1!)
    let mut base_v2: Option<V2BaseLookup> = None;
    let mut parent_package_id: Option<Uuid> = None;
    if let Some(base_path) = &request.base_package_path {
        if is_v2_archive(base_path)? {
            let lookup = V2BaseLookup::open(base_path)?;
            if lookup.parsed.index.manifest.source_os != inventory.source_os {
                return Err(package_invalid(
                    "existing base package was created on a different operating system",
                ));
            }
            parent_package_id = Some(lookup.parsed.index.manifest.package_id);
            base_v2 = Some(lookup);
        } else {
            let legacy = inspect_package_metadata_fast(base_path, |_| {})?;
            if !legacy.preview.checksum_valid {
                return Err(RehomeError::new(
                    ErrorCode::ChecksumMismatch,
                    "existing legacy base package checksum verification failed",
                ));
            }
            if legacy.preview.manifest.source_os != inventory.source_os {
                return Err(package_invalid(
                    "existing base package was created on a different operating system",
                ));
            }
            parent_package_id = Some(legacy.preview.manifest.package_id);
        }
    }

    let projects_by_id: HashMap<Uuid, &ProjectEntry> = inventory
        .projects
        .iter()
        .map(|p| (p.project_id, p))
        .collect();
    let convs_by_id: HashMap<Uuid, &ConversationEntry> = inventory
        .conversations
        .iter()
        .map(|c| (c.task_id, c))
        .collect();

    let mut selected_project_ids = Vec::new();
    let mut seen_projects = HashSet::new();
    for pid in &request.project_ids {
        let proj = projects_by_id.get(pid).ok_or_else(|| {
            RehomeError::new(
                ErrorCode::ProjectConflict,
                format!("unknown project ID: {pid}"),
            )
        })?;
        if proj.is_sidecar_only || !proj.source_available {
            return Err(RehomeError::new(
                ErrorCode::ProjectConflict,
                format!(
                    "project folder is unavailable ({}); select its conversations instead",
                    proj.source_path
                ),
            ));
        }
        if seen_projects.insert(*pid) {
            selected_project_ids.push(*pid);
        }
    }

    // Automatically include child/subagent trajectories linked via conversation_parents
    let mut selected_conv_ids = HashSet::new();
    let mut queue: VecDeque<Uuid> = request.conversation_ids.iter().copied().collect();
    while let Some(cid) = queue.pop_front() {
        let conv = convs_by_id
            .get(&cid)
            .ok_or_else(|| package_invalid(format!("unknown conversation ID: {cid}")))?;
        if !selected_conv_ids.insert(cid) {
            continue;
        }
        if let Some(cls) = &conv.classification {
            for &child in &cls.child_task_ids {
                if convs_by_id.contains_key(&child) && !selected_conv_ids.contains(&child) {
                    queue.push_back(child);
                }
            }
        }
    }

    let output_parent = request
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent).map_err(io_package_error)?;
    let resolved_out_parent =
        fs::canonicalize(output_parent).unwrap_or_else(|_| output_parent.to_path_buf());
    for pid in &selected_project_ids {
        let proj_path = PathBuf::from(&projects_by_id[pid].source_path);
        let canon_proj = fs::canonicalize(&proj_path).unwrap_or(proj_path);
        if resolved_out_parent.starts_with(&canon_proj) {
            return Err(package_invalid(format!(
                "private staging cannot be inside selected project directory: {}",
                canon_proj.display()
            )));
        }
    }

    let mut sorted_cids: Vec<Uuid> = selected_conv_ids.iter().copied().collect();
    sorted_cids.sort();

    let mut counts = ContentCounts::default();
    let mut excluded_files = 0_u64;
    let excluded_bytes = 0_u64;

    struct LocalAccumulator<'a> {
        base_v2: Option<&'a V2BaseLookup>,
        seen_arc_paths: HashSet<String>,
        reused_entries: Vec<V2EntryRecord>,
        pending_local_files: Vec<PendingLocalFile>,
    }

    impl<'a> LocalAccumulator<'a> {
        fn register_local(&mut self, arc_raw: &str, src_path: &Path) -> Result<u64, RehomeError> {
            let meta = fs::metadata(src_path).map_err(io_package_error)?;
            self.register_local_with_meta(arc_raw, src_path, &meta)
        }

        fn register_local_with_meta(
            &mut self,
            arc_raw: &str,
            src_path: &Path,
            meta: &fs::Metadata,
        ) -> Result<u64, RehomeError> {
            let norm = normalize_entry(Path::new(arc_raw))?;
            let sz = meta.len();
            if !self.seen_arc_paths.insert(norm.clone()) {
                return Ok(sz);
            }
            if let Some(base) = self.base_v2 {
                if let Some(old_entry) = base.entries_by_path.get(&norm) {
                    if old_entry.disk_size() == sz {
                        let unmodified_by_mtime = base
                            .created_at_utc
                            .zip(meta.modified().ok())
                            .is_some_and(|(created, mt)| {
                                DateTime::<Utc>::from(mt) < created - chrono::Duration::seconds(5)
                            });
                        if unmodified_by_mtime {
                            self.reused_entries.push(old_entry.clone());
                            return Ok(sz);
                        }
                        self.pending_local_files.push(PendingLocalFile {
                            archive_path: norm,
                            source_path: src_path.to_path_buf(),
                            size: sz,
                            candidate_reuse: Some(old_entry.clone()),
                        });
                        return Ok(sz);
                    }
                }
            }
            self.pending_local_files.push(PendingLocalFile {
                archive_path: norm,
                source_path: src_path.to_path_buf(),
                size: sz,
                candidate_reuse: None,
            });
            Ok(sz)
        }
    }

    let mut acc = LocalAccumulator {
        base_v2: base_v2.as_ref(),
        seen_arc_paths: HashSet::new(),
        reused_entries: Vec::new(),
        pending_local_files: Vec::new(),
    };

    // 1. Walk projects ONCE
    let mut packaged_projects = Vec::new();
    let mut packaged_project_configs = HashSet::new();
    for pid in &selected_project_ids {
        let proj = projects_by_id[pid];
        let src_root = PathBuf::from(&proj.source_path);
        let mut p_files = 0_u64;
        let mut p_bytes = 0_u64;

        let walker = WalkDir::new(&src_root).follow_links(false).into_iter();
        for entry in walker.filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_symlink() {
                return false;
            }
            let Ok(rel) = e.path().strip_prefix(&src_root) else {
                return false;
            };
            !is_forbidden_project_path(rel)
        }) {
            let Ok(entry) = entry else {
                excluded_files += 1;
                continue;
            };
            if entry.depth() == 0 || !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(&src_root)
                .map_err(|_| package_invalid("project file escapes project root"))?;
            let rel_norm = normalize_entry(rel)?;
            let arc_path = format!("projects/{pid}/files/{rel_norm}");
            let meta = entry.metadata().map_err(|e| io_package_error(e.into()))?;
            let sz = acc.register_local_with_meta(&arc_path, entry.path(), &meta)?;
            p_files += 1;
            p_bytes = p_bytes.saturating_add(sz);
        }

        if let Some(cfg_arc) = &proj.config_archive_path {
            if let Some(file_name) = Path::new(cfg_arc).file_name() {
                let cfg_file = cfg_dir.join("projects").join(file_name);
                if cfg_file.is_file() {
                    let _ = acc.register_local(cfg_arc, &cfg_file)?;
                    packaged_project_configs.insert(*pid);
                }
            }
        }

        let mut entry = (*proj).clone();
        entry.file_count = p_files;
        entry.content_bytes = p_bytes;
        packaged_projects.push(entry);
        counts.projects += 1;
        counts.project_files += p_files;
    }

    // 2. Classify conversations (reuse vs parallel SQLite snapshot) + index companions & brain
    let mut convs_to_snapshot: Vec<(&ConversationEntry, PathBuf)> = Vec::new();
    let mut conv_hashes: HashMap<Uuid, String> = HashMap::with_capacity(sorted_cids.len());

    for cid in &sorted_cids {
        let conv = convs_by_id[cid];
        let src_db = agy_dir.join("conversations").join(format!("{cid}.db"));
        if let Some(old_entry) = base_v2
            .as_ref()
            .filter(|b| b.can_reuse_conversation_db(conv, &src_db))
            .and_then(|b| b.entries_by_path.get(&conv.archive_path))
        {
            if acc.seen_arc_paths.insert(old_entry.path.clone()) {
                acc.reused_entries.push(old_entry.clone());
            }
            conv_hashes.insert(*cid, old_entry.sha256.clone());
        } else {
            acc.seen_arc_paths.insert(conv.archive_path.clone());
            convs_to_snapshot.push((conv, src_db));
        }

        if let Some(pid) = conv.project_id {
            if !packaged_project_configs.contains(&pid) {
                if let Some(proj) = projects_by_id.get(&pid) {
                    if let Some(cfg_arc) = &proj.config_archive_path {
                        if let Some(file_name) = Path::new(cfg_arc).file_name() {
                            let cfg_file = cfg_dir.join("projects").join(file_name);
                            if cfg_file.is_file() {
                                let _ = acc.register_local(cfg_arc, &cfg_file)?;
                                packaged_project_configs.insert(pid);
                            }
                        }
                    }
                }
            }
        }

        for sub_rel in [
            format!("annotations/{cid}.pbtxt"),
            format!("chapter_titles/{cid}.pb"),
            format!("voice_chats/{cid}.json"),
            format!("voice_chats/{cid}.meta"),
        ] {
            let companion = agy_dir.join(&sub_rel);
            if let Ok(m) = fs::symlink_metadata(&companion) {
                if !m.file_type().is_symlink() && m.is_file() {
                    let _ = acc.register_local(&format!("antigravity/{sub_rel}"), &companion)?;
                }
            }
        }

        let brain_dir = agy_dir.join("brain").join(cid.to_string());
        if brain_dir.is_dir() {
            let include_logs = request.include_brain_logs;
            let walker = WalkDir::new(&brain_dir).follow_links(false).into_iter();
            for entry in walker.filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                if e.file_type().is_symlink() {
                    return false;
                }
                let Ok(rel) = e.path().strip_prefix(&brain_dir) else {
                    return false;
                };
                !is_forbidden_brain_path(rel, include_logs)
            }) {
                let Ok(entry) = entry else {
                    excluded_files += 1;
                    continue;
                };
                if entry.depth() == 0 || !entry.file_type().is_file() {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(&brain_dir)
                    .map_err(|_| package_invalid("brain file escapes conversation brain root"))?;
                let rel_norm = normalize_entry(rel)?;
                let meta = entry.metadata().map_err(|e| io_package_error(e.into()))?;
                let _ = acc.register_local_with_meta(
                    &format!("antigravity/brain/{cid}/{rel_norm}"),
                    entry.path(),
                    &meta,
                )?;
            }
        }
    }

    // 3. Index skills, plugins, images, MCP
    let mut packaged_skills = Vec::new();
    let user_home = inventory.gemini_home.parent().map(Path::to_path_buf);
    for skill_root in &request.skill_paths {
        let name = skill_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("skill")
            .to_owned();
        let arc_prefix = if let Ok(rel) = skill_root.strip_prefix(cfg_dir.join("skills")) {
            format!("antigravity/config/skills/{}", normalize_entry(rel)?)
        } else if let Some(rel) = user_home
            .as_ref()
            .and_then(|h| skill_root.strip_prefix(h.join(".agents").join("skills")).ok())
        {
            format!("agents/skills/{}", normalize_entry(rel)?)
        } else {
            format!("antigravity/config/skills/{name}")
        };
        walk_bundle_files(
            skill_root,
            &arc_prefix,
            false,
            &mut excluded_files,
            &mut |arc, src, meta| acc.register_local_with_meta(arc, src, meta),
        )?;
        packaged_skills.push(name);
        counts.skills += 1;
    }

    let mut packaged_plugins = Vec::new();
    let mut plugins_cfg_export = Map::new();
    let full_cfg: Value = fs::read_to_string(cfg_dir.join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    for plugin_root in &request.plugin_paths {
        let Some(name) = plugin_root
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let arc_prefix = format!("antigravity/config/plugins/{name}");
        walk_bundle_files(
            plugin_root,
            &arc_prefix,
            true,
            &mut excluded_files,
            &mut |arc, src, meta| acc.register_local_with_meta(arc, src, meta),
        )?;
        if let Some(entry) = full_cfg.get("plugins").and_then(|p| p.get(&name)) {
            plugins_cfg_export.insert(name.clone(), entry.clone());
        }
        packaged_plugins.push(name);
        counts.plugins += 1;
    }

    let mut packaged_images = Vec::new();
    for img_path in &request.generated_image_paths {
        if let Ok(rel) = img_path.strip_prefix(&agy_dir) {
            let rel_norm = normalize_entry(rel)?;
            let arc = format!("antigravity/{rel_norm}");
            if img_path.is_file() {
                let _ = acc.register_local(&arc, img_path)?;
            }
            packaged_images.push(rel_norm);
            counts.generated_images += 1;
        }
    }

    let mut include_mcp = false;
    if request.include_mcp_config {
        if let Some(mcp_path) = &inventory.mcp_config_path {
            if mcp_path.is_file() {
                let _ = acc.register_local("antigravity/config/mcp_config.json", mcp_path)?;
                include_mcp = true;
            }
        }
    }

    let LocalAccumulator {
        mut seen_arc_paths,
        mut reused_entries,
        pending_local_files,
        ..
    } = acc;

    // Carry forward existing conversation media_cas blobs from base_v2 (O(1) pointer reuse)
    // whenever any conversation DB is reused from base_v2!
    let has_reused_conv = reused_entries
        .iter()
        .any(|e| e.path.starts_with("antigravity/conversations/"));
    if has_reused_conv {
        if let Some(base) = base_v2.as_ref() {
            for entry in &base.parsed.index.entries {
                if entry.path.starts_with("antigravity/metadata/media_cas/")
                    && seen_arc_paths.insert(entry.path.clone())
                {
                    reused_entries.push(entry.clone());
                }
            }
        }
    }

    // 4. PARALLEL STAGING PHASE:
    //    - Parallel SQLite online snapshots (only changed/new conversations!)
    //    - Parallel local file reads & SHA-256 hashing across all CPU cores!
    let total_stage_files =
        (convs_to_snapshot.len() + pending_local_files.len() + reused_entries.len()) as u64;
    let total_stage_bytes: u64 = pending_local_files
        .iter()
        .map(|f| f.size)
        .chain(
            convs_to_snapshot
                .iter()
                .map(|(_, p)| fs::metadata(p).map(|m| m.len()).unwrap_or(0)),
        )
        .fold(0_u64, u64::saturating_add);
    tracker.enter_phase_with_totals(
        ProgressPhase::Staging,
        8.0,
        46.0,
        total_stage_files.max(1),
        total_stage_bytes,
        None,
    );
    // Count already-reused entries immediately in progress
    for r in &reused_entries {
        tracker.complete_file(r.path.clone(), 0);
    }

    let mut new_blobs: Vec<NewBlobInput> = Vec::with_capacity(
        convs_to_snapshot.len() + pending_local_files.len() + sorted_cids.len() + 4,
    );

    if !convs_to_snapshot.is_empty() {
        let staging_dir = TempDir::new().map_err(io_package_error)?;
        let tracker_mtx = Mutex::new(&mut tracker);
        type SnapOut = (
            Uuid,
            NewBlobInput,
            HashMap<String, (&'static str, Vec<u8>, String)>,
        );
        let snap_results: Result<Vec<SnapOut>, RehomeError> = convs_to_snapshot
            .par_iter()
            .map(|(conv, src_db)| {
                let dst_db = staging_dir.path().join(format!("{}.db", conv.task_id));
                let media_map = sqlite_online_snapshot_with_media(src_db, &dst_db, conv.task_id)?;
                let data = fs::read(&dst_db).map_err(io_package_error)?;
                let _ = fs::remove_file(&dst_db);
                let sz = data.len() as u64;
                let digest = sha256_bytes(&data);
                if let Ok(mut t) = tracker_mtx.lock() {
                    t.advance_bytes(sz);
                    t.complete_file(conv.archive_path.clone(), 0);
                }
                Ok((
                    conv.task_id,
                    NewBlobInput {
                        archive_path: conv.archive_path.clone(),
                        sha256: digest,
                        data,
                        sort_hint: None,
                    },
                    media_map,
                ))
            })
            .collect();
        for (cid, blob, media_map) in snap_results? {
            conv_hashes.insert(cid, blob.sha256.clone());
            new_blobs.push(blob);
            for (sha_hex, (ext, bytes, hint)) in media_map {
                let arc = format!("antigravity/metadata/media_cas/{sha_hex}.{ext}");
                if seen_arc_paths.insert(arc.clone()) {
                    new_blobs.push(NewBlobInput {
                        archive_path: arc,
                        sha256: sha_hex,
                        data: bytes,
                        sort_hint: Some(hint),
                    });
                }
            }
        }
    }

    if !pending_local_files.is_empty() {
        let tracker_mtx = Mutex::new(&mut tracker);
        enum ReadOutcome {
            Reused(V2EntryRecord),
            Fresh(NewBlobInput),
        }
        let read_results: Result<Vec<ReadOutcome>, RehomeError> = pending_local_files
            .into_par_iter()
            .map(|item| {
                let data = fs::read(&item.source_path).map_err(io_package_error)?;
                let sz = data.len() as u64;
                let digest = sha256_bytes(&data);
                if let Ok(mut t) = tracker_mtx.lock() {
                    t.advance_bytes(sz);
                    t.complete_file(item.archive_path.clone(), 0);
                }
                if let Some(old_entry) = item.candidate_reuse {
                    let matches = if old_entry.unpacked_png {
                        old_entry.disk_size() == sz
                            && encode_png_to_apng(&data).is_some_and(|apng| {
                                sha256_bytes(&apng).eq_ignore_ascii_case(&old_entry.sha256)
                            })
                    } else {
                        old_entry.size == sz && old_entry.sha256.eq_ignore_ascii_case(&digest)
                    };
                    if matches {
                        return Ok(ReadOutcome::Reused(old_entry));
                    }
                }
                Ok(ReadOutcome::Fresh(NewBlobInput {
                    archive_path: item.archive_path,
                    sha256: digest,
                    data,
                    sort_hint: None,
                }))
            })
            .collect();
        for outcome in read_results? {
            match outcome {
                ReadOutcome::Reused(entry) => reused_entries.push(entry),
                ReadOutcome::Fresh(blob) => new_blobs.push(blob),
            }
        }
    }

    // Build packaged_convs with exact final hashes
    let mut packaged_convs = Vec::with_capacity(sorted_cids.len());
    for cid in &sorted_cids {
        let mut c_entry = (*convs_by_id[cid]).clone();
        c_entry.content_hash = conv_hashes.remove(cid).unwrap_or_default();
        packaged_convs.push(c_entry);
        counts.conversations += 1;
        counts.sqlite_threads += 1;
    }

    // Export summaries metadata into memory (CAS automatically reuses unchanged raw_summaries/*.pb!)
    if let Some(summaries_db) = &inventory.summaries_db_path {
        if !selected_conv_ids.is_empty() {
            export_summaries_metadata(summaries_db, &selected_conv_ids, &mut new_blobs)?;
        }
    }
    if !plugins_cfg_export.is_empty() {
        let bytes = serde_json::to_vec_pretty(&Value::Object(plugins_cfg_export))
            .map_err(|e| package_invalid(format!("could not serialize plugins config: {e}")))?;
        let digest = sha256_bytes(&bytes);
        new_blobs.push(NewBlobInput {
            archive_path: "antigravity/metadata/plugins_config.json".to_owned(),
            sha256: digest,
            data: bytes,
            sort_hint: None,
        });
    }

    let total_entries = reused_entries.len() + new_blobs.len();
    if total_entries > MAX_ARCHIVE_ENTRIES {
        return Err(package_invalid(
            "package exceeds maximum allowed entry count",
        ));
    }

    let package_id = Uuid::new_v4();
    let source_gemini_home = normal_project_path(&inventory.gemini_home)
        .unwrap_or_else(|_| inventory.gemini_home.to_string_lossy().into_owned());
    let manifest = PackageManifest {
        format: FORMAT.to_owned(),
        schema_version: CURRENT_SCHEMA_VERSION,
        package_id,
        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        source_os: inventory.source_os,
        source_arch: env::consts::ARCH.to_owned(),
        source_device_id: request.source_device_id,
        source_gemini_home,
        mode: PackageMode::Full,
        parent_checkpoint: parent_package_id,
        counts: counts.clone(),
        projects: packaged_projects,
        conversations: packaged_convs,
        exclusions: ExclusionSummary {
            excluded_files,
            excluded_bytes,
            rules: EXCLUSION_RULES.iter().map(|s| (*s).to_owned()).collect(),
        },
        skills: packaged_skills,
        plugins: packaged_plugins,
        generated_images: packaged_images,
        include_mcp_config: include_mcp,
    };

    // 5. PARALLEL SOLID-ZSTD COMPRESSION + WRITE / O(delta) APPEND-ONLY OVERLAY
    let write_bytes_total: u64 = new_blobs
        .iter()
        .map(|b| b.data.len() as u64)
        .fold(0_u64, u64::saturating_add);
    let write_files_total = (new_blobs.len() + reused_entries.len()).max(1) as u64;
    tracker.enter_phase_with_totals(
        ProgressPhase::Writing,
        46.0,
        94.0,
        write_files_total,
        write_bytes_total,
        None,
    );
    // Advance progress immediately for reused entries (instant zero-copy!)
    let reused_count_initial = reused_entries.len();
    if reused_count_initial > 0 {
        for r in &reused_entries {
            tracker.complete_file(r.path.clone(), 0);
        }
    }

    let tracker_mtx = Mutex::new(&mut tracker);
    let on_block_done = |bytes: u64, paths: &[String]| {
        if let Ok(mut t) = tracker_mtx.lock() {
            t.advance_bytes(bytes);
            for p in paths {
                t.complete_file(p.clone(), 0);
            }
        }
    };

    let (bytes_written, _archive_hash, reused_files, updated_files) =
        if let Some(base) = base_v2.as_ref() {
            append_or_compact_v2_overlay(
                &base.package_path,
                &request.output_path,
                &base.parsed,
                manifest,
                reused_entries,
                new_blobs,
                on_block_done,
            )?
        } else {
            write_v2_new_archive(&request.output_path, manifest, new_blobs, on_block_done)?
        };
    drop(tracker_mtx);

    // 6. Fast footer & structural verification (~2ms!)
    let preview = if verify_after_write {
        tracker.enter_phase_with_totals(
            ProgressPhase::Verifying,
            94.0,
            99.0,
            total_entries as u64,
            0,
            Some("ARH2 footer".to_owned()),
        );
        let verified = inspect_v2_package(&request.output_path, false, |ev| {
            if let VerifyProgress::FileDone(name) = ev {
                tracker.complete_file(name, 0);
            }
        })?;
        if !verified.preview.checksum_valid || verified.preview.forbidden_files_total > 0 {
            return Err(package_invalid(
                "newly written v2 package failed structural verification",
            ));
        }
        Some(verified.preview)
    } else {
        None
    };

    tracker.finish();

    Ok((
        CreatePackageReport {
            package_path: request.output_path,
            package_id,
            bytes_written,
            counts,
            reused_files,
            updated_files,
            parent_package_id,
        },
        preview,
    ))
}

fn walk_bundle_files(
    src_root: &Path,
    arc_prefix: &str,
    plugin_mode: bool,
    excluded_files: &mut u64,
    register_local: &mut impl FnMut(&str, &Path, &fs::Metadata) -> Result<u64, RehomeError>,
) -> Result<(), RehomeError> {
    let plugin_name = src_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    let walker = WalkDir::new(src_root).follow_links(false).into_iter();
    for entry in walker.filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_symlink() {
            return false;
        }
        let Ok(rel) = e.path().strip_prefix(src_root) else {
            return false;
        };
        if plugin_mode {
            let scoped = Path::new(&plugin_name).join(rel);
            !is_forbidden_plugin_path(&scoped, e.file_type().is_file().then(|| e.path()))
        } else {
            !is_forbidden_project_path(rel)
        }
    }) {
        let Ok(entry) = entry else {
            *excluded_files += 1;
            continue;
        };
        if entry.depth() == 0 || !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(src_root)
            .map_err(|_| package_invalid("bundle file escapes its root"))?;
        let rel_norm = normalize_entry(rel)?;
        let meta = entry.metadata().map_err(|e| io_package_error(e.into()))?;
        let _ = register_local(&format!("{arc_prefix}/{rel_norm}"), entry.path(), &meta)?;
    }
    Ok(())
}

pub(crate) fn sqlite_online_snapshot_with_media(
    src_db: &Path,
    dst_db: &Path,
    conv_id: Uuid,
) -> Result<HashMap<String, (&'static str, Vec<u8>, String)>, RehomeError> {
    if let Some(parent) = dst_db.parent() {
        fs::create_dir_all(parent).map_err(io_package_error)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(src_db, flags)
        .map_err(|e| package_invalid(format!("could not open SQLite DB {}: {e}", src_db.display())))?;
    let _ = src.busy_timeout(Duration::from_secs(5));
    let mut dst = Connection::open(dst_db)
        .map_err(|e| package_invalid(format!("could not create snapshot DB: {e}")))?;
    let _ = dst.execute_batch(
        "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA locking_mode = EXCLUSIVE;",
    );
    let backup = Backup::new(&src, &mut dst)
        .map_err(|e| package_invalid(format!("could not initialize SQLite backup: {e}")))?;
    backup
        .run_to_completion(4096, Duration::ZERO, None)
        .map_err(|e| package_invalid(format!("SQLite online snapshot failed: {e}")))?;
    drop(backup);

    // Losslessly externalize exact standalone Protobuf wire_type=2 PNG/JPEG/PDF fields across
    // steps & metadata tables into content-addressed `media_cas` (deduplicates across steps,
    // across DBs, and against `brain/` files — re-inlined verbatim on restore!).
    let mut media_with_hints: HashMap<String, (&'static str, Vec<u8>, String)> = HashMap::new();
    let mut extracted_any = false;
    let mut step_updates: Vec<(i64, Vec<(&str, Vec<u8>)>)> = Vec::new();
    if let Ok(mut stmt) = dst.prepare(
        "SELECT idx, metadata, render_info, step_payload FROM steps \
         WHERE length(coalesce(metadata,X'')) >= 4096 \
            OR length(coalesce(render_info,X'')) >= 4096 \
            OR length(coalesce(step_payload,X'')) >= 4096 \
         ORDER BY idx",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
                r.get::<_, Option<Vec<u8>>>(3)?,
            ))
        }) {
            for row in rows.flatten() {
                let idx = row.0;
                let mut col_changes = Vec::new();
                for (cname, maybe_blob) in [
                    ("metadata", row.1),
                    ("render_info", row.2),
                    ("step_payload", row.3),
                ] {
                    if let Some(blob) = maybe_blob {
                        if blob.len() >= 4096 {
                            let mut row_media = HashMap::new();
                            let (new_blob, changed) = extract_proto_media(&blob, &mut row_media);
                            if changed {
                                col_changes.push((cname, new_blob));
                                for (k, (ext, bytes)) in row_media {
                                    media_with_hints
                                        .entry(k)
                                        .or_insert_with(|| (ext, bytes, format!("{conv_id}/{idx:06}")));
                                }
                            }
                        }
                    }
                }
                if !col_changes.is_empty() {
                    step_updates.push((idx, col_changes));
                }
            }
        }
    }

    let mut aux_updates: Vec<(&str, Vec<(Vec<u8>, i64)>)> = Vec::new();
    for tbl in ["gen_metadata", "executor_metadata"] {
        let mut updates = Vec::new();
        if let Ok(mut stmt) = dst.prepare(&format!(
            "SELECT idx, data FROM {tbl} WHERE data IS NOT NULL AND length(data) >= 4096 ORDER BY idx"
        )) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))) {
                for (idx, blob) in rows.flatten() {
                    let mut row_media = HashMap::new();
                    let (new_blob, changed) = extract_proto_media(&blob, &mut row_media);
                    if changed {
                        updates.push((new_blob, idx));
                        for (k, (ext, bytes)) in row_media {
                            media_with_hints
                                .entry(k)
                                .or_insert_with(|| (ext, bytes, format!("{conv_id}/{tbl}/{idx:06}")));
                        }
                    }
                }
            }
        }
        if !updates.is_empty() {
            aux_updates.push((tbl, updates));
        }
    }

    if !step_updates.is_empty() || !aux_updates.is_empty() {
        extracted_any = true;
        if let Ok(tx) = dst.unchecked_transaction() {
            for (idx, col_changes) in step_updates {
                for (cname, blob) in col_changes {
                    let _ = tx.execute(
                        &format!("UPDATE steps SET {cname} = ?1 WHERE idx = ?2"),
                        rusqlite::params![blob, idx],
                    );
                }
            }
            for (tbl, updates) in aux_updates {
                if tbl == "gen_metadata" {
                    for (blob, idx) in updates {
                        let _ = tx.execute(
                            "UPDATE gen_metadata SET data = ?1, size = ?2 WHERE idx = ?3",
                            rusqlite::params![blob, blob.len() as i64, idx],
                        );
                    }
                } else {
                    for (blob, idx) in updates {
                        let _ = tx.execute(
                            &format!("UPDATE {tbl} SET data = ?1 WHERE idx = ?2"),
                            rusqlite::params![blob, idx],
                        );
                    }
                }
            }
            let _ = tx.commit();
        }
    }

    let freelist: i64 = dst
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    if extracted_any || freelist > 8 {
        let _ = dst.execute_batch("VACUUM;");
    }
    let _ = dst.execute_batch("PRAGMA journal_mode = DELETE;");
    Ok(media_with_hints)
}

fn export_summaries_metadata(
    summaries_db: &Path,
    selected_cids: &HashSet<Uuid>,
    out_blobs: &mut Vec<NewBlobInput>,
) -> Result<(), RehomeError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(summaries_db, flags)
        .map_err(|e| package_invalid(format!("could not open conversation_summaries.db: {e}")))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));

    let cid_strings: HashSet<String> = selected_cids.iter().map(Uuid::to_string).collect();
    let mut summaries_out = Vec::new();

    {
        let mut stmt = conn
            .prepare("SELECT * FROM conversation_summaries")
            .map_err(|e| package_invalid(format!("could not query conversation_summaries: {e}")))?;
        let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_owned()).collect();
        let mut rows = stmt
            .query([])
            .map_err(|e| package_invalid(format!("could not iterate conversation_summaries: {e}")))?;
        while let Some(row) = rows
            .next()
            .map_err(|e| package_invalid(format!("could not read summary row: {e}")))?
        {
            let cid: String = row.get("conversation_id").unwrap_or_default();
            if !cid_strings.contains(&cid) {
                continue;
            }
            let mut obj = Map::new();
            let mut raw_arc: Option<String> = None;
            for (idx, name) in col_names.iter().enumerate() {
                let val_ref = row.get_ref(idx).map_err(|e| {
                    package_invalid(format!("could not read summary column {name}: {e}"))
                })?;
                if name == "raw_summary" {
                    if let ValueRef::Blob(bytes) = val_ref {
                        if !bytes.is_empty() {
                            let arc = format!("antigravity/metadata/raw_summaries/{cid}.pb");
                            let data = bytes.to_vec();
                            let sha256 = sha256_bytes(&data);
                            out_blobs.push(NewBlobInput {
                                archive_path: arc.clone(),
                                sha256,
                                data,
                                sort_hint: None,
                            });
                            raw_arc = Some(arc);
                        }
                    }
                    continue;
                }
                obj.insert(name.clone(), sql_value_to_json(val_ref));
            }
            obj.insert(
                "raw_summary_archive_path".to_owned(),
                raw_arc.map(Value::String).unwrap_or(Value::Null),
            );
            summaries_out.push(Value::Object(obj));
        }
    }

    let summaries_bytes = serde_json::to_vec(&Value::Array(summaries_out))
        .map_err(|e| package_invalid(format!("could not serialize summaries.json: {e}")))?;
    let sha = sha256_bytes(&summaries_bytes);
    out_blobs.push(NewBlobInput {
        archive_path: "antigravity/metadata/summaries.json".to_owned(),
        sha256: sha,
        data: summaries_bytes,
        sort_hint: None,
    });

    // Export FTS5 rows (compact JSON — compresses >92% inside Zstd solid block while keeping exact byte offsets!)
    let mut fts_out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, chunk_index, chunk_first_step, chunk_last_step, \
         last_modified_time, step_count, last_step_created_at, archived, \
         user_step_byte_offsets, agent_step_byte_offsets, \
         title, workspace, project, user_body, agent_body \
         FROM conversations_fts",
    ) {
        let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_owned()).collect();
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                let cid: String = row.get(0).unwrap_or_default();
                if !cid_strings.contains(&cid) {
                    continue;
                }
                let mut obj = Map::new();
                for (idx, name) in col_names.iter().enumerate() {
                    if let Ok(val_ref) = row.get_ref(idx) {
                        obj.insert(name.clone(), sql_value_to_json(val_ref));
                    }
                }
                fts_out.push(Value::Object(obj));
            }
        }
    }
    if !fts_out.is_empty() {
        let fts_bytes = serde_json::to_vec(&Value::Array(fts_out))
            .map_err(|e| package_invalid(format!("could not serialize fts.json: {e}")))?;
        let sha = sha256_bytes(&fts_bytes);
        out_blobs.push(NewBlobInput {
            archive_path: "antigravity/metadata/fts.json".to_owned(),
            sha256: sha,
            data: fts_bytes,
            sort_hint: None,
        });
    }

    let mut parents_out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (cid, pid) in rows.flatten() {
                if cid_strings.contains(&cid) && cid_strings.contains(&pid) {
                    parents_out.push(serde_json::json!({
                        "conversation_id": cid,
                        "parent_id": pid
                    }));
                }
            }
        }
    }
    if !parents_out.is_empty() {
        let parents_bytes = serde_json::to_vec(&Value::Array(parents_out))
            .map_err(|e| package_invalid(format!("could not serialize parents.json: {e}")))?;
        let sha = sha256_bytes(&parents_bytes);
        out_blobs.push(NewBlobInput {
            archive_path: "antigravity/metadata/parents.json".to_owned(),
            sha256: sha,
            data: parents_bytes,
            sort_hint: None,
        });
    }

    Ok(())
}

fn sql_value_to_json(val: ValueRef<'_>) -> Value {
    match val {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => Value::from(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => serde_json::json!({ "__bytes_b64__": BASE64.encode(b) }),
    }
}

pub fn inspect_package(path: &Path) -> Result<PackagePreview, RehomeError> {
    Ok(inspect_package_for_planning(path)?.preview)
}

pub(crate) fn inspect_package_for_planning(path: &Path) -> Result<VerifiedPackage, RehomeError> {
    inspect_package_for_planning_with_progress(path, |_| {})
}

pub(crate) fn inspect_package_for_planning_with_progress(
    path: &Path,
    on_progress: impl FnMut(VerifyProgress) + Send,
) -> Result<VerifiedPackage, RehomeError> {
    if is_v2_archive(path)? {
        inspect_v2_package(path, true, on_progress)
    } else {
        inspect_v1_zip_internal(path, true, on_progress)
    }
}

pub(crate) fn inspect_package_metadata_fast(
    path: &Path,
    on_progress: impl FnMut(VerifyProgress) + Send,
) -> Result<VerifiedPackage, RehomeError> {
    if is_v2_archive(path)? {
        inspect_v2_package(path, false, on_progress)
    } else {
        inspect_v1_zip_internal(path, false, on_progress)
    }
}

fn inspect_v1_zip_internal(
    path: &Path,
    verify_entry_payloads: bool,
    mut on_progress: impl FnMut(VerifyProgress),
) -> Result<VerifiedPackage, RehomeError> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| package_invalid(format!("could not inspect package: {e}")))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(package_invalid("selected package is not a regular file"));
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("package.rehome")
        .to_owned();
    on_progress(VerifyProgress::ArchiveHashStart {
        file_name,
        total_bytes: meta.len(),
    });
    let archive_hash = sha256_file_observed(path, |n| {
        on_progress(VerifyProgress::ArchiveHashBytes(n));
    })?;
    let file = fs::File::open(path)
        .map_err(|e| package_invalid(format!("could not open package: {e}")))?;
    let mut zip = ZipArchive::new(file)
        .map_err(|e| package_invalid(format!("invalid ZIP container: {e}")))?;

    if zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err(package_invalid(
            "archive exceeds maximum allowed entry count",
        ));
    }

    let mut seen = HashSet::new();
    let mut payload_entries = Vec::new();
    let mut entry_sizes = HashMap::new();
    let mut total_payload_bytes = 0_u64;
    let mut has_manifest = false;
    let mut has_checksums = false;

    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| package_invalid(format!("could not read ZIP entry: {e}")))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_owned();
        let norm = normalize_entry(Path::new(&name))?;
        if norm != name || !seen.insert(norm.clone()) {
            return Err(package_invalid(format!(
                "duplicate or non-canonical archive entry: {name}"
            )));
        }
        match norm.as_str() {
            "manifest.json" => {
                if entry.size() > MAX_CONTROL_FILE_BYTES {
                    return Err(package_invalid("manifest.json exceeds safety limit"));
                }
                has_manifest = true;
            }
            "checksums.sha256" => {
                if entry.size() > MAX_CHECKSUM_FILE_BYTES {
                    return Err(package_invalid("checksums.sha256 exceeds safety limit"));
                }
                has_checksums = true;
            }
            _ => {
                let sz = entry.size();
                total_payload_bytes = total_payload_bytes.saturating_add(sz);
                entry_sizes.insert(norm.clone(), sz);
                payload_entries.push(norm);
            }
        }
    }

    if !has_manifest {
        return Err(package_invalid("manifest.json is missing"));
    }
    if !has_checksums {
        return Err(package_invalid("checksums.sha256 is missing"));
    }

    let manifest_bytes = read_zip_entry_bytes(&mut zip, "manifest.json", MAX_CONTROL_FILE_BYTES)?;
    let manifest: PackageManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| package_invalid(format!("manifest.json is invalid: {e}")))?;

    if manifest.format != FORMAT {
        return Err(package_invalid(format!(
            "manifest format is not {FORMAT}"
        )));
    }
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(RehomeError::new(
            ErrorCode::UnsupportedSchema,
            format!("unsupported package schema_version {}", manifest.schema_version),
        ));
    }

    let checksum_bytes =
        read_zip_entry_bytes(&mut zip, "checksums.sha256", MAX_CHECKSUM_FILE_BYTES)?;
    let checksum_text = std::str::from_utf8(&checksum_bytes)
        .map_err(|_| package_invalid("checksums.sha256 is not UTF-8"))?;
    let mut expected_hashes = BTreeMap::new();
    for line in checksum_text.lines().filter(|l| !l.trim().is_empty()) {
        let Some((digest, entry_name)) = line.split_once("  ") else {
            return Err(package_invalid("malformed line in checksums.sha256"));
        };
        let norm = normalize_entry(Path::new(entry_name))?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(package_invalid(format!("invalid SHA-256 digest for {norm}")));
        }
        expected_hashes.insert(norm, digest.to_ascii_lowercase());
    }

    payload_entries.sort();
    on_progress(VerifyProgress::Totals {
        files: payload_entries.len() as u64,
        bytes: if verify_entry_payloads {
            total_payload_bytes
        } else {
            0
        },
    });

    let mut checksum_valid = expected_hashes.len() == payload_entries.len()
        && payload_entries
            .iter()
            .all(|name| expected_hashes.contains_key(name));
    let mut forbidden_files_total = 0_u64;
    let mut payloads = BTreeMap::new();

    if verify_entry_payloads {
        let mut buf = vec![0_u8; STREAM_BUFFER_BYTES];
        for entry_name in &payload_entries {
            if is_forbidden(Path::new(entry_name)) {
                forbidden_files_total += 1;
            }
            let mut zentry = zip
                .by_name(entry_name)
                .map_err(|e| package_invalid(format!("could not read ZIP entry: {e}")))?;
            let mut hasher = Sha256::new();
            let mut size_bytes = 0_u64;
            loop {
                let n = zentry.read(&mut buf).map_err(io_package_error)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                size_bytes = size_bytes.saturating_add(n as u64);
                on_progress(VerifyProgress::Bytes(n as u64));
            }
            let actual_hash = format!("{:x}", hasher.finalize());
            if expected_hashes
                .get(entry_name)
                .is_none_or(|exp| !exp.eq_ignore_ascii_case(&actual_hash))
            {
                checksum_valid = false;
            }
            payloads.insert(
                entry_name.clone(),
                VerifiedPayload {
                    content_hash: actual_hash,
                    size_bytes,
                },
            );
            on_progress(VerifyProgress::FileDone(entry_name.clone()));
        }
    } else {
        for entry_name in &payload_entries {
            if is_forbidden(Path::new(entry_name)) {
                forbidden_files_total += 1;
            }
            let hash = expected_hashes.get(entry_name).cloned().unwrap_or_default();
            let size_bytes = entry_sizes.get(entry_name).copied().unwrap_or(0);
            payloads.insert(
                entry_name.clone(),
                VerifiedPayload {
                    content_hash: hash,
                    size_bytes,
                },
            );
            on_progress(VerifyProgress::FileDone(entry_name.clone()));
        }
    }

    let preview = PackagePreview {
        package_path: fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        archive_hash,
        manifest,
        checksum_valid,
        entries: payload_entries,
        forbidden_files_total,
    };

    Ok(VerifiedPackage { preview, payloads })
}

fn read_zip_entry_bytes(
    zip: &mut ZipArchive<fs::File>,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, RehomeError> {
    let entry = zip
        .by_name(name)
        .map_err(|e| package_invalid(format!("could not read ZIP entry: {e}")))?;
    if entry.size() > limit {
        return Err(package_invalid(format!("{name} exceeds safety limit")));
    }
    let mut out = Vec::with_capacity(entry.size() as usize);
    entry
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(io_package_error)?;
    if out.len() as u64 > limit {
        return Err(package_invalid(format!("{name} exceeds safety limit")));
    }
    Ok(out)
}

pub(crate) fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, RehomeError> {
    sha256_file_observed(path, |_| {})
}

pub(crate) fn sha256_file_observed(
    path: &Path,
    mut on_bytes: impl FnMut(u64),
) -> Result<String, RehomeError> {
    let mut file = fs::File::open(path).map_err(io_package_error)?;
    let mut h = Sha256::new();
    let mut buf = vec![0_u8; STREAM_BUFFER_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(io_package_error)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        on_bytes(n as u64);
    }
    Ok(format!("{:x}", h.finalize()))
}

fn package_invalid(message: impl Into<String>) -> RehomeError {
    RehomeError::new(ErrorCode::PackageInvalid, message)
}

fn io_package_error(error: io::Error) -> RehomeError {
    if error.kind() == io::ErrorKind::StorageFull {
        RehomeError::new(ErrorCode::DiskSpaceInsufficient, error.to_string())
    } else {
        RehomeError::new(ErrorCode::PackageInvalid, error.to_string())
    }
}
