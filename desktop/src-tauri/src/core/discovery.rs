use crate::core::{
    error::{ErrorCode, RehomeError},
    exclusions::{is_forbidden_plugin_path, is_forbidden_project_path},
    models::{
        AntigravityInventory, ContentCounts, ConversationClassification, ConversationEntry,
        OptionalContentEntry, ProjectEntry, SourceOs,
    },
    paths::{canonical_path_key, normal_project_path, uri_to_local_path},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    io::Cursor,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryContext {
    pub gemini_home_env: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl DiscoveryContext {
    fn from_process_environment() -> Self {
        Self {
            gemini_home_env: env::var_os("ANTIGRAVITY_GEMINI_HOME").map(PathBuf::from),
            user_profile: env::var_os("USERPROFILE").map(PathBuf::from),
            home: env::var_os("HOME").map(PathBuf::from),
        }
    }
}

pub fn current_source_os() -> SourceOs {
    if cfg!(target_os = "macos") {
        SourceOs::Macos
    } else {
        SourceOs::Windows
    }
}

pub fn resolve_gemini_home(
    override_home: Option<PathBuf>,
    context: &DiscoveryContext,
) -> Result<PathBuf, RehomeError> {
    resolve_gemini_home_for_os(override_home, context, current_source_os())
}

pub fn resolve_gemini_home_for_os(
    override_home: Option<PathBuf>,
    context: &DiscoveryContext,
    source_os: SourceOs,
) -> Result<PathBuf, RehomeError> {
    let user_home = match source_os {
        SourceOs::Windows => nonempty_path(context.user_profile.clone())
            .or_else(|| nonempty_path(context.home.clone())),
        SourceOs::Macos => nonempty_path(context.home.clone()),
    };
    override_home
        .or_else(|| nonempty_path(context.gemini_home_env.clone()))
        .or_else(|| user_home.map(|home| home.join(".gemini")))
        .ok_or_else(|| {
            RehomeError::new(
                ErrorCode::AntigravityNotFound,
                "Antigravity home (~/.gemini) could not be resolved from the environment",
            )
        })
}

pub fn discover_antigravity(
    override_home: Option<PathBuf>,
) -> Result<AntigravityInventory, RehomeError> {
    discover_antigravity_with_context(override_home, &DiscoveryContext::from_process_environment())
}

/// Fast discovery path for packaging/overlay updates: skips expensive image thumbnail
/// decoding and recursive plugin/skill byte summing that packaging never reads.
pub(crate) fn discover_antigravity_for_packaging(
    override_home: Option<PathBuf>,
) -> Result<AntigravityInventory, RehomeError> {
    discover_antigravity_internal(
        override_home,
        &DiscoveryContext::from_process_environment(),
        false,
    )
}

pub fn discover_antigravity_with_context(
    override_home: Option<PathBuf>,
    context: &DiscoveryContext,
) -> Result<AntigravityInventory, RehomeError> {
    discover_antigravity_internal(override_home, context, true)
}

fn discover_antigravity_internal(
    override_home: Option<PathBuf>,
    context: &DiscoveryContext,
    compute_ui_previews: bool,
) -> Result<AntigravityInventory, RehomeError> {
    let requested = resolve_gemini_home(override_home, context)?;
    let meta = fs::symlink_metadata(&requested).map_err(|_| {
        RehomeError::new(
            ErrorCode::AntigravityNotFound,
            format!(
                "Antigravity home directory does not exist: {}",
                requested.display()
            ),
        )
    })?;
    if !meta.is_dir() {
        return Err(RehomeError::new(
            ErrorCode::AntigravityNotFound,
            format!(
                "Antigravity home is not a directory: {}",
                requested.display()
            ),
        ));
    }
    let gemini_home = fs::canonicalize(&requested)
        .map(|p| PathBuf::from(normal_project_path(&p).unwrap_or_else(|_| p.to_string_lossy().into_owned())))
        .unwrap_or(requested);

    let agy_dir = gemini_home.join("antigravity");
    let config_dir = gemini_home.join("config");
    if !agy_dir.is_dir() && !config_dir.is_dir() {
        return Err(RehomeError::new(
            ErrorCode::AntigravityNotFound,
            format!(
                "Neither antigravity/ nor config/ exists under {}",
                gemini_home.display()
            ),
        ));
    }

    let mut warnings = Vec::new();
    let projects = discover_projects(&config_dir, &mut warnings);
    let project_paths: Vec<PathBuf> = projects
        .iter()
        .filter(|p| p.source_available && !p.is_sidecar_only)
        .map(|p| PathBuf::from(&p.source_path))
        .collect();

    let (conversations, conversation_paths, summaries_db_path, agyhub_proto_path) =
        discover_conversations(&agy_dir, &projects, &mut warnings);

    let skills = discover_skills(&config_dir, &gemini_home, compute_ui_previews);
    let skill_paths: Vec<PathBuf> = skills.iter().map(|s| s.source_path.clone()).collect();

    let plugins = discover_plugins(&config_dir, compute_ui_previews);
    let plugin_paths: Vec<PathBuf> = plugins.iter().map(|p| p.source_path.clone()).collect();

    let generated_images = discover_generated_images(&agy_dir, compute_ui_previews);
    let generated_image_paths: Vec<PathBuf> = generated_images
        .iter()
        .map(|img| img.source_path.clone())
        .collect();

    let mcp_config = config_dir.join("mcp_config.json");
    let mcp_config_path = mcp_config
        .is_file()
        .then_some(mcp_config);

    let workspace_project_count = projects.iter().filter(|p| !p.is_sidecar_only).count() as u64;
    let counts = ContentCounts {
        projects: workspace_project_count,
        project_files: 0,
        conversations: conversations.len() as u64,
        skills: skills.len() as u64,
        plugins: plugins.len() as u64,
        generated_images: generated_images.len() as u64,
        sqlite_threads: conversations.len() as u64,
    };

    Ok(AntigravityInventory {
        gemini_home,
        source_os: current_source_os(),
        source_arch: env::consts::ARCH.to_owned(),
        source_device_id: Uuid::nil(),
        counts,
        projects,
        project_paths,
        conversations,
        conversation_paths,
        unsupported_conversation_paths: Vec::new(),
        summaries_db_path,
        agyhub_proto_path,
        mcp_config_path,
        skill_paths,
        plugin_paths,
        generated_image_paths,
        skills,
        plugins,
        generated_images,
        warnings,
    })
}

fn discover_projects(config_dir: &Path, warnings: &mut Vec<String>) -> Vec<ProjectEntry> {
    let projects_dir = config_dir.join("projects");
    let Ok(entries) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();

    let mut projects = Vec::new();
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            warnings.push(format!("Could not read project file {}", path.display()));
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            warnings.push(format!("Could not parse project file {}", path.display()));
            continue;
        };
        let raw_id = val
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| path.file_stem().and_then(|s| s.to_str()))
            .unwrap_or_default();
        let project_id = parse_or_derive_uuid(raw_id, "project");
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(raw_id)
            .to_owned();
        let folder_uri = val
            .pointer("/projectResources/resources")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find_map(|res| res.get("folderUri").and_then(Value::as_str))
            })
            .map(str::to_owned);
        let is_sidecar_only = val.get("sidecar").is_some() && folder_uri.is_none();
        let is_workspace_only = val
            .get("isWorkspaceOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut source_path = folder_uri
            .as_deref()
            .and_then(uri_to_local_path)
            .unwrap_or_default();
        let mut source_available = false;
        if !source_path.is_empty() {
            let p = Path::new(&source_path);
            if let Ok(m) = fs::symlink_metadata(p) {
                if m.is_dir() && !m.file_type().is_symlink() {
                    source_available = true;
                    if let Ok(canon) = fs::canonicalize(p) {
                        if let Ok(norm) = normal_project_path(&canon) {
                            source_path = norm;
                        }
                    }
                }
            }
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        projects.push(ProjectEntry {
            project_id,
            name,
            source_path,
            source_available,
            archive_path: format!("projects/{project_id}/files"),
            file_count: 0,
            content_bytes: 0,
            config_archive_path: Some(format!("antigravity/config/projects/{file_name}")),
            folder_uri,
            is_workspace_only,
            is_sidecar_only,
            git_remote: None,
            git_branch: None,
            git_head: None,
        });
    }
    projects
}

