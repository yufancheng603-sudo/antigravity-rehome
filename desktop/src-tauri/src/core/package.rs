use crate::core::{
    discovery::discover_antigravity,
    error::{ErrorCode, RehomeError},
    exclusions::{
        is_forbidden, is_forbidden_brain_path, is_forbidden_plugin_path, is_forbidden_project_path,
        EXCLUSION_RULES,
    },
    models::{
        ContentCounts, ConversationEntry, CreatePackageReport, CreatePackageRequest,
        ExclusionSummary, PackageManifest, PackageMode, PackagePreview, ProjectEntry,
    },
    paths::{normal_project_path, normalize_entry},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::{SecondsFormat, Utc};
use rusqlite::{backup::Backup, types::ValueRef, Connection, OpenFlags};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;
use walkdir::WalkDir;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

pub const FORMAT: &str = "antigravity-rehome";
pub const SCHEMA_VERSION: u32 = 1;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_CONTROL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CHECKSUM_FILE_BYTES: u64 = 64 * 1024 * 1024;
const STREAM_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStage {
    Preparing,
    Staging,
    Writing,
    Verifying,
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
    create_package_with_overwrite(request, false, |_| {})
}

pub fn create_package_replacing(
    request: CreatePackageRequest,
) -> Result<CreatePackageReport, RehomeError> {
    create_package_replacing_observed(request, |_| {})
}

pub(crate) fn create_package_replacing_observed(
    request: CreatePackageRequest,
    on_stage: impl Fn(ExportStage),
) -> Result<CreatePackageReport, RehomeError> {
    create_package_with_overwrite(request, true, on_stage)
}

struct PayloadCollector {
    staging_root: PathBuf,
    entries: BTreeMap<String, (PathBuf, String, u64)>,
}

impl PayloadCollector {
    fn new(staging_root: PathBuf) -> Self {
        Self {
            staging_root,
            entries: BTreeMap::new(),
        }
    }

    fn add_bytes(&mut self, archive_path: &str, data: &[u8]) -> Result<String, RehomeError> {
        let norm = normalize_entry(Path::new(archive_path))?;
        let target = self.staging_root.join(&norm);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_package_error)?;
        }
        fs::write(&target, data).map_err(io_package_error)?;
        let digest = sha256_bytes(data);
        self.entries
            .insert(norm, (target, digest.clone(), data.len() as u64));
        Ok(digest)
    }

    fn add_copied_file(
        &mut self,
        archive_path: &str,
        source_file: &Path,
    ) -> Result<(String, u64), RehomeError> {
        let norm = normalize_entry(Path::new(archive_path))?;
        let target = self.staging_root.join(&norm);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_package_error)?;
        }
        let mut src = fs::File::open(source_file).map_err(io_package_error)?;
        let mut dst = fs::File::create(&target).map_err(io_package_error)?;
        let mut hasher = Sha256::new();
        let mut buf = [0_u8; STREAM_BUFFER_BYTES];
        let mut total = 0_u64;
        loop {
            let n = src.read(&mut buf).map_err(io_package_error)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(io_package_error)?;
            hasher.update(&buf[..n]);
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| package_invalid("staged file size overflowed"))?;
        }
        let digest = format!("{:x}", hasher.finalize());
        self.entries.insert(norm, (target, digest.clone(), total));
        Ok((digest, total))
    }

    fn register_staged_file(
        &mut self,
        archive_path: &str,
        staged_file: PathBuf,
    ) -> Result<(String, u64), RehomeError> {
        let norm = normalize_entry(Path::new(archive_path))?;
        let digest = sha256_file(&staged_file)?;
        let size = fs::metadata(&staged_file).map_err(io_package_error)?.len();
        self.entries
            .insert(norm, (staged_file, digest.clone(), size));
        Ok((digest, size))
    }
}

