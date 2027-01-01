use std::{fs, path::Path};

pub const EXCLUSION_RULES: &[&str] = &[
    "credentials, OAuth tokens, and Electron session/cookie stores",
    "environment files (.env) and private cryptographic keys (.key/.pem/SSH)",
    "version-control metadata (.git)",
    "dependencies, virtual environments, caches, and build artifacts",
    "Antigravity runtime, daemon, binary, temp media, and browser sandbox caches",
    "symbolic links and filesystem junctions",
];

const FORBIDDEN_PROJECT_COMPONENTS: &[&str] = &[
    ".ds_store",
    ".git",
    ".tmp",
    ".venv",
    "__pycache__",
    "build",
    "cache",
    "caches",
    "cachestorage",
    "code cache",
    "dist",
    "gpucache",
    "local storage",
    "logs",
    "node_modules",
    "process_manager",
    "session storage",
    "target",
    "tmp",
    "vendor_imports",
    "venv",
];

const FORBIDDEN_SECRET_NAMES: &[&str] = &[
    "antigravity-unified-session",
    "cookies",
    "cookies-journal",
    "credential-user-scope",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_rsa",
    "installation_id",
    "local state",
    "login data",
    "login data for account",
    "login data for account-journal",
    "login data-journal",
    "plugin-secrets.json",
    "runningchromeversion",
    "singletoncookie",
    "singletonlock",
    "singletonsocket",
];

const FORBIDDEN_BRAIN_COMPONENTS: &[&str] = &[
    ".tempmediastorage",
    "browser_sandbox",
    "browser_evidence",
    ".ds_store",
    "tmp",
    ".tmp",
    "cache",
    "caches",
];

fn has_common_secret_name(lower: &str) -> bool {
    FORBIDDEN_SECRET_NAMES.contains(&lower)
        || lower == ".env"
        || lower.starts_with(".env.")
        || lower.starts_with("plugin-secrets.json")
        || (lower.starts_with("logs_") && lower.contains(".sqlite"))
        || [".ipc", ".key", ".pem", ".sock", ".socket"]
            .iter()
            .any(|ext| lower.ends_with(ext))
}

/// Antigravity plugins ship provider metadata in `auth.json` / `remote_auth.json`
/// (declaring OAuth endpoints, NOT user tokens). Verify before allowing.
pub fn is_plugin_oauth_manifest(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    if !obj.contains_key("providers") {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    !["\"access_token\"", "\"refresh_token\"", "\"id_token\"", "\"session_token\""]
        .iter()
        .any(|needle| lower.contains(needle))
}

pub fn is_forbidden_project_path(path: &Path) -> bool {
    let rendered = path.as_os_str().to_string_lossy().replace('\\', "/");
    rendered
        .split('/')
        .filter(|part| !part.is_empty())
        .any(|part| {
            let name = part.to_ascii_lowercase();
            FORBIDDEN_PROJECT_COMPONENTS.contains(&name.as_str())
                || has_common_secret_name(&name)
                || name == "auth.json"
        })
}

pub fn is_forbidden_plugin_path(rel_path: &Path, absolute_source: Option<&Path>) -> bool {
    let rendered = rel_path.as_os_str().to_string_lossy().replace('\\', "/");
    let parts: Vec<String> = rendered
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    for (idx, part) in parts.iter().enumerate() {
        if FORBIDDEN_PROJECT_COMPONENTS.contains(&part.as_str()) || has_common_secret_name(part) {
            return true;
        }
        if part == "auth.json" {
            let is_plugin_root = parts.len() <= 2 && idx + 1 == parts.len();
            if !is_plugin_root {
                return true;
            }
            if let Some(src) = absolute_source {
                if !is_plugin_oauth_manifest(src) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_forbidden_brain_path(rel_path: &Path, include_logs: bool) -> bool {
    let rendered = rel_path.as_os_str().to_string_lossy().replace('\\', "/");
    let parts: Vec<String> = rendered
        .split('/')
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    for part in &parts {
        if FORBIDDEN_BRAIN_COMPONENTS.contains(&part.as_str())
            || has_common_secret_name(part)
            || part == "auth.json"
        {
            return true;
        }
    }
    if let Some(sg_idx) = parts.iter().position(|part| part == ".system_generated") {
        if !include_logs {
            return true;
        }
        if parts.get(sg_idx + 1).is_some_and(|next| next != "logs") {
            return true;
        }
    }
    false
}

/// Strict archive gate run by `inspect_package` and `apply_restore` on every payload entry.
pub fn is_forbidden(path: &Path) -> bool {
    let rendered = path.as_os_str().to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = rendered.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    if parts[0].eq_ignore_ascii_case("projects") {
        if parts.len() > 3 {
            return is_forbidden_project_path(Path::new(&parts[3..].join("/")));
        }
        return false;
    }
    if rendered
        .to_ascii_lowercase()
        .starts_with("antigravity/config/plugins/")
    {
        if parts.len() > 3 {
            return is_forbidden_plugin_path(Path::new(&parts[3..].join("/")), None);
        }
        return false;
    }
    if rendered
        .to_ascii_lowercase()
        .starts_with("antigravity/brain/")
    {
        if parts.len() > 3 {
            return is_forbidden_brain_path(Path::new(&parts[3..].join("/")), true);
        }
        return false;
    }
    parts.iter().any(|part| {
        let lower = part.to_ascii_lowercase();
        has_common_secret_name(&lower) || lower == "auth.json"
    })
}