struct SummaryMeta {
    title: String,
    preview: String,
    step_count: u64,
    last_modified_time: String,
    workspace_uris: Vec<String>,
    project_id: Option<Uuid>,
    agent_name: Option<String>,
    parent_conversation_id: Option<Uuid>,
    nesting_depth: u64,
}

fn discover_conversations(
    agy_dir: &Path,
    projects: &[ProjectEntry],
    warnings: &mut Vec<String>,
) -> (
    Vec<ConversationEntry>,
    Vec<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
) {
    let summaries_db = agy_dir.join("conversation_summaries.db");
    let agyhub_pb = agy_dir.join("agyhub_summaries_proto.pb");
    let convs_dir = agy_dir.join("conversations");
    let brain_dir = agy_dir.join("brain");

    let summaries_db_path = summaries_db.is_file().then_some(summaries_db.clone());
    let agyhub_proto_path = agyhub_pb.is_file().then_some(agyhub_pb);

    let project_ids: HashSet<Uuid> = projects.iter().map(|p| p.project_id).collect();
    let project_by_path: HashMap<String, Uuid> = projects
        .iter()
        .filter(|p| !p.source_path.is_empty())
        .map(|p| (canonical_path_key(&p.source_path), p.project_id))
        .collect();

    let mut summary_map: HashMap<Uuid, SummaryMeta> = HashMap::new();
    let mut parent_map: HashMap<Uuid, Uuid> = HashMap::new();
    let mut children_map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();

    if summaries_db.is_file() {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        match Connection::open_with_flags(&summaries_db, flags) {
            Ok(conn) => {
                let _ = conn.busy_timeout(Duration::from_secs(3));
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT conversation_id, title, preview, step_count, last_modified_time, \
                     workspace_uris, project_id, agent_name, parent_conversation_id, nesting_depth \
                     FROM conversation_summaries",
                ) {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1).unwrap_or_default(),
                            row.get::<_, String>(2).unwrap_or_default(),
                            row.get::<_, i64>(3).unwrap_or(0),
                            row.get::<_, String>(4).unwrap_or_default(),
                            row.get::<_, String>(5).unwrap_or_default(),
                            row.get::<_, String>(6).unwrap_or_default(),
                            row.get::<_, String>(7).unwrap_or_default(),
                            row.get::<_, String>(8).unwrap_or_default(),
                            row.get::<_, i64>(9).unwrap_or(0),
                        ))
                    }) {
                        for row in rows.flatten() {
                            let cid = parse_or_derive_uuid(&row.0, "conversation");
                            let wuris: Vec<String> = serde_json::from_str::<Vec<String>>(&row.5)
                                .unwrap_or_default();
                            let pid = (!row.6.trim().is_empty())
                                .then(|| parse_or_derive_uuid(row.6.trim(), "project"))
                                .filter(|id| project_ids.contains(id));
                            let parent_cid = (!row.8.trim().is_empty())
                                .then(|| parse_or_derive_uuid(row.8.trim(), "conversation"));
                            if let Some(p) = parent_cid {
                                parent_map.insert(cid, p);
                                children_map.entry(p).or_default().push(cid);
                            }
                            summary_map.insert(
                                cid,
                                SummaryMeta {
                                    title: row.1,
                                    preview: row.2,
                                    step_count: row.3.max(0) as u64,
                                    last_modified_time: row.4,
                                    workspace_uris: wuris,
                                    project_id: pid,
                                    agent_name: (!row.7.trim().is_empty()).then_some(row.7),
                                    parent_conversation_id: parent_cid,
                                    nesting_depth: row.9.max(0) as u64,
                                },
                            );
                        }
                    }
                }
                if let Ok(mut stmt) =
                    conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
                {
                    if let Ok(rows) = stmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        for (child_s, parent_s) in rows.flatten() {
                            let child = parse_or_derive_uuid(&child_s, "conversation");
                            let parent = parse_or_derive_uuid(&parent_s, "conversation");
                            parent_map.entry(child).or_insert(parent);
                            let entry = children_map.entry(parent).or_default();
                            if !entry.contains(&child) {
                                entry.push(child);
                            }
                        }
                    }
                }
            }
            Err(error) => {
                warnings.push(format!("Could not read conversation_summaries.db: {error}"));
            }
        }
    }

    let mut db_files: BTreeMap<Uuid, PathBuf> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(&convs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "db") {
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if !meta.file_type().is_symlink() && meta.is_file() {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            let cid = parse_or_derive_uuid(stem, "conversation");
                            db_files.insert(cid, path);
                        }
                    }
                }
            }
        }
    }

    let mut conversations = Vec::new();
    let mut conversation_paths = Vec::new();

    for (cid, db_path) in &db_files {
        let meta = summary_map.get(cid);
        let workspace_uris = meta
            .map(|m| m.workspace_uris.clone())
            .unwrap_or_default();
        let mut project_id = meta.and_then(|m| m.project_id);
        if project_id.is_none() {
            for uri in &workspace_uris {
                if let Some(lp) = uri_to_local_path(uri) {
                    if let Some(&pid) = project_by_path.get(&canonical_path_key(&lp)) {
                        project_id = Some(pid);
                        break;
                    }
                }
            }
        }
        let raw_title = meta
            .map(|m| {
                if !m.title.trim().is_empty() {
                    m.title.trim()
                } else {
                    m.preview.trim()
                }
            })
            .unwrap_or_default();
        let title = if raw_title.is_empty() {
            "Antigravity conversation".to_owned()
        } else {
            raw_title.chars().take(120).collect()
        };
        let parent_task_id = parent_map
            .get(cid)
            .copied()
            .or_else(|| meta.and_then(|m| m.parent_conversation_id));
        let mut child_task_ids = children_map.get(cid).cloned().unwrap_or_default();
        child_task_ids.sort();
        let depth = meta.map(|m| m.nesting_depth).unwrap_or(0);
        let agent_name = meta.and_then(|m| m.agent_name.clone());

        let classification = if parent_task_id.is_some()
            || !child_task_ids.is_empty()
            || depth > 0
            || agent_name.is_some()
        {
            Some(ConversationClassification {
                fork_only: false,
                required_source_id: None,
                history_invalid: false,
                linked_segments: false,
                parent_task_id,
                child_task_ids,
                agent_path: agent_name.clone(),
                agent_nickname: agent_name,
                depth: Some(depth),
            })
        } else {
            None
        };

        let file_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        conversations.push(ConversationEntry {
            task_id: *cid,
            project_id,
            title,
            updated_at: meta
                .map(|m| m.last_modified_time.clone())
                .unwrap_or_default(),
            content_hash: String::new(),
            archive_path: format!("antigravity/conversations/{file_name}"),
            workspace_uris,
            step_count: meta.map(|m| m.step_count).unwrap_or(0),
            has_brain: brain_dir.join(cid.to_string()).is_dir(),
            classification,
        });
        conversation_paths.push(db_path.clone());
    }

    (
        conversations,
        conversation_paths,
        summaries_db_path,
        agyhub_proto_path,
    )
}