fn create_package_with_overwrite(
    request: CreatePackageRequest,
    replace_existing: bool,
    on_stage: impl Fn(ExportStage),
) -> Result<CreatePackageReport, RehomeError> {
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

    let inventory = discover_antigravity(Some(request.gemini_home.clone()))?;
    let agy_dir = inventory.gemini_home.join("antigravity");
    let cfg_dir = inventory.gemini_home.join("config");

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

    on_stage(ExportStage::Staging);
    let staging = TempDir::new().map_err(io_package_error)?;
    let mut collector = PayloadCollector::new(staging.path().to_path_buf());
    let mut counts = ContentCounts::default();
    let mut excluded_files = 0_u64;
    let mut excluded_bytes = 0_u64;

    // 1. Stage projects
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
            let (_, sz) = collector.add_copied_file(&arc_path, entry.path())?;
            p_files += 1;
            p_bytes = p_bytes.saturating_add(sz);
        }

        if let Some(cfg_arc) = &proj.config_archive_path {
            if let Some(file_name) = Path::new(cfg_arc).file_name() {
                let cfg_file = cfg_dir.join("projects").join(file_name);
                if cfg_file.is_file() {
                    collector.add_copied_file(cfg_arc, &cfg_file)?;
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

    // 2. Stage conversations (SQLite online backup snapshots + companion files + brain artifacts)
    let mut sorted_cids: Vec<Uuid> = selected_conv_ids.iter().copied().collect();
    sorted_cids.sort();
    let mut packaged_convs = Vec::new();

    for cid in &sorted_cids {
        let conv = convs_by_id[cid];
        let src_db = agy_dir.join("conversations").join(format!("{cid}.db"));
        let staged_db = staging.path().join(&conv.archive_path);
        sqlite_online_snapshot(&src_db, &staged_db)?;
        let (digest, _) = collector.register_staged_file(&conv.archive_path, staged_db)?;

        if let Some(pid) = conv.project_id {
            if !packaged_project_configs.contains(&pid) {
                if let Some(proj) = projects_by_id.get(&pid) {
                    if let Some(cfg_arc) = &proj.config_archive_path {
                        if let Some(file_name) = Path::new(cfg_arc).file_name() {
                            let cfg_file = cfg_dir.join("projects").join(file_name);
                            if cfg_file.is_file() {
                                collector.add_copied_file(cfg_arc, &cfg_file)?;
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
                    collector.add_copied_file(&format!("antigravity/{sub_rel}"), &companion)?;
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
                collector.add_copied_file(
                    &format!("antigravity/brain/{cid}/{rel_norm}"),
                    entry.path(),
                )?;
            }
        }

        let mut c_entry = (*conv).clone();
        c_entry.content_hash = digest;
        packaged_convs.push(c_entry);
        counts.conversations += 1;
        counts.sqlite_threads += 1;
    }

    // 3. Export selected conversation_summaries.db metadata
    if let Some(summaries_db) = &inventory.summaries_db_path {
        if !selected_conv_ids.is_empty() {
            export_summaries_metadata(summaries_db, &selected_conv_ids, &mut collector)?;
        }
    }

    // 4. Stage selected skills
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
        stage_directory_tree(
            skill_root,
            &arc_prefix,
            false,
            &mut collector,
            &mut excluded_files,
            &mut excluded_bytes,
        )?;
        packaged_skills.push(name);
        counts.skills += 1;
    }

    // 5. Stage selected plugins + config.json plugin registration entries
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
        stage_directory_tree(
            plugin_root,
            &arc_prefix,
            true,
            &mut collector,
            &mut excluded_files,
            &mut excluded_bytes,
        )?;
        if let Some(entry) = full_cfg.get("plugins").and_then(|p| p.get(&name)) {
            plugins_cfg_export.insert(name.clone(), entry.clone());
        }
        packaged_plugins.push(name);
        counts.plugins += 1;
    }
    if !plugins_cfg_export.is_empty() {
        let bytes = serde_json::to_vec_pretty(&Value::Object(plugins_cfg_export))
            .map_err(|e| package_invalid(format!("could not serialize plugins config: {e}")))?;
        collector.add_bytes("antigravity/metadata/plugins_config.json", &bytes)?;
    }

    // 6. Stage standalone generated images
    let mut packaged_images = Vec::new();
    for img_path in &request.generated_image_paths {
        if let Ok(rel) = img_path.strip_prefix(&agy_dir) {
            let rel_norm = normalize_entry(rel)?;
            let arc = format!("antigravity/{rel_norm}");
            if !collector.entries.contains_key(&arc) && img_path.is_file() {
                collector.add_copied_file(&arc, img_path)?;
            }
            packaged_images.push(rel_norm);
            counts.generated_images += 1;
        }
    }

    // 7. Optional user mcp_config.json
    let mut include_mcp = false;
    if request.include_mcp_config {
        if let Some(mcp_path) = &inventory.mcp_config_path {
            if mcp_path.is_file() {
                collector.add_copied_file("antigravity/config/mcp_config.json", mcp_path)?;
                include_mcp = true;
            }
        }
    }

    if collector.entries.len() + 2 > MAX_ARCHIVE_ENTRIES {
        return Err(package_invalid(
            "package exceeds maximum allowed entry count",
        ));
    }

    // 8. Checksums and manifest
    let mut checksums = String::new();
    for (arc_path, (_, digest, _)) in &collector.entries {
        checksums.push_str(digest);
        checksums.push_str("  ");
        checksums.push_str(arc_path);
        checksums.push('\n');
    }
    if checksums.len() as u64 > MAX_CHECKSUM_FILE_BYTES {
        return Err(package_invalid("checksums.sha256 exceeds safety limit"));
    }

    let package_id = Uuid::new_v4();
    let source_gemini_home = normal_project_path(&inventory.gemini_home)
        .unwrap_or_else(|_| inventory.gemini_home.to_string_lossy().into_owned());
    let manifest = PackageManifest {
        format: FORMAT.to_owned(),
        schema_version: SCHEMA_VERSION,
        package_id,
        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        source_os: inventory.source_os,
        source_arch: env::consts::ARCH.to_owned(),
        source_device_id: request.source_device_id,
        source_gemini_home,
        mode: PackageMode::Full,
        parent_checkpoint: None,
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
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| package_invalid(format!("could not serialize manifest: {e}")))?;
    if manifest_bytes.len() as u64 > MAX_CONTROL_FILE_BYTES {
        return Err(package_invalid("manifest.json exceeds safety limit"));
    }

    // 9. Write ZIP atomically
    on_stage(ExportStage::Writing);
    let tmp_name = format!(
        ".{}.{}.tmp",
        request
            .output_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("handoff.rehome"),
        &Uuid::new_v4().to_string()[..8]
    );
    let tmp_path = output_parent.join(tmp_name);
    let write_res = (|| -> Result<(), RehomeError> {
        let file = fs::File::create(&tmp_path).map_err(io_package_error)?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut buf = [0_u8; STREAM_BUFFER_BYTES];

        for (arc_path, (staged_file, _, _)) in &collector.entries {
            zip.start_file(arc_path, options)
                .map_err(|e| package_invalid(format!("could not write ZIP entry: {e}")))?;
            let mut src = fs::File::open(staged_file).map_err(io_package_error)?;
            loop {
                let n = src.read(&mut buf).map_err(io_package_error)?;
                if n == 0 {
                    break;
                }
                zip.write_all(&buf[..n]).map_err(io_package_error)?;
            }
        }
        zip.start_file("checksums.sha256", options)
            .map_err(|e| package_invalid(format!("could not write checksums: {e}")))?;
        zip.write_all(checksums.as_bytes())
            .map_err(io_package_error)?;
        zip.start_file("manifest.json", options)
            .map_err(|e| package_invalid(format!("could not write manifest: {e}")))?;
        zip.write_all(&manifest_bytes).map_err(io_package_error)?;
        let mut finished = zip
            .finish()
            .map_err(|e| package_invalid(format!("could not finalize ZIP: {e}")))?;
        finished.flush().map_err(io_package_error)?;
        finished.sync_all().map_err(io_package_error)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if request.output_path.exists() && replace_existing {
        fs::remove_file(&request.output_path).map_err(io_package_error)?;
    }
    fs::rename(&tmp_path, &request.output_path).map_err(io_package_error)?;
    let bytes_written = fs::metadata(&request.output_path)
        .map_err(io_package_error)?
        .len();

    Ok(CreatePackageReport {
        package_path: request.output_path,
        package_id,
        bytes_written,
        counts,
    })
}

fn stage_directory_tree(
    src_root: &Path,
    arc_prefix: &str,
    plugin_mode: bool,
    collector: &mut PayloadCollector,
    excluded_files: &mut u64,
    excluded_bytes: &mut u64,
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
        let (_, _) = collector.add_copied_file(&format!("{arc_prefix}/{rel_norm}"), entry.path())?;
    }
    let _ = excluded_bytes;
    Ok(())
}

pub(crate) fn sqlite_online_snapshot(src_db: &Path, dst_db: &Path) -> Result<(), RehomeError> {
    if let Some(parent) = dst_db.parent() {
        fs::create_dir_all(parent).map_err(io_package_error)?;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src = Connection::open_with_flags(src_db, flags)
        .map_err(|e| package_invalid(format!("could not open SQLite DB {}: {e}", src_db.display())))?;
    let _ = src.busy_timeout(Duration::from_secs(5));
    let mut dst = Connection::open(dst_db)
        .map_err(|e| package_invalid(format!("could not create snapshot DB: {e}")))?;
    let backup = Backup::new(&src, &mut dst)
        .map_err(|e| package_invalid(format!("could not initialize SQLite backup: {e}")))?;
    backup
        .run_to_completion(128, Duration::from_millis(2), None)
        .map_err(|e| package_invalid(format!("SQLite online snapshot failed: {e}")))?;
    Ok(())
}

fn export_summaries_metadata(
    summaries_db: &Path,
    selected_cids: &HashSet<Uuid>,
    collector: &mut PayloadCollector,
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
                let val_ref = row
                    .get_ref(idx)
                    .map_err(|e| package_invalid(format!("could not read summary column {name}: {e}")))?;
                if name == "raw_summary" {
                    if let ValueRef::Blob(bytes) = val_ref {
                        if !bytes.is_empty() {
                            let arc = format!("antigravity/metadata/raw_summaries/{cid}.pb");
                            collector.add_bytes(&arc, bytes)?;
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

    let summaries_bytes = serde_json::to_vec_pretty(&Value::Array(summaries_out))
        .map_err(|e| package_invalid(format!("could not serialize summaries.json: {e}")))?;
    collector.add_bytes("antigravity/metadata/summaries.json", &summaries_bytes)?;

    // Export FTS5 rows (encoding any BLOB columns like user_step_byte_offsets as {"__bytes_b64__": "..."})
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
        collector.add_bytes("antigravity/metadata/fts.json", &fts_bytes)?;
    }

    // Export conversation_parents rows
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
        let parents_bytes = serde_json::to_vec_pretty(&Value::Array(parents_out))
            .map_err(|e| package_invalid(format!("could not serialize parents.json: {e}")))?;
        collector.add_bytes("antigravity/metadata/parents.json", &parents_bytes)?;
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
    let meta = fs::symlink_metadata(path)
        .map_err(|e| package_invalid(format!("could not inspect package: {e}")))?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(package_invalid("selected package is not a regular file"));
    }

    let archive_hash = sha256_file(path)?;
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
            _ => payload_entries.push(norm),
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
    let mut checksum_valid = expected_hashes.len() == payload_entries.len()
        && payload_entries
            .iter()
            .all(|name| expected_hashes.contains_key(name));
    let mut forbidden_files_total = 0_u64;
    let mut payloads = BTreeMap::new();

    for entry_name in &payload_entries {
        if is_forbidden(Path::new(entry_name)) {
            forbidden_files_total += 1;
        }
        let mut zentry = zip
            .by_name(entry_name)
            .map_err(|e| package_invalid(format!("could not read ZIP entry: {e}")))?;
        let mut hasher = Sha256::new();
        let mut buf = [0_u8; STREAM_BUFFER_BYTES];
        let mut size_bytes = 0_u64;
        loop {
            let n = zentry.read(&mut buf).map_err(io_package_error)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            size_bytes = size_bytes.saturating_add(n as u64);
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
    let mut file = fs::File::open(path).map_err(io_package_error)?;
    let mut h = Sha256::new();
    let mut buf = [0_u8; STREAM_BUFFER_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(io_package_error)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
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
