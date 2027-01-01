# Antigravity ReHome Local Troubleshooting & Recovery Guide

1. **Start read-only; never overwrite the entire `~/.gemini` directory.** Do not touch credentials (`antigravity-unified-session`, `plugin-secrets.json`, or Cookies).
2. **Ensure Antigravity is completely closed** before touching `conversation_summaries.db`, `agyhub_summaries_proto.pb`, or `conversations/*.db`.
3. **Check the four key locations**:
   - `~/.gemini/config/projects/<project_id>.json` -> `projectResources.resources[].folderUri` points to the new folder URI (`file:///d%3A/...` on Windows, `file:///Users/...` on macOS).
   - `~/.gemini/antigravity/conversation_summaries.db` -> selected `conversation_id` rows exist with updated `workspace_uris` and `raw_summary`, and `PRAGMA integrity_check` returns `ok`.
   - `~/.gemini/antigravity/agyhub_summaries_proto.pb` -> contains entries for imported `conversation_id`s.
   - `~/.gemini/antigravity/conversations/<conversation_id>.db` -> passes `PRAGMA integrity_check` and `trajectory_metadata_blob` reflects the new path.
4. **Final verification**: Reopen Antigravity Desktop, confirm the project appears in the sidebar, old messages load, and sending a new message in the original conversation succeeds.