fn discover_skills(
    config_dir: &Path,
    gemini_home: &Path,
    compute_sizes: bool,
) -> Vec<OptionalContentEntry> {
    let mut skills = Vec::new();
    let mut seen = HashSet::new();
    let mut scan = |root: PathBuf, prefix: &str| {
        if !root.is_dir() {
            return;
        }
        for entry in WalkDir::new(&root).follow_links(false).into_iter().flatten() {
            if !entry.file_type().is_file() || entry.file_name() != "SKILL.md" {
                continue;
            }
            let Some(skill_dir) = entry.path().parent() else {
                continue;
            };
            let Ok(rel) = skill_dir.strip_prefix(&root) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            let rel_key = format!("{prefix}/{rel_posix}");
            if !seen.insert(rel_key.clone()) {
                continue;
            }
            let name = skill_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("skill")
                .to_owned();
            let size_bytes = if compute_sizes {
                filtered_dir_bytes(skill_dir, false)
            } else {
                0
            };
            let content_id = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("skill:{rel_key}").as_bytes());
            skills.push(OptionalContentEntry {
                content_id,
                name,
                source_path: skill_dir.to_path_buf(),
                relative_path: rel_key,
                size_bytes,
                thumbnail_data_url: None,
                reveal_id: None,
            });
        }
    };
    scan(config_dir.join("skills"), "config/skills");
    if let Some(user_home) = gemini_home.parent() {
        scan(user_home.join(".agents").join("skills"), ".agents/skills");
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name).then(a.relative_path.cmp(&b.relative_path)));
    skills
}

