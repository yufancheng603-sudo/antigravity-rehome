import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import App from "./App";

const api = vi.hoisted(() => ({
  applyRestore: vi.fn(),
  buildRestorePlan: vi.fn(),
  createPackage: vi.fn(),
  discoverAntigravity: vi.fn(),
  inspectPackage: vi.fn(),
  listTransactions: vi.fn(),
  loadExistingPackageForUpdate: vi.fn(),
  openPath: vi.fn(),
  openRestoredThread: vi.fn(),
  rollbackTransaction: vi.fn(),
  selectRestoreDestinations: vi.fn(),
  prepareSupport: vi.fn(),
  copySupportText: vi.fn(),
  openSupportIssue: vi.fn(),
  recheckSupport: vi.fn(),
}));

const updater = vi.hoisted(() => ({
  checkForUpdates: vi.fn(),
  installCheckedUpdate: vi.fn(),
}));

vi.mock("./lib/api", () => api);
vi.mock("./lib/updater", () => updater);

import {
  inventory,
  preview,
  basePlan,
  committedTransaction,
} from "./test/fixtures";

beforeEach(() => {
  vi.resetAllMocks();
  window.localStorage.clear();
  api.discoverAntigravity.mockResolvedValue(inventory);
  api.listTransactions.mockResolvedValue({ transactions: [], warnings: [] });
  api.inspectPackage.mockResolvedValue(preview);
  api.selectRestoreDestinations.mockResolvedValue({
    selection_id: "13131313-1313-4131-8131-131313131313",
    target_gemini_home: inventory.gemini_home,
    projects_root: "C:\\Restored Projects",
    backup_root: "C:\\ReHome Backups",
  });
  api.buildRestorePlan.mockResolvedValue(basePlan);
  api.openPath.mockResolvedValue(undefined);
  api.openRestoredThread.mockResolvedValue("registered");
  api.rollbackTransaction.mockResolvedValue({
    transaction_id: committedTransaction.transaction_id,
    completed_at: "2026-12-30T09:10:00Z",
    restored_files: 8,
    success: true,
  });
  api.applyRestore.mockResolvedValue({
    transaction_id: committedTransaction.transaction_id,
    package_id: preview.manifest.package_id,
    completed_at: "2026-12-30T09:05:00Z",
    restored_files: 8,
    restored_bytes: 4096,
    registrations: [],
    verification: {
      package_checksum_valid: true,
      files_valid: true,
      sessions_valid: true,
      summaries_db_valid: true,
      agyhub_proto_valid: true,
      path_mapping_valid: true,
      forbidden_files_absent: true,
      project_files_valid: true,
      project_configs_valid: true,
      app_registration_valid: true,
      app_visible_ready: false,
    },
  });
  updater.checkForUpdates.mockResolvedValue({
    status: "current",
    currentVersion: "0.1.0",
  });
  updater.installCheckedUpdate.mockResolvedValue(undefined);
});

