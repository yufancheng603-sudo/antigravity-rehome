# Antigravity ReHome

[中文](README.md) · [English](README.en.md) · [![Releases](https://img.shields.io/github/v/release/yufancheng603-sudo/antigravity-rehome?label=Desktop)](https://github.com/yufancheng603-sudo/antigravity-rehome/releases/latest)

> Adapted from [CalebYcj/codex-rehome](https://github.com/CalebYcj/codex-rehome) (MIT License) for **Google Antigravity Desktop** (`~/.gemini/antigravity` + `~/.gemini/config`).

Offline migration tool for **Windows and macOS** that packages your Antigravity projects, conversation SQLite histories (including subagent/child trajectories), Brain artifacts, skills, plugins, and optional MCP configs into a single SHA-256 verified `.rehome` archive and merge-restores them on another computer.

## Highlights

- **Lossless Protobuf Wire-Format Rewriting**: Rewrites Windows/macOS paths and `file:///` URIs inside `raw_summary`, `agyhub_summaries_proto.pb`, `trajectory_metadata_blob`, and `steps.*` while updating varint length prefixes and leaving opaque binary blobs untouched.
- **Non-Destructive Merge**: Merges imported conversations into target `conversation_summaries.db` (including FTS5 binary offset columns & `conversation_parents`), `agyhub_summaries_proto.pb`, and `config/config.json` without overwriting existing target conversations or settings.
- **WAL-Safe Online Snapshots**: Uses SQLite's online Backup API (`sqlite3_backup`) on export so live databases are never torn.
- **Strict Security Exclusions**: Never packs credentials (`antigravity-unified-session`, `plugin-secrets.json`, Cookies), `.env`, private keys, `.git`, `node_modules`, `.venv`, `.tempmediaStorage`, or `browser_sandbox`, while preserving Antigravity plugin OAuth provider schema manifests (`auth.json`).
- **Transactional Backup & Rollback**: Automatically backs up every modified target before writing and rolls back cleanly on any failure or user undo.

See [docs/antigravity-migration-spec.md](docs/antigravity-migration-spec.md) for full technical details.