fn discover_plugins(config_dir: &Path, compute_sizes: bool) -> Vec<OptionalContentEntry> {
    let plugins_dir = config_dir.join("plugins");
    let Ok(entries) = fs::read_dir(&plugins_dir) else {
        return Vec::new();
    };
    let registered: HashSet<String> = fs::read_to_string(config_dir.join("config.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| val.get("plugins").and_then(Value::as_object).cloned())
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();

    let candidates: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return None;
            }
            let name = path.file_name().and_then(|n| n.to_str())?.to_owned();
            let has_manifest = path.join("plugin.json").is_file()
                || path.join(".claude-plugin").join("plugin.json").is_file()
                || path.join("manifest.json").is_file()
                || path.join("mcp_config.json").is_file()
                || path.join("skills").is_dir()
                || registered.contains(&name);
            has_manifest.then_some((name, path))
        })
        .collect();

    let mut plugins: Vec<OptionalContentEntry> = candidates
        .into_par_iter()
        .map(|(name, path)| {
            let size_bytes = if compute_sizes {
                filtered_dir_bytes(&path, true)
            } else {
                0
            };
            let content_id =
                Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("plugin:{name}").as_bytes());
            OptionalContentEntry {
                content_id,
                name: name.clone(),
                source_path: path,
                relative_path: format!("config/plugins/{name}"),
                size_bytes,
                thumbnail_data_url: None,
                reveal_id: None,
            }
        })
        .collect();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    plugins
}

