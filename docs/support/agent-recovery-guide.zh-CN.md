# Antigravity ReHome 本机排查与恢复指南

1. **先只读诊断，切勿覆盖整个 `~/.gemini` 目录**。不要修改凭据文件（`antigravity-unified-session`、`plugin-secrets.json`、Cookies）。
2. **确认 Antigravity 已完全退出**：修改 `conversation_summaries.db`、`agyhub_summaries_proto.pb` 或 `conversations/*.db` 前，必须先完全关闭 Antigravity Desktop 及后台守护进程。
3. **核对四处关键路径**：
   - `~/.gemini/config/projects/<project_id>.json` 中的 `projectResources.resources[].folderUri` 是否指向新电脑上的项目目录（Windows 为 `file:///d%3A/...`，macOS 为 `file:///Users/...`）。
   - `~/.gemini/antigravity/conversation_summaries.db` 中对应 `conversation_id` 的 `workspace_uris` 和 `raw_summary` 是否已写入，且 `PRAGMA integrity_check` 返回 `ok`。
   - `~/.gemini/antigravity/agyhub_summaries_proto.pb` 中是否存在该 `conversation_id` 条目。
   - `~/.gemini/antigravity/conversations/<conversation_id>.db` 是否完整可读，且 `trajectory_metadata_blob` 已重写为新路径。
4. **验证标准**：重新打开 Antigravity Desktop，确认原项目出现在侧栏、历史消息完整可见，并在原对话中发送一条消息正常续聊，才算迁移成功。
