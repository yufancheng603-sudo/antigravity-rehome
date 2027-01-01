# Antigravity ReHome — Migration Architecture & Package Specification

> Adapted from [CalebYcj/codex-rehome](https://github.com/CalebYcj/codex-rehome) (MIT License) for **Google Antigravity Desktop** (`~/.gemini/antigravity` + `~/.gemini/config`).

## 1. Local Storage Layout (Windows & macOS)

Google Antigravity uses a unified `~/.gemini` root across both Windows (`%USERPROFILE%\.gemini`) and macOS (`$HOME/.gemini`), plus an OS-specific Electron user-data directory (`%APPDATA%\Antigravity` on Windows, `~/Library/Application Support/Antigravity` on macOS).

### 1.1 Included Data Domains

| Domain | Source Path (under `~/.gemini`) | Format | Migration Strategy |
| --- | --- | --- | --- |
| **Projects (Metadata)** | `config/projects/<project_id>.json` | JSON (`id`, `name`, `projectResources.resources[].folderUri`, `permissionGrants`, `settings`, `sidecar`, `isWorkspaceOnly`) | Re-encode `folderUri` (`file:///...`) to target OS path on restore; preserve existing target projects untouched. |
| **Projects (Files)** | Workspace root resolved from `folderUri` | Arbitrary files | Copy into `<projects_root>/<dir_name>/` applying strict exclusion rules (`.git`, `node_modules`, `.venv`, `.env`, private keys, caches, symlinks). |
| **Conversation Databases** | `antigravity/conversations/<cid>.db` | SQLite 3 (WAL mode): `trajectory_meta`, `steps`, `gen_metadata`, `executor_metadata`, `parent_references`, `trajectory_metadata_blob`, `battle_mode_infos` | Snapshot via SQLite online Backup API (`sqlite3_backup`) on export so live WAL/SHM frames are never torn. On restore, rewrite workspace URIs & paths inside Protobuf BLOB columns without breaking wire encoding. |
| **Conversation Index & FTS5** | `antigravity/conversation_summaries.db` | SQLite 3: `conversation_summaries`, `conversations_fts` (FTS5), `conversation_parents`, `search_schema_version` | Export only selected conversation rows (plus linked subagent/child rows from `conversation_parents`). On restore, **merge** row-by-row into target DB (rewriting `workspace_uris`, `raw_summary` protobuf, and FTS `workspace`/`project`). |
| **Hub Summary Protobuf** | `antigravity/agyhub_summaries_proto.pb` | Protobuf `map<string, ConversationSummary>` (`field 1` repeated entry: `f1=cid`, `f2=raw_summary`) | Export selected entries. On restore, **merge** by `conversation_id` key into target `.pb`, rewriting `raw_summary` workspace URIs. |
| **Conversation Brain & Artifacts** | `antigravity/brain/<cid>/` | Artifacts (`*.md`, `*.metadata.json`, `*.resolved*`), `scratch/`, `.user_uploaded/`, generated images (`*.png`, `*.jpg`, `*.webp`), optional `.system_generated/logs/transcript*.jsonl` | Follow selected conversation (excluding transient `.tempmediaStorage/`, `browser_sandbox/`, `.system_generated/steps/`). Rewrite text path references in Markdown/JSON artifacts when mapped. |
| **Annotations, Chapters & Voice** | `antigravity/annotations/<cid>.pbtxt`, `chapter_titles/<cid>.pb`, `voice_chats/<cid>.{json,meta}` | Protobuf text, binary Protobuf, JSON | Follow selected conversation. |
| **User Skills** | `config/skills/<skill_name>/` (and optional `~/.agents/skills/<skill_name>/`) | Directory tree containing `SKILL.md` | Restored into target `~/.gemini/config/skills/<skill_name>/` (or `~/.agents/skills/`). |
| **Plugins & MCP Config** | `config/plugins/<plugin_name>/`, matching entry in `config/config.json` (`plugins.<name>`), optional `config/mcp_config.json` | Directory trees + JSON | Exclude `.venv`/`node_modules`/`.env`/secrets inside plugins, **preserve** plugin provider manifest `auth.json` / `remote_auth.json` (which declare OAuth endpoints, not user tokens). Rewrite `$SOURCE_GEMINI_HOME` & migrated project paths inside plugin `mcp_config.json`. Merge plugin registration into target `config/config.json`. |
| **Generated Images** | Image files (`*.png`, `*.jpg`, `*.jpeg`, `*.webp`) at top level of `antigravity/brain/<cid>/` | Binary images | Independently selectable in UI with thumbnails; restored to target `antigravity/brain/<cid>/<file>`. |

### 1.2 Strictly Excluded (Never Packaged)

- **Auth & Sessions**: `antigravity-unified-session`, `%APPDATA%/Antigravity/plugin-secrets*`, `credential-user-scope`, `Network/Cookies*`, `Local State`, `Login Data*`, `.env`, `.env.*`, `*.pem`, `*.key`, SSH private keys (`id_rsa`, `id_ed25519`, etc.)
- **Machine/Install Identity & Runtime**: `antigravity/installation_id`, `antigravity/antigravity_state.pbtxt`, `antigravity/daemon/`, `antigravity/presence/`, `antigravity/crashes/`, `antigravity/cache/`, `antigravity/bin/`, `antigravity/builtin/`, `antigravity/lib/`, `antigravity/plugin_bin/`, `antigravity/plugin_cli_shims/`, `antigravity/plugin_data/`, `antigravity/brain/*/.tempmediaStorage/`, `antigravity/brain/*/browser_sandbox/`
- **Project VCS / Build / Dependencies**: `.git`, `node_modules`, `.venv`, `venv`, `__pycache__`, `target`, `dist`, `build`, `cache`, `caches`, `logs`, `.ds_store`, symlinks / junctions / reparse points.

---

## 2. `.rehome` Archive Format (`format: "antigravity-rehome"`, `schema_version: 2`, backward-compatible with `v1`)

### 2.1 `.rehome` v2 (`ARH2`) Binary Container (Default since v0.2.0)

`.rehome` v2 replaces per-file Deflate ZIP with a multi-threaded, content-addressed, append-only container:

```text
[ 16-byte Header ]        b"ARH2REHM" + u32 LE version (2) + u32 LE flags (0)
[ Data Blocks 0..N ]      Sequential blocks:
                            codec=0 (RAW): pre-compressed media/archives stored verbatim (zero wasted CPU)
                            codec=1 (ZSTD): ~32 MB Solid Zstd blocks (level 7+, 64 MB LDM window) grouped by file type
[ Metadata Index ]        Zstd-compressed UTF-8 JSON (`V2Index`: generation, PackageManifest, blocks[], entries[])
[ 48-byte Footer ]        b"ARH2END!" + u64 LE meta_offset + u64 LE meta_len + u64 LE generation
                          + u64 LE prev_footer_end + 8-byte SHA-256 prefix of compressed metadata
```

- **Content-Addressed Deduplication (CAS)**: Identical files (by SHA-256) within an export or across overlay generations share a single `(block_id, offset_in_block)` reference.
- **O(1) Metadata Inspection & Merkle Hash**: Reading the manifest/index requires only a single 48-byte EOF seek (`< 5 ms` on multi-GB packages). The package identity hash is `SHA-256(meta_compressed || footer_bytes)`, which transitively commits to every `block.stored_sha256` and every `entry.sha256`.
- **Append-Only Single-File Overlay**: In-place overlay updates (`base_package_path == output_path`) append only new/modified delta blocks + a new generation metadata index + 48-byte footer to EOF (`O(delta)` I/O). On any write error, the file is truncated back to `orig_len` so the previous generation stays intact. Automatic compaction runs when saving to a new file or when dead bytes exceed both 40% and 48 MB.
- **Legacy v1 Compatibility**: Both the Desktop app (Rust) and Python CLI (`core-py`) auto-detect the magic header (`ARH2REHM` vs `PK\x03\x04`) and seamlessly inspect, plan, restore, and upgrade legacy v1 ZIP `.rehome` archives.

Logical payload paths stored inside `V2Index.entries` (and legacy v1 ZIP):

```text
projects/<project_id>/files/...                  # Selected project workspace trees
antigravity/config/projects/<project_id>.json    # Project definitions for selected projects/conversations
antigravity/conversations/<cid>.db               # Checkpointed DELETE-mode SQLite DB (+ optional VACUUM)
antigravity/metadata/summaries.json              # Selected rows from conversation_summaries.db
antigravity/metadata/raw_summaries/<cid>.pb      # Raw protobuf summary blob per conversation
antigravity/metadata/fts.json                    # Selected rows from conversations_fts
antigravity/metadata/parents.json                # Selected rows from conversation_parents
antigravity/metadata/plugins_config.json         # Selected plugin entries from config/config.json
antigravity/brain/<cid>/...                      # Selected brain artifacts & generated images
antigravity/annotations/<cid>.pbtxt              # Optional per-conversation annotation
antigravity/chapter_titles/<cid>.pb              # Optional per-conversation chapter titles
antigravity/voice_chats/<cid>.{json,meta}        # Optional per-conversation voice chat logs
antigravity/config/skills/<name>/...             # Selected skills
antigravity/config/plugins/<name>/...            # Selected plugins
antigravity/config/mcp_config.json               # Optional user MCP config (only if selected & secret-free)
```

### Security & Integrity Invariants

1. **Path Normalization**: Every archive entry must be UTF-8, relative, forward-slash separated, free of `..`, drive letters, Windows reserved device names (`CON`, `NUL`, `COM1`, etc.), or forbidden characters.
2. **Symlink Prohibition**: Neither export nor restore ever follows symlinks or directory junctions outside canonicalized local roots.
3. **SHA-256 Verification**: Every payload entry is hashed on export, verified on inspect, verified before apply, and verified after restore.
4. **Forbidden File Gate**: `inspect_package` scans every entry against exclusion rules; `forbidden_files_total > 0` blocks restore unconditionally.
5. **Transactional Backup & Rollback**: Every file mutated or created during restore is recorded in a transaction journal (`Prepared -> Applying -> Verifying -> Committed / RolledBack`). If any write or post-restore verification fails, all targets (including SQLite databases and their `-wal`/`-shm` companions) are automatically rolled back.

---

## 3. Lossless Protobuf Wire-Format Path Rewriter

Antigravity embeds workspace paths and `.gemini` home paths inside **binary Protobuf** payloads across:
- `conversation_summaries.raw_summary`
- `agyhub_summaries_proto.pb` (map entries `f1 = { f1: cid, f2: raw_summary }`)
- `conversations/<cid>.db`: `trajectory_metadata_blob.data`, `steps.{metadata, error_details, permissions, task_details, render_info, step_payload}`, `gen_metadata.data`, `executor_metadata.data`, `parent_references.data`, `battle_mode_infos.data`

### 3.1 Observed Path Spellings to Rewrite

For each mapped path pair `(source_path, target_path)` (including migrated projects AND `source_gemini_home -> target_gemini_home`):

1. **Percent-encoded `file:///` URI** (VS Code / Electron convention):
   - Windows: `file:///d%3A/Work/Demo/My%20App` (case-insensitive drive letter `d%3A` / `D%3A` / `d%3a`)
   - macOS: `file:///Users/alice/Projects/My%20App`
2. **Literal-colon `file:///` URI** (Go/Protobuf convention seen in `trajectory_metadata_blob` and `raw_summary`):
   - Windows: `file:///d:/Work/Demo/My%20App` (and unencoded space variant `file:///d:/Work/Demo/My App`)
3. **Native OS absolute paths**:
   - Windows backslash: `d:\Work\Demo\My App` / `D:\Work\Demo\My App`
   - Windows forward-slash: `d:/Work/Demo/My App` / `D:/Work/Demo/My App`
   - JSON-escaped Windows backslash: `d:\\Work\\Demo\\My App`
   - macOS/POSIX: `/Users/alice/Projects/My App`

Replacement order: **longest source prefix first** (so nested paths match before parent paths) and **boundary-aware** (only match when the next character is end-of-string, `/`, `\`, `"`, `'`, `)`, `]`, `,`, whitespace, `#`, or `?`, preventing `/proj` from corrupting `/proj-2`).

### 3.2 Wire-Format Rewriting Algorithm

Because we do not depend on proprietary `.proto` definitions (and some `wire_type=2` fields like `trajectory_metadata_blob.f15` contain opaque non-protobuf binary blobs), the rewriter operates strictly on standard Protobuf wire encoding:

1. Parse buffer sequentially into `(tag_varint, wire_type, payload)` records.
   - Only `wire_type in {0 (varint), 1 (64-bit), 2 (length-delimited), 5 (32-bit)}` and `1 <= field_number <= 536870911` are valid.
   - If the entire buffer does not parse cleanly to exact `len(buf)`, return the **original bytes unchanged** (opaque blob protection).
2. For each `wire_type == 2` field with payload `sub`:
   - **Fast-skip**: If none of the candidate ASCII/UTF-8 needle substrings appear anywhere in `sub`, keep `(tag, len(sub), sub)` verbatim without recursing (huge speedup on large blobs!).
   - **Case A — Complete nested Protobuf message**: If `sub` parses completely as a valid non-empty Protobuf message AND recursive rewriting changes at least one descendant field, re-encode with updated varint length prefix.
   - **Case B — UTF-8 String**: Otherwise, if `sub` decodes cleanly as UTF-8 text (without NUL bytes or control characters other than `\r\n\t`), apply the boundary-aware path/URI rewriter; if changed, re-encode with updated varint length prefix.
   - **Case C — Opaque binary**: Otherwise, keep `sub` verbatim.
3. **Post-rewrite invariant check**: Verify the emitted buffer re-parses cleanly from byte `0` to `len(out)` with identical field count, field numbers, and wire types as the input!

---

## 4. Merge & Conflict Semantics on Restore

### 4.1 `conversation_summaries.db` Merge
- If target `conversation_summaries.db` does not exist, initialize it with the exact Antigravity schema (`conversation_summaries`, `search_schema_version`, `conversations_fts` FTS5, `conversation_parents`, indexes).
- If target `conversation_summaries.db` already exists:
  - Preserve all existing rows whose `conversation_id` is NOT in the imported set.
  - For imported conversations: `INSERT OR REPLACE` into `conversation_summaries` with rewritten `workspace_uris` and rewritten `raw_summary` blob.
  - Delete stale FTS5 rows for the imported `conversation_id`s and insert rewritten `conversations_fts` rows (updating `workspace` / `project` columns when project dir/name changed).
  - Upsert `conversation_parents` rows for imported parent/child links.
- Run `PRAGMA integrity_check` after commit.

### 4.2 `agyhub_summaries_proto.pb` Merge
- Parse target `agyhub_summaries_proto.pb` (if present) into ordered `(conversation_id, raw_entry_bytes)` pairs (`field 1` entries).
- Replace existing entries matching imported `conversation_id`s with freshly encoded `f1(entry) = { f1: cid, f2: rewritten_raw_summary }`, and append new imported entries.
- Preserve all untouched target entries byte-for-byte.

### 4.3 `config/projects/<project_id>.json` & `config/config.json` Merge
- For each project JSON in the package, rewrite `projectResources.resources[].folderUri` to the target project's `file:///` URI (using `%3A` on Windows drive letters and percent-encoding UTF-8 / spaces to match Antigravity's native convention).
- For `config/config.json`: read target `config.json` (or initialize `{}`), merge only the migrated plugin entries under `plugins[<name>]` without clobbering target's `userSettings` or already-installed target plugins.
