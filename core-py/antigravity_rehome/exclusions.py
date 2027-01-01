"""Security and hygiene exclusion rules for Antigravity ReHome."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Optional

EXCLUSION_RULES: list[str] = [
    "credentials, OAuth tokens, and Electron session/cookie stores",
    "environment files (.env) and private cryptographic keys (.key/.pem/SSH)",
    "version-control metadata (.git)",
    "dependencies, virtual environments, caches, and build artifacts",
    "Antigravity runtime/daemon/binary/temp media and browser sandbox caches",
    "symbolic links and filesystem junctions",
]

FORBIDDEN_PROJECT_COMPONENTS: set[str] = {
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
}

FORBIDDEN_SECRET_NAMES: set[str] = {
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
}

FORBIDDEN_BRAIN_COMPONENTS: set[str] = {
    ".tempmediastorage",
    "browser_sandbox",
    "browser_evidence",
    ".ds_store",
    "tmp",
    ".tmp",
    "cache",
    "caches",
}

FORBIDDEN_EXTENSIONS: tuple[str, ...] = (".ipc", ".key", ".pem", ".sock", ".socket")


def _has_common_secret_name(lower_name: str) -> bool:
    return (
        lower_name in FORBIDDEN_SECRET_NAMES
        or lower_name == ".env"
        or lower_name.startswith(".env.")
        or lower_name.startswith("plugin-secrets.json")
        or (lower_name.startswith("logs_") and ".sqlite" in lower_name)
        or any(lower_name.endswith(ext) for ext in FORBIDDEN_EXTENSIONS)
    )


def is_plugin_oauth_manifest(path: Path) -> bool:
    """Antigravity plugins ship provider metadata in `auth.json` / `remote_auth.json` (not user tokens).

    Returns True ONLY if the file is a valid JSON dict with top-level `"providers"` and no user
    access/refresh token fields.
    """
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return False
    if not isinstance(data, dict) or "providers" not in data:
        return False
    raw_lower = json.dumps(data).lower()
    for forbidden_key in ('"access_token"', '"refresh_token"', '"id_token"', '"session_token"'):
        if forbidden_key in raw_lower:
            return False
    return True


def is_forbidden_project_path(rel_path: str) -> bool:
    parts = [p.lower() for p in rel_path.replace("\\", "/").split("/") if p]
    for part in parts:
        if part in FORBIDDEN_PROJECT_COMPONENTS or _has_common_secret_name(part) or part == "auth.json":
            return True
    return False


def is_forbidden_plugin_path(rel_path: str, absolute_source: Optional[Path] = None) -> bool:
    parts = [p.lower() for p in rel_path.replace("\\", "/").split("/") if p]
    for idx, part in enumerate(parts):
        if part in FORBIDDEN_PROJECT_COMPONENTS or _has_common_secret_name(part):
            return True
        if part == "auth.json":
            # Only allow plugin root `auth.json` (e.g. `<plugin>/auth.json`) if verified as provider schema.
            is_plugin_root = len(parts) <= 2 and idx == len(parts) - 1
            if not is_plugin_root:
                return True
            if absolute_source is not None and not is_plugin_oauth_manifest(absolute_source):
                return True
    return False


def is_forbidden_brain_path(rel_path: str, include_logs: bool = False) -> bool:
    norm = rel_path.replace("\\", "/")
    parts = [p.lower() for p in norm.split("/") if p]
    for part in parts:
        if part in FORBIDDEN_BRAIN_COMPONENTS or _has_common_secret_name(part) or part == "auth.json":
            return True
    # Exclude bulky step caches under .system_generated/steps; optionally keep .system_generated/logs.
    if ".system_generated" in parts:
        if not include_logs:
            return True
        sg_idx = parts.index(".system_generated")
        if sg_idx + 1 < len(parts) and parts[sg_idx + 1] != "logs":
            return True
    return False


def is_forbidden_archive_entry(entry: str) -> bool:
    """Strict gate run by inspect_package and apply_restore on every payload entry."""
    norm = entry.replace("\\", "/")
    parts = [p.lower() for p in norm.split("/") if p]
    if not parts:
        return True
    if parts[0] == "projects":
        # projects/<uuid>/files/<rel...>
        rel = "/".join(parts[3:]) if len(parts) > 3 else ""
        return is_forbidden_project_path(rel)
    if norm.startswith("antigravity/config/plugins/"):
        # antigravity/config/plugins/<name>/<rel...>
        rel = "/".join(parts[3:])
        return is_forbidden_plugin_path(rel)
    if norm.startswith("antigravity/brain/"):
        # antigravity/brain/<cid>/<rel...>
        rel = "/".join(parts[3:])
        return is_forbidden_brain_path(rel, include_logs=True)
    # Global secret check for all other entries
    for part in parts:
        if _has_common_secret_name(part) or part == "auth.json":
            return True
    return False
