---
name: antigravity-rehome
description: Offline Google Antigravity Desktop migration CLI & workflow (Windows <-> macOS). Export projects, conversations, brain artifacts, skills, plugins, and generated images into a verified .rehome archive and merge-restore safely on another computer.
---

# Antigravity ReHome Skill

Use this skill when migrating **Google Antigravity Desktop** (`~/.gemini/antigravity` + `~/.gemini/config`) between Windows and macOS or backing up before a system reinstall.

## Safety Rules

1. **Never overwrite the entire `~/.gemini` directory.**
2. **Never package or transmit credentials** (`antigravity-unified-session`, `plugin-secrets.json`, Cookies, `.env`, `*.key`, `*.pem`).
3. **Ensure Antigravity Desktop is completely closed** before running `restore` or `rollback`.
4. **Keep the `.rehome` archive and backup directory** until you reopen Antigravity, see the restored project and old messages, and successfully send a follow-up message in the restored conversation.

## CLI Workflow (`core-py`)

```bash
# 1. Discover local Antigravity projects, conversations, skills, and plugins
python -m antigravity_rehome.cli discover

# 2. Pack selected projects & conversations into a verified .rehome archive
python -m antigravity_rehome.cli pack \
  --output /path/to/handoff.rehome \
  --project <PROJECT_UUID> \
  --conversation <CONVERSATION_UUID> \
  --all-skills --all-plugins

# 3. Verify checksums & forbidden-file gate on the new computer
python -m antigravity_rehome.cli inspect /path/to/handoff.rehome

# 4. Preview restore plan & check for conflicts
python -m antigravity_rehome.cli plan /path/to/handoff.rehome \
  --target-gemini-home ~/.gemini \
  --projects-root ~/Projects

# 5. Apply transactional restore (after completely quitting Antigravity Desktop)
python -m antigravity_rehome.cli restore /path/to/handoff.rehome \
  --target-gemini-home ~/.gemini \
  --projects-root ~/Projects \
  --backup-root ~/ReHomeBackups \
  --confirm-closed

# 6. Roll back if needed
python -m antigravity_rehome.cli rollback \
  --backup-root ~/ReHomeBackups \
  --transaction-id <TRANSACTION_ID>
```

Set `PYTHONPATH=core-py` (or run from `core-py/`) when invoking `python -m antigravity_rehome.cli`.