describe("Antigravity ReHome Desktop workflows", () => {
  it("shows detected ~/.gemini home and switches language to English", async () => {
    const user = userEvent.setup();
    render(<App />);
    expect(await screen.findByText("本机已就绪")).toBeInTheDocument();
    expect(screen.getByText(inventory.gemini_home)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "更多选项" }));
    await user.click(screen.getByRole("menuitem", { name: "English" }));
    expect(
      screen.getByRole("heading", { name: "Bring your work with you." }),
    ).toBeInTheDocument();
  });

  it("completes export workflow with projects, chats, skills, plugins, and MCP option", async () => {
    const user = userEvent.setup();
    api.createPackage.mockResolvedValue({
      package_path: "C:\\Transfers\\handoff.rehome",
      package_id: "55555555-5555-5555-5555-555555555555",
      bytes_written: 40960,
      archive_hash: "deadbeef",
      reveal_id: "99999999-9999-4999-8999-999999999999",
      counts: {
        projects: 1,
        project_files: 12,
        conversations: 1,
        skills: 1,
        plugins: 1,
        generated_images: 0,
        sqlite_threads: 1,
      },
    });

    render(<App />);
    await screen.findByText("本机已就绪");
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    );
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(
      screen.getByRole("button", { name: "选择保存位置并创建" }),
    );

    expect(await screen.findByText("迁移包已创建")).toBeInTheDocument();
    expect(api.createPackage).toHaveBeenCalledTimes(1);
    expect(api.createPackage.mock.calls[0][0]).toMatchObject({
      project_ids: [inventory.projects[0].project_id],
      conversation_ids: [inventory.conversations[0].task_id],
      include_mcp_config: false,
      include_brain_logs: false,
    });
  });

  it("completes import workflow requiring Antigravity closed confirmation", async () => {
    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("本机已就绪");

    await user.click(screen.getByRole("button", { name: "前往导入" }));
    await user.click(screen.getByRole("button", { name: "选择迁移包" }));
    await screen.findByText("macOS");
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(screen.getByRole("button", { name: "选择项目保存位置" }));
    await user.click(screen.getByRole("button", { name: "预览导入内容" }));

    const importBtn = await screen.findByRole("button", {
      name: "导入到 Antigravity",
    });
    expect(importBtn).toBeDisabled();
    await user.click(
      screen.getByRole("checkbox", { name: "确认已完全退出 Antigravity" }),
    );
    expect(importBtn).toBeEnabled();
    await user.click(importBtn);

    expect(await screen.findByText("导入完成")).toBeInTheDocument();
    expect(api.applyRestore).toHaveBeenCalledWith(
      basePlan.plan_id,
      {
        antigravity_closed_confirmed: true,
        register_projects: true,
      },
      expect.any(Function),
    );
  });

  it("renders live percentage, remaining files, ETA, and migrated file list during export", async () => {
    const user = userEvent.setup();
    let finishExport!: (value: unknown) => void;
    api.createPackage.mockImplementation(
      (_selection: unknown, onProgress: (p: unknown) => void) =>
        new Promise((resolve) => {
          finishExport = resolve;
          onProgress({
            phase: "writing",
            current_item: "projects/1111/files/src/main.rs",
            completed_files: 6,
            total_files: 10,
            remaining_files: 4,
            completed_bytes: 6144,
            total_bytes: 10240,
            percent: 68,
            elapsed_ms: 4200,
            eta_seconds: 12,
            recent_items: [
              "projects/1111/files/README.md",
              "projects/1111/files/src/main.rs",
            ],
          });
        }),
    );

    render(<App />);
    await screen.findByText("本机已就绪");
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("checkbox", { name: "选择项目 rehome-app" }),
    );
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(
      screen.getByRole("button", { name: "选择保存位置并创建" }),
    );

    const progressbar = await screen.findByRole("progressbar", {
      name: "迁移总体进度",
    });
    expect(progressbar).toHaveAttribute("aria-valuenow", "68");
    expect(screen.getByText("68%")).toBeInTheDocument();
    expect(screen.getByText("4 个文件")).toBeInTheDocument();
    expect(screen.getByText("约 12 秒")).toBeInTheDocument();
    expect(
      screen.getByText("projects/1111/files/README.md"),
    ).toBeInTheDocument();

    finishExport({
      package_path: "C:\\Transfers\\handoff.rehome",
      package_id: "55555555-5555-5555-5555-555555555555",
      bytes_written: 10240,
      archive_hash: "deadbeef",
      reveal_id: "99999999-9999-4999-8999-999999999999",
      counts: {
        projects: 1,
        project_files: 10,
        conversations: 1,
        skills: 0,
        plugins: 0,
        generated_images: 0,
        sqlite_threads: 1,
      },
    });
    expect(await screen.findByText("迁移包已创建")).toBeInTheDocument();
  });

  it("loads an existing package, highlights new chats, and updates in place with reuse stats", async () => {
    const user = userEvent.setup();
    const newChatId = "88888888-8888-4888-8888-888888888888";
    api.discoverAntigravity.mockResolvedValue({
      ...inventory,
      conversations: [
        ...inventory.conversations,
        {
          task_id: newChatId,
          project_id: inventory.projects[0].project_id,
          title: "10 分钟后新增的对话",
          updated_at: "2026-12-30T10:15:00Z",
          content_hash: "",
          archive_path: `antigravity/conversations/${newChatId}.db`,
          step_count: 3,
          has_brain: false,
          classification: null,
        },
      ],
    });
    let finishLoadBase!: (value: unknown) => void;
    api.loadExistingPackageForUpdate.mockImplementation(
      (onProgress: (p: unknown) => void) =>
        new Promise((resolve) => {
          finishLoadBase = resolve;
          onProgress({
            phase: "verifying",
            current_item: "projects/1111/files/README.md",
            completed_files: 5,
            total_files: 12,
            remaining_files: 7,
            completed_bytes: 5120,
            total_bytes: 12288,
            percent: 54,
            elapsed_ms: 1400,
            eta_seconds: 3,
            recent_items: ["projects/1111/files/README.md"],
          });
        }),
    );
    let finishOverlay!: (value: unknown) => void;
    api.createPackage.mockImplementation(
      (_selection: unknown, onProgress: (p: unknown) => void) =>
        new Promise((resolve) => {
          finishOverlay = resolve;
          onProgress({
            phase: "writing",
            current_item: `antigravity/conversations/${newChatId}.db`,
            completed_files: 13,
            total_files: 15,
            remaining_files: 2,
            completed_bytes: 40000,
            total_bytes: 48000,
            percent: 82,
            elapsed_ms: 2100,
            eta_seconds: 4,
            recent_items: [`antigravity/conversations/${newChatId}.db`],
          });
        }),
    );

    render(<App />);
    await screen.findByText("本机已就绪");
    await user.click(screen.getByRole("button", { name: "前往导出" }));
    await user.click(
      screen.getByRole("button", { name: "叠加更新已有迁移包" }),
    );

    // Stage 1: live progress bar while reading & verifying existing base package
    expect(
      await screen.findByRole("heading", { name: "正在读取并比对已有迁移包" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("progressbar", { name: "迁移总体进度" }),
    ).toHaveAttribute("aria-valuenow", "54");
    expect(screen.getByText("7 个文件")).toBeInTheDocument();
    expect(screen.getByText("约 3 秒")).toBeInTheDocument();

    finishLoadBase({
      base_selection_id: "77777777-7777-4777-8777-777777777777",
      package_path: "C:\\Transfers\\handoff.rehome",
      package_id: "55555555-5555-5555-5555-555555555555",
      archive_hash: "aaaa1111",
      created_at: "2026-12-30T10:00:00Z",
      source_os: "windows",
      previous_counts: {
        projects: 1,
        project_files: 12,
        conversations: 1,
        skills: 0,
        plugins: 0,
        generated_images: 0,
        sqlite_threads: 1,
      },
      matched_project_ids: [inventory.projects[0].project_id],
      matched_conversation_ids: [inventory.conversations[0].task_id],
      matched_skill_ids: [],
      matched_plugin_ids: [],
      matched_generated_image_ids: [],
      include_mcp_config: false,
      include_brain_logs: false,
      new_conversation_ids: [newChatId],
      updated_conversation_ids: [inventory.conversations[0].task_id],
      new_project_ids: [],
      missing_projects_count: 0,
      missing_conversations_count: 0,
    });

    expect(await screen.findByText("检测到 1 条新增对话")).toBeInTheDocument();
    expect(screen.getByText("有新消息")).toBeInTheDocument();
    expect(screen.getByText("新对话")).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "一键勾选新增对话 (+1)" }),
    );
    await user.click(screen.getByRole("button", { name: "继续" }));
    await user.click(
      screen.getByRole("button", { name: "直接叠加更新原迁移包" }),
    );

    // Stage 2: live progress bar while executing the overlay update itself
    expect(
      await screen.findByRole("heading", { name: "正在叠加更新迁移包" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("progressbar", { name: "迁移总体进度" }),
    ).toHaveAttribute("aria-valuenow", "82");
    expect(screen.getByText("2 个文件")).toBeInTheDocument();
    expect(screen.getByText("约 4 秒")).toBeInTheDocument();

    finishOverlay({
      package_path: "C:\\Transfers\\handoff.rehome",
      package_id: "66666666-6666-4666-8666-666666666666",
      bytes_written: 48000,
      archive_hash: "bbbb2222",
      reveal_id: "99999999-9999-4999-8999-999999999999",
      reused_files: 12,
      updated_files: 3,
      parent_package_id: "55555555-5555-5555-5555-555555555555",
      counts: {
        projects: 1,
        project_files: 12,
        conversations: 2,
        skills: 0,
        plugins: 0,
        generated_images: 0,
        sqlite_threads: 2,
      },
    });

    expect(await screen.findByText("迁移包已叠加更新")).toBeInTheDocument();
    expect(
      screen.getByText("直接复用 12 个未变更文件 · 新打包/更新 3 个文件"),
    ).toBeInTheDocument();
    expect(api.createPackage).toHaveBeenCalledTimes(1);
    expect(api.createPackage.mock.calls[0][0]).toMatchObject({
      project_ids: [inventory.projects[0].project_id],
      conversation_ids: [inventory.conversations[0].task_id, newChatId],
      base_selection_id: "77777777-7777-4777-8777-777777777777",
      update_in_place: true,
    });
  });

  it("displays migration history and allows rolling back a committed transaction", async () => {
    const user = userEvent.setup();
    api.listTransactions.mockResolvedValue({
      transactions: [committedTransaction],
      warnings: [],
    });

    render(<App />);
    await screen.findByText("本机已就绪");
    await user.click(screen.getByRole("button", { name: "前往迁移记录" }));
    expect(await screen.findByText(committedTransaction.target_gemini_home)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "回滚此事务" }));
    await user.click(screen.getByRole("button", { name: "确认撤销" }));
    expect(api.rollbackTransaction).toHaveBeenCalledWith(
      committedTransaction.transaction_id,
      "rollback",
    );
  });
});
