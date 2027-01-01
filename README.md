# Antigravity ReHome

[中文](README.md) · [English](README.en.md) · [![Releases](https://img.shields.io/github/v/release/yufancheng603-sudo/antigravity-rehome?label=Desktop)](https://github.com/yufancheng603-sudo/antigravity-rehome/releases/latest)

> 基于 [CalebYcj/codex-rehome](https://github.com/CalebYcj/codex-rehome)（MIT 许可证）改造，专为 **Google Antigravity Desktop**（`~/.gemini/antigravity` + `~/.gemini/config`）打造的离线跨机迁移工具，支持 Windows 与 macOS 双向迁移。

## 下载与安装

- **Windows x64 安装包**：前往 [Releases](https://github.com/yufancheng603-sudo/antigravity-rehome/releases/latest) 下载 `Antigravity.ReHome_*_x64-setup.exe`
- **macOS（Universal）**：推送/发版后可由 GitHub Actions 自动构建 `.dmg`（或本地运行 `npm run tauri build`）

换电脑或重装系统时，将 Antigravity 的**项目代码、历史对话（含父子子 Agent 轨迹）、Brain 产物、Skills、插件与 MCP 配置**打包为一个带 SHA-256 校验的 `.rehome` 离线迁移包，在新电脑上自动重写路径并合并进本机数据库。

## 核心能力

| 模块 | 覆盖内容 | 迁移方式 |
| --- | --- | --- |
| **项目代码与登记** | `~/.gemini/config/projects/*.json` 与工作区文件 | 自动重写 `folderUri`（支持空格、中文 UTF-8、`file:///d%3A/...` ↔ `file:///Users/...`），默认排除 `.git`、`node_modules`、`.venv`、`.env`、密钥、符号链接 |
| **历史对话与索引** | `conversations/<id>.db`、`conversation_summaries.db`（含 FTS5 与 `conversation_parents`）、`agyhub_summaries_proto.pb` | 导出采用 **SQLite 在线备份快照**防 WAL 撕裂；导入采用**无损 Protobuf 线格式重写器**递归更新所有路径与 URI（保护非 Protobuf 二进制块如 `f15`），并与目标机现有记录**无损合并**而非覆盖 |
| **Brain 产物与附属文件** | `brain/<id>/` 文档/图片/`scratch/`/`.user_uploaded/`、`annotations/`、`chapter_titles/`、`voice_chats/` | 自动排除 `.tempmediaStorage/` 与 `browser_sandbox/` 临时缓存，重写 Markdown/JSON 内嵌路径 |
| **Skills / 插件 / MCP** | `config/skills/`、`.agents/skills/`、`config/plugins/`、`config/config.json`、可选 `config/mcp_config.json` | 保留插件 OAuth 提供商声明（`auth.json`/`remote_auth.json`），自动重写插件 `mcp_config.json` 中的 `~/.gemini` 与项目路径，合并插件注册表到目标 `config.json` |
| **安全隔离与原子回滚** | 全量事务日志 + 自动备份 | 永不打包登录态（`antigravity-unified-session`、`plugin-secrets.json`、Cookies、`.env`、私钥）；导入/回滚前检查 `Antigravity` 进程已退出；任一步失败自动回滚 |

## 目录结构

- `core-py/` — 零第三方依赖的 Python 3 核心引擎、命令行工具（CLI）与真机只读隔离验收测试
- `desktop/` — 完整 Tauri v2（Rust 后端 + React/TypeScript 前端）桌面图形客户端，支持 Windows / macOS
- `docs/antigravity-migration-spec.md` — 完整的存储结构逆向说明、`.rehome` 包协议与 Protobuf 重写算法规范
- `antigravity-rehome/SKILL.md` — 供 Antigravity Agent 调用的离线迁移 Skill

## 快速使用

### 方式一：Python CLI（零依赖，立即可用）

```powershell
# 在项目根目录运行（需要 Python 3.10+）
$env:PYTHONPATH = ".\core-py"

# 1. 扫描本机 Antigravity 数据
python -m antigravity_rehome.cli discover

# 2. 打包迁移包（导出后把 .rehome 传到新电脑）
python -m antigravity_rehome.cli pack --output D:\handoff.rehome --all-projects --all-conversations --all-skills --all-plugins

# 3. 在新电脑校验迁移包
python -m antigravity_rehome.cli inspect D:\handoff.rehome

# 4. 完全退出 Antigravity Desktop 后执行还原（自动备份，支持回滚）
python -m antigravity_rehome.cli restore D:\handoff.rehome `
  --target-gemini-home "$env:USERPROFILE\.gemini" `
  --projects-root "D:\Projects" `
  --backup-root "D:\ReHomeBackups" `
  --confirm-closed
```

### 方式二：Tauri 桌面客户端（开发与构建）

```powershell
cd desktop
npm install
npm run build         # TypeScript + Vite 前端构建
npx vitest run        # 前端 UI 测试
cd src-tauri
cargo test            # Rust 核心单测 + 集成/真机验收测试
cd ..
npm run tauri build   # 打包本机安装程序（Windows NSIS / macOS DMG）
```

## 开源致谢

本项目基于 [CalebYcj/codex-rehome](https://github.com/CalebYcj/codex-rehome)（MIT License）架构改造，保留原项目 MIT 许可声明，核心发现、SQLite/FTS5/Protobuf 线格式引擎与 Antigravity 生态适配为针对 Google Antigravity 重写实现。