fn discover_generated_images(agy_dir: &Path, compute_thumbnails: bool) -> Vec<OptionalContentEntry> {
    let brain_dir = agy_dir.join("brain");
    let Ok(convs) = fs::read_dir(&brain_dir) else {
        return Vec::new();
    };
    let mut raw_images: Vec<(String, PathBuf, String, u64)> = Vec::new();
    for conv in convs.flatten() {
        let conv_dir = conv.path();
        let Ok(meta) = fs::symlink_metadata(&conv_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Some(cid) = conv_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(children) = fs::read_dir(&conv_dir) else {
            continue;
        };
        for child in children.flatten() {
            let p = child.path();
            let Ok(cm) = fs::symlink_metadata(&p) else {
                continue;
            };
            if cm.file_type().is_symlink() || !cm.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                continue;
            }
            let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            let rel = format!("brain/{cid}/{name}");
            raw_images.push((name, p, rel, cm.len()));
        }
    }
    let mut images: Vec<OptionalContentEntry> = raw_images
        .into_par_iter()
        .map(|(name, p, rel, size_bytes)| {
            let content_id =
                Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("image:{rel}").as_bytes());
            let thumbnail_data_url = if compute_thumbnails {
                make_thumbnail(&p)
            } else {
                None
            };
            OptionalContentEntry {
                content_id,
                name,
                source_path: p,
                relative_path: rel,
                size_bytes,
                thumbnail_data_url,
                reveal_id: None,
            }
        })
        .collect();
    images.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    images
}

fn make_thumbnail(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 25 * 1024 * 1024 {
        return None;
    }
    let img = image::open(path).ok()?;
    let thumb = img.thumbnail(96, 96);
    let mut bytes = Cursor::new(Vec::new());
    thumb.write_to(&mut bytes, image::ImageFormat::Png).ok()?;
    Some(format!(
        "data:image/png;base64,{}",
        BASE64.encode(bytes.into_inner())
    ))
}

fn filtered_dir_bytes(root: &Path, plugin_mode: bool) -> u64 {
    let mut total = 0_u64;
    let walker = WalkDir::new(root).follow_links(false).into_iter();
    for entry in walker.filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        if e.file_type().is_symlink() {
            return false;
        }
        let Ok(rel) = e.path().strip_prefix(root) else {
            return false;
        };
        if plugin_mode {
            !is_forbidden_plugin_path(rel, e.file_type().is_file().then(|| e.path()))
        } else {
            !is_forbidden_project_path(rel)
        }
    }) {
        if let Ok(entry) = entry {
            if entry.file_type().is_file() {
                if let Ok(m) = entry.metadata() {
                    total = total.saturating_add(m.len());
                }
            }
        }
    }
    total
}

fn parse_or_derive_uuid(raw: &str, namespace: &str) -> Uuid {
    Uuid::parse_str(raw).unwrap_or_else(|_| {
        Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("antigravity:{namespace}:{raw}").as_bytes(),
        )
    })
}

fn nonempty_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|value| !value.as_os_str().is_empty())
}
