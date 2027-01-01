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
    expect(api.applyRestore).toHaveBeenCalledWith(basePlan.plan_id, {
      antigravity_closed_confirmed: true,
      register_projects: true,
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
