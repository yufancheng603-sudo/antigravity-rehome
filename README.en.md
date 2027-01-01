# Antigravity ReHome

[中文](README.md) · [English](README.en.md) · [![Releases](https://img.shields.io/github/v/release/yufancheng603-sudo/antigravity-rehome?label=Desktop)](https://github.com/yufancheng603-sudo/antigravity-rehome/releases/latest)

> Adapted from [CalebYcj/codex-rehome](https://github.com/CalebYcj/codex-rehome) (MIT License) for **Google Antigravity Desktop** (`~/.gemini/antigravity` + `~/.gemini/config`).

Offline migration tool for **Windows and macOS** that packages your Antigravity projects, conversation SQLite histories (including subagent/child trajectories), Brain artifacts, skills, plugins, and optional MCP configs into a single SHA-256 verified `.rehome` archive and merge-restores them on another computer.

## Highlights

- **Lossless Protobuf Wire-Format Rewriting**: Rewrites Windows/macOS paths and `file:///` URIs inside `raw_summary`, `agyhub_summaries_proto.pb`, `trajectory_metadata_blob`, and `steps.*` while updating varint length prefixes and leaving opaque binary blobs untouched.
- **Non-Destructive Merge**: Merges imported conversations into target `conversation_summaries.db` (including FTS5 binary offset columns & `conversation_parents`), `agyhub_summaries_proto.pb`, and `config/config.json` without overwriting existing target conversations or settings.
- **WAL-Safe Online Snapshots**: Uses SQLite's online Backup API (`sqlite3_backup`) on export so live databases are never torn.
- **Strict Security Exclusions**: Never packs credentials (`antigravity-unified-session`, `plugin-secrets.json`, Cookies), `.env`, private keys, `.git`, `node_modules`, `.venv`, `.tempmediaStorage`, or `browser_sandbox`, while preserving Antigravity plugin OAuth provider schema manifests (`auth.json`).
- **Real-Time Migration Progress**: Streams live per-file and per-chunk progress during both export and import, displaying overall percentage (`0%–100%`), phase steps, migrated/remaining file counts, byte throughput, elapsed time, dynamic ETA, active file path, and a live migrated-files feed.
- **`.rehome` v2 (`ARH2`) High-Speed Compact Container**: Multi-threaded Solid Zstd (64 MB long-distance matching window), SHA-256 content-addressed deduplication (CAS), zero-recompression passthrough for already-compressed media, and O(1) footer-seek metadata inspection — cutting archive size by >50% while staying 100% backward-compatible with legacy v1 ZIP `.rehome` packages.
- **Append-Only Incremental Overlay Update**: Load any existing `.rehome` package in milliseconds to restore your previous selection and highlight new/updated chats. In-place overlay updates append only changed delta blocks + a new Zstd metadata index & crash-safe trailer to EOF (with automatic rollback truncation on error and automatic compaction when dead space grows).
- **Transactional Backup & Rollback**: Automatically backs up every modified target before writing and rolls back cleanly on any failure or user undo.

See [docs/antigravity-migration-spec.md](docs/antigravity-migration-spec.md) for full technical details.
