import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { I18nProvider } from "../../lib/i18n";
import * as api from "../../lib/api";
import SupportPanel from "./SupportPanel";

vi.mock("../../lib/api", () => ({
  prepareSupport: vi.fn(),
  copySupportText: vi.fn(),
  openSupportIssue: vi.fn(),
  recheckSupport: vi.fn(),
  openPath: vi.fn(),
}));
const preview = {
  support_id: "incident",
  agent_text: "Antigravity ReHome private evidence",
  github_text: "Antigravity ReHome public summary",
  saved: true,
  reveal_id: "reveal",
  can_recheck: true,
};
function incident() {
  render(
    <I18nProvider>
      <SupportPanel source={{ kind: "incident", support_id: "incident" }} />
    </I18nProvider>,
  );
  return userEvent.setup();
}

beforeEach(() => {
  vi.resetAllMocks();
  localStorage.clear();
  vi.mocked(api.prepareSupport).mockResolvedValue(preview);
  vi.mocked(api.copySupportText).mockResolvedValue();
  vi.mocked(api.openSupportIssue).mockResolvedValue("opened");
});

describe("support handoff", () => {
  it("opens a prominent incident solution and prepares Antigravity text", async () => {
    incident();
    expect(
      await screen.findByText("操作未完成，已备好 Antigravity 排查内容"),
    ).toBeVisible();
    expect(screen.getByRole("button", { name: "收起" })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(screen.getByDisplayValue(preview.agent_text)).toBeVisible();
    expect(api.prepareSupport).toHaveBeenCalledExactlyOnceWith(
      { kind: "incident", support_id: "incident" },
      "zh-CN",
      "",
      false,
    );
  });

  it("keeps the public GitHub path optional and never posts automatically", async () => {
    const user = incident();
    await screen.findByDisplayValue(preview.agent_text);
    await user.click(screen.getByRole("button", { name: "预览 GitHub 问题" }));
    expect(await screen.findByDisplayValue(preview.github_text)).toBeVisible();
    expect(api.openSupportIssue).not.toHaveBeenCalled();
    await user.click(
      screen.getByRole("button", { name: "返回 Antigravity 求助内容" }),
    );
    expect(screen.getByDisplayValue(preview.agent_text)).toBeVisible();
  });

  it("requires failure confirmation for a completed import", async () => {
    render(
      <I18nProvider>
        <SupportPanel
          source={{ kind: "transaction", transaction_id: "successful-import" }}
        />
      </I18nProvider>,
    );
    const user = userEvent.setup();
    expect(api.prepareSupport).not.toHaveBeenCalled();
    await user.click(screen.getByText("项目或对话找不到、打不开？获取帮助"));
    expect(screen.getByText("生成给 Antigravity 的求助内容")).toBeDisabled();
    await user.click(screen.getByRole("checkbox"));
    await user.click(screen.getByText("生成给 Antigravity 的求助内容"));
    expect(api.prepareSupport).toHaveBeenCalledWith(
      { kind: "transaction", transaction_id: "successful-import" },
      "zh-CN",
      "",
      true,
    );
    await screen.findByDisplayValue(preview.agent_text);
  });

  it("renders English and discards stale preparation after switching incidents", async () => {
    localStorage.setItem("rehome.locale", "en");
    let finishFirst!: (value: typeof preview) => void;
    vi.mocked(api.prepareSupport).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          finishFirst = resolve;
        }),
    );
    const view = render(
      <I18nProvider>
        <SupportPanel source={{ kind: "incident", support_id: "first" }} />
      </I18nProvider>,
    );
    expect(screen.getByText("Preparing details from this failure…")).toBeVisible();
    view.rerender(
      <I18nProvider>
        <SupportPanel source={{ kind: "incident", support_id: "second" }} />
      </I18nProvider>,
    );
    await screen.findByDisplayValue(preview.agent_text);
    finishFirst({ ...preview, agent_text: "stale evidence" });
    await waitFor(() =>
      expect(screen.queryByDisplayValue("stale evidence")).toBeNull(),
    );
  });
});
