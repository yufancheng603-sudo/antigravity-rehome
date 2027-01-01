import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import {
  CheckCircle2,
  Bot,
  ChevronDown,
  ChevronRight,
  FileArchive,
  FolderOpen,
  Image,
  Layers,
  LoaderCircle,
  MessageSquareText,
  PackagePlus,
  Puzzle,
  RefreshCw,
  Sparkles,
} from "lucide-react";

import MigrationProgressView, {
  type MigratedFileEntry,
} from "../../components/MigrationProgressView";
import StepBar from "../../components/StepBar";
import SelectionCheckbox from "../../components/SelectionCheckbox";
import {
  createPackage,
  loadExistingPackageForUpdate,
  openPath,
} from "../../lib/api";
import { useI18n } from "../../lib/i18n";
import SupportPanel from "../support/SupportPanel";
import {
  errorMessage,
  failureReason,
  supportIdFromError,
  type AntigravityInventory,
  type ConversationEntry,
  type CreatePackageReport,
  type LoadedBasePackage,
  type MigrationProgress,
  type OptionalContentEntry,
} from "../../lib/types";

interface SendPageProps {
  headingRef: RefObject<HTMLHeadingElement | null>;
  inventory: AntigravityInventory | null;
  onOperationStart: () => void;
  onOperationEnd: () => void;
  onHome: () => void;
}

function isUnsupportedConversation(conversation: ConversationEntry, unsupportedPaths?: string[]) {
  if (!unsupportedPaths) return conversation.archive_path.toLowerCase().endsWith(".jsonl.zst");
  const relative = "/" + conversation.archive_path.replace(/^codex\//, "");
  return unsupportedPaths.some((path) => path.replace(/\\/g, "/").endsWith(relative));
}

function isSubagent(conversation: ConversationEntry) {
  return Boolean(conversation.classification && !conversation.classification.fork_only);
}

const segmentedRollout =
  /^rollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}[_-]([\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12})\.jsonl(?:\.zst)?$/i;
function rolloutBasename(path: string) {
  return path.split(/[\\/]/).at(-1) ?? "";
}

export default function SendPage({
  headingRef,
  inventory,
  onOperationStart,
  onOperationEnd,
  onHome,
}: SendPageProps) {
  const { t } = useI18n();
  const [step, setStep] = useState<"selection" | "review">("selection");
  const [search, setSearch] = useState("");
  const [projects, setProjects] = useState<Set<string>>(new Set());
  const [conversations, setConversations] = useState<Set<string>>(new Set());
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [skills, setSkills] = useState<Set<string>>(new Set());
  const [plugins, setPlugins] = useState<Set<string>>(new Set());
  const [images, setImages] = useState<Set<string>>(new Set());
  const [includeMcpConfig, setIncludeMcpConfig] = useState(false);
  const [includeBrainLogs, setIncludeBrainLogs] = useState(false);
  const [report, setReport] = useState<CreatePackageReport | null>(null);
  const [basePackage, setBasePackage] = useState<LoadedBasePackage | null>(null);
  const [baseLoadState, setBaseLoadState] = useState<"picking" | "running" | null>(null);
  const [exportState, setExportState] = useState<"choosing" | "running" | null>(null);
  const [exportMode, setExportMode] = useState<"export" | "overlay">("export");
  const [exportProgress, setExportProgress] = useState<MigrationProgress | null>(null);
  const [migratedFiles, setMigratedFiles] = useState<MigratedFileEntry[]>([]);
  const nextEntryId = useRef(1);
  const busy = exportState !== null || baseLoadState !== null;
  const [error, setError] = useState<string | null>(null);
  const [failedChat, setFailedChat] = useState<string | null>(null);
  const [historyIssue, setHistoryIssue] = useState(false);
  const [supportId, setSupportId] = useState<string | null>(null);

  const projectGroups = useMemo(() => {
    if (!inventory) return [];
    return inventory.projects
      .filter((project) => !project.is_sidecar_only)
      .map((project) => ({
        ...project,
        conversations: inventory.conversations.filter(
          (conversation) => conversation.project_id === project.project_id,
        ),
      }));
  }, [inventory]);
  const unassociatedConversations = useMemo(() => {
    if (!inventory) return [];
    const workspaceIds = new Set(
      inventory.projects
        .filter((p) => !p.is_sidecar_only)
        .map((p) => p.project_id),
    );
    return inventory.conversations.filter(
      (conversation) =>
        conversation.project_id === null ||
        !workspaceIds.has(conversation.project_id),
    );
  }, [inventory]);

  const hasContent =
    projects.size +
      conversations.size +
      skills.size +
      plugins.size +
      images.size +
      (includeMcpConfig ? 1 : 0) >
    0;
  const exportableConversations = useMemo(
    () => inventory?.conversations.filter((item) => !isUnsupportedConversation(item, inventory.unsupported_conversation_paths)) ?? [],
    [inventory],
  );
  const baseNewConvIds = useMemo(
    () => new Set(basePackage?.new_conversation_ids ?? []),
    [basePackage],
  );
  const baseUpdatedConvIds = useMemo(
    () => new Set(basePackage?.updated_conversation_ids ?? []),
    [basePackage],
  );
  const baseMatchedConvIds = useMemo(
    () => new Set(basePackage?.matched_conversation_ids ?? []),
    [basePackage],
  );
  const unselectedNewConvIds = useMemo(
    () =>
      exportableConversations
        .filter(
          (item) =>
            baseNewConvIds.has(item.task_id) && !conversations.has(item.task_id),
        )
        .map((item) => item.task_id),
    [exportableConversations, baseNewConvIds, conversations],
  );
  const unsupportedCount =
    inventory?.unsupported_conversation_paths?.length ??
    inventory?.conversations.filter((item) => isUnsupportedConversation(item)).length ?? 0;
  const dependencies = useMemo(() => {
    const byId = new Map(inventory?.conversations.map((item) => [item.task_id, item]));
    const required = new Set<string>();
    const blockedById = new Map<string, boolean>();
    const blockedSelections: string[] = [];
    const invalid = new Set<string>();
    const linkedHistory = new Set<string>();
    let cycle: string[] | null = null;
    for (const selected of conversations) {
      const path = new Set<string>();
      let id: string | null | undefined = selected;
      let blocked = false;
      while (id) {
        if (path.has(id)) {
          blocked = true;
          if (!cycle) {
            const visited = [...path];
            cycle = [...visited.slice(visited.indexOf(id)), id];
          }
          break;
        }
        const previouslyBlocked = blockedById.get(id);
        if (previouslyBlocked !== undefined) {
          blocked = previouslyBlocked;
          break;
        }
        path.add(id);
        const item = byId.get(id);
        if (!item || isUnsupportedConversation(item, inventory?.unsupported_conversation_paths)) {
          blocked = true;
          break;
        }
        if (item.classification?.history_invalid) {
          invalid.add(id);
          blocked = true;
          break;
        }
        if (item.classification?.linked_segments) {
          linkedHistory.add(id);
          break;
        }
        const source: string | null | undefined = item.classification?.required_source_id;
        if (source && !conversations.has(source)) required.add(source);
        id = source;
      }
      for (const visited of path) blockedById.set(visited, blocked);
      if (blocked) blockedSelections.push(selected);
    }
    const unmatched = new Set([...required].filter((id) => !byId.has(id)));
    const matchedRollouts = new Set<string>();
    if (unmatched.size) {
      for (const file of inventory?.conversation_paths ?? []) {
        const name = rolloutBasename(file);
        const rolloutId = segmentedRollout.exec(name)?.[1].toLowerCase();
        if (rolloutId && unmatched.delete(rolloutId)) matchedRollouts.add(rolloutId);
        if (!unmatched.size) break;
      }
    }
    return {
      cycle,
      invalid: [...invalid].map((id) => ({ id, title: byId.get(id)?.title ?? id })),
      linkedHistory: [...linkedHistory].map((id) => ({ id, title: byId.get(id)?.title ?? id })),
      blockedSelections,
      missing: [...required].map((id) => ({ id, item: byId.get(id), hasMatchingRollout: matchedRollouts.has(id) })),
    };
  }, [inventory, conversations]);
  const hasSelectableContent = Boolean(
    inventory &&
      inventory.projects.filter(
        (project) => project.source_available && !project.is_sidecar_only,
      ).length +
        exportableConversations.length +
        inventory.skills.length +
        inventory.plugins.length +
        inventory.generated_images.length >
        0,
  );
  const allContentSelected = Boolean(
    inventory &&
      hasSelectableContent &&
      inventory.projects
        .filter(
          (project) => project.source_available && !project.is_sidecar_only,
        )
        .every((project) => projects.has(project.project_id)) &&
      exportableConversations.every((conversation) =>
        conversations.has(conversation.task_id),
      ) &&
      inventory.skills.every((skill) => skills.has(skill.content_id)) &&
      inventory.plugins.every((plugin) => plugins.has(plugin.content_id)) &&
      inventory.generated_images.every((image) => images.has(image.content_id)),
  );
  const canCreate = Boolean(
    inventory && hasContent && !busy && !dependencies.invalid.length && !dependencies.cycle && dependencies.missing.length === 0 &&
    !inventory.conversations.some((item) =>
      isUnsupportedConversation(item, inventory.unsupported_conversation_paths) && conversations.has(item.task_id)),
  );
  const dependencyBlockReason = dependencies.invalid.length
    ? t("部分对话的历史引用不一致，请取消选择受阻对话后继续。")
    : dependencies.cycle
    ? t("对话依赖形成循环，暂时无法导出。")
    : dependencies.missing.length > 0
      ? t("还缺 {count} 条原对话，请先查看依赖提示。", {
          count: dependencies.missing.length,
          plural: dependencies.missing.length === 1 ? "" : "s",
        })
      : null;

  function toggle(
    setter: (value: Set<string>) => void,
    current: Set<string>,
    value: string,
  ) {
    const next = new Set(current);
    if (next.has(value)) next.delete(value);
    else next.add(value);
    setter(next);
  }

  function selectRecommended(items: ConversationEntry[]) {
    const next = new Set(conversations);
    for (const item of items) next.delete(item.task_id);
    for (const item of items) {
      if (!isSubagent(item) && !isUnsupportedConversation(item, inventory?.unsupported_conversation_paths)) next.add(item.task_id);
    }
    setConversations(next);
  }

  function toggleProject(projectId: string, items: ConversationEntry[]) {
    const nextProjects = new Set(projects);
    const nextConversations = new Set(conversations);
    if (nextProjects.has(projectId)) {
      nextProjects.delete(projectId);
      for (const item of items) nextConversations.delete(item.task_id);
    } else {
      nextProjects.add(projectId);
      for (const item of items) {
        if (!isUnsupportedConversation(item, inventory?.unsupported_conversation_paths)) nextConversations.add(item.task_id);
      }
      setExpanded((current) => new Set(current).add(projectId));
    }
    setProjects(nextProjects);
    setConversations(nextConversations);
  }

  function toggleAllContent() {
    if (!inventory) return;

    if (allContentSelected) {
      setProjects(new Set());
      setConversations(new Set());
      setSkills(new Set());
      setPlugins(new Set());
      setImages(new Set());
      return;
    }

    setProjects(
      new Set(
        inventory.projects
          .filter(
            (project) => project.source_available && !project.is_sidecar_only,
          )
          .map((project) => project.project_id),
      ),
    );
    setConversations(
      new Set(
        exportableConversations.map((conversation) => conversation.task_id),
      ),
    );
    setSkills(new Set(inventory.skills.map((skill) => skill.content_id)));
    setPlugins(new Set(inventory.plugins.map((plugin) => plugin.content_id)));
    setImages(
      new Set(inventory.generated_images.map((image) => image.content_id)),
    );
  }

  function skipFailedHistory() {
    if (!failedChat || !inventory) return;
    // Other selected forks may depend on this chat. The existing preflight
    // lists them and requires a separate user decision before export.
    const next = new Set(conversations);
    next.delete(failedChat);
    setConversations(next);
    setStep("selection");
    setFailedChat(null);
    setHistoryIssue(false);
    setError(null);
    setSupportId(null);
  }

  function handleProgressUpdate(update: MigrationProgress) {
    setExportProgress(update);
    if (update.recent_items.length > 0) {
      const additions: MigratedFileEntry[] = [...update.recent_items]
        .reverse()
        .map((path) => ({
          id: nextEntryId.current++,
          phase: update.phase,
          path,
        }));
      setMigratedFiles((current) => [...additions, ...current].slice(0, 200));
    }
  }

  async function handleLoadBasePackage() {
    if (!inventory || busy) return;
    setError(null);
    setSupportId(null);
    setExportProgress(null);
    setMigratedFiles([]);
    setBaseLoadState("picking");
    onOperationStart();
    try {
      const loaded = await loadExistingPackageForUpdate((update) => {
        setBaseLoadState("running");
        handleProgressUpdate(update);
      });
      if (!loaded) return;
      setBasePackage(loaded);
      const exportableSet = new Set(
        exportableConversations.map((c) => c.task_id),
      );
      setProjects(new Set(loaded.matched_project_ids));
      setConversations(
        new Set(
          loaded.matched_conversation_ids.filter((id) => exportableSet.has(id)),
        ),
      );
      setSkills(new Set(loaded.matched_skill_ids));
      setPlugins(new Set(loaded.matched_plugin_ids));
      setImages(new Set(loaded.matched_generated_image_ids));
      setIncludeMcpConfig(loaded.include_mcp_config);
      setIncludeBrainLogs(loaded.include_brain_logs);

      const changedIds = new Set([
        ...loaded.new_conversation_ids,
        ...loaded.updated_conversation_ids,
      ]);
      const nextExpanded = new Set(expanded);
      const workspaceIds = new Set(
        inventory.projects
          .filter((p) => !p.is_sidecar_only)
          .map((p) => p.project_id),
      );
      for (const conv of inventory.conversations) {
        if (!changedIds.has(conv.task_id)) continue;
        if (conv.project_id && workspaceIds.has(conv.project_id)) {
          nextExpanded.add(conv.project_id);
        } else {
          nextExpanded.add("unassociated");
        }
      }
      setExpanded(nextExpanded);
    } catch (caught) {
      setSupportId(supportIdFromError(caught));
      setError(errorMessage(caught));
    } finally {
      setBaseLoadState(null);
      setExportProgress(null);
      onOperationEnd();
    }
  }

  function selectAllNewConversations() {
    if (!inventory || unselectedNewConvIds.length === 0) return;
    const next = new Set(conversations);
    for (const id of unselectedNewConvIds) next.add(id);
    setConversations(next);
  }

  async function handleCreate(updateInPlace = false) {
    if (!inventory || !canCreate) return;
    setError(null);
    setSupportId(null);
    setHistoryIssue(false);
    setFailedChat(null);
    setExportProgress(null);
    setMigratedFiles([]);
    const inPlace = Boolean(basePackage && updateInPlace);
    setExportMode(basePackage ? "overlay" : "export");
    setExportState(inPlace ? "running" : "choosing");
    onOperationStart();
    try {
      const created = await createPackage(
        {
          project_ids: [...projects],
          conversation_ids: [...conversations],
          skill_ids: [...skills],
          plugin_ids: [...plugins],
          generated_image_ids: [...images],
          include_mcp_config: includeMcpConfig,
          include_brain_logs: includeBrainLogs,
          ...(basePackage
            ? {
                base_selection_id: basePackage.base_selection_id,
                update_in_place: inPlace,
              }
            : {}),
        },
        (update) => {
          setExportState("running");
          handleProgressUpdate(update);
        },
      );
      if (created) {
        setReport(created);
        setBasePackage(null);
      }
    } catch (caught) {
      setSupportId(supportIdFromError(caught));
      const message = errorMessage(caught);
      const reason = failureReason(caught);
      if (["history_conflict", "history_chain_invalid", "history_cycle", "history_missing", "conversation_unreadable"].includes(reason)) {
        setHistoryIssue(true);
        if (typeof caught === "object" && caught && "affected_chat_id" in caught) {
          const id = caught.affected_chat_id;
          if (typeof id === "string" && conversations.has(id)) setFailedChat(id);
        }
        setError(t("部分对话的历史无法核对。请保留原文件，可先取消选择受影响的对话。") + "\n" + message);
        return;
      }
      if (
        typeof caught === "object" &&
        caught !== null &&
        "code" in caught &&
        caught.code === "disk_space_insufficient"
      ) {
        setError(t(
          "导出空间不足。请检查下方的实际暂存位置和保存位置。勾选项目会带走项目文件，减少对话数量不一定能缩小包；可改存到空间充足、且不在所选项目内的文件夹。\n{message}",
          { message },
        ));
      } else if (reason === "source_changing" || message.includes("source file kept changing while being copied")) {
        setError(
          t(
            "有文件在打包过程中仍被修改。请稍等几秒后重试；如果反复出现，请先完全退出 Antigravity。\n{message}",
            { message },
          ),
        );
      } else if (message.includes("private staging cannot be inside")) {
        setError(
          t(
            "临时目录与所选目录重叠。请根据下方路径，缩小所选项目范围或更换迁移包保存文件夹；不要选择整个用户目录或磁盘。\n{message}",
            { message },
          ),
        );
      } else if (
        message.includes(
          "symbolic links are not allowed in selected Codex bundles",
        )
      ) {
        setError(
          t(
            "所选 Skill 或插件包含符号链接。请取消选择对应的 Skill 或插件后重试；不要删除链接指向的原文件。\n{message}",
            { message },
          ),
        );
      } else {
        setError(message);
      }
    } finally {
      setExportState(null);
      setExportProgress(null);
      onOperationEnd();
    }
  }

  useEffect(() => {
    if (!error && !supportId) headingRef.current?.focus();
  }, [step, busy, report, error, supportId]);
  const query = search.trim().toLocaleLowerCase();
  const filteredGroups = projectGroups.filter(
    (project) =>
      !query ||
      project.name.toLocaleLowerCase().includes(query) ||
      project.source_path.toLocaleLowerCase().includes(query) ||
      project.conversations.some((chat) =>
        chat.title.toLocaleLowerCase().includes(query),
      ),
  );
  async function reveal() {
    if (!report) return;
    setError(null);
    try {
      await openPath(report.reveal_id);
    } catch (caught) {
      setError(errorMessage(caught));
    }
  }
  const summary = t(
    "{projects} 个项目 · {conversations} 个对话 · {skills} 个 Skills",
    {
      projects: projects.size,
      conversations: conversations.size,
      skills: skills.size,
    },
  );
  if (baseLoadState === "running")
    return (
      <MigrationProgressView
        mode="load_base"
        headingRef={headingRef}
        progress={exportProgress}
        migratedFiles={migratedFiles}
      />
    );
  if (exportState)
    return (
      <MigrationProgressView
        mode={exportMode}
        headingRef={headingRef}
        progress={exportProgress}
        migratedFiles={migratedFiles}
        summary={summary}
        choosing={exportState === "choosing"}
      />
    );
  if (report)
    return (
      <div className="page">
        <StepBar
          label={t("导出 · 3 / 3")}
          onBack={() => {
            setReport(null);
            setError(null);
            setSupportId(null);
            setStep("review");
          }}
        />
        <header className="page-header">
          <CheckCircle2 className="result-symbol" aria-hidden="true" />
          <h1 ref={headingRef} tabIndex={-1}>
            {t(report.parent_package_id ? "迁移包已叠加更新" : "迁移包已创建")}
          </h1>
          <p className="page-description">
            {t(
              report.parent_package_id
                ? "已将最新改动合并进单个迁移包，带走这一份文件即可。"
                : "把这个文件带到新电脑，再用 ReHome 导入。",
            )}
          </p>
        </header>
        <div className="package-file">
          <FileArchive aria-hidden="true" />
          <div>
            <strong>{report.package_path.split(/[\\/]/).pop()}</strong>
            <small>
              {formatBytes(report.bytes_written)} ·{" "}
              {t("{count} 个项目", { count: report.counts.projects })} ·{" "}
              {t("{count} 个对话", { count: report.counts.conversations })}
            </small>
          </div>
        </div>
        {report.parent_package_id && (
          <p className="overlay-stats-note" role="status">
            <Layers aria-hidden="true" />
            {t(
              "直接复用 {reused} 个未变更文件 · 新打包/更新 {updated} 个文件",
              {
                reused: report.reused_files ?? 0,
                updated: report.updated_files ?? 0,
              },
            )}
          </p>
        )}
        <p className="privacy-note">
          {t("请保留迁移包，直到新电脑的旧对话确认能用。")}
        </p>
        <details className="technical-details">
          <summary>{t("查看保存位置与校验")}</summary>
          <code>{report.package_path}</code>
          <code>SHA-256: {report.archive_hash}</code>
        </details>
        {error && (
          <p className="inline-state status-error" role="alert">
            {error}
          </p>
        )}
        <footer className="action-footer">
          <button className="secondary-button" onClick={onHome}>
            {t("回首页")}
          </button>
          <button className="command-button" onClick={() => void reveal()}>
            <FolderOpen aria-hidden="true" />
            {t("在文件夹中显示")}
          </button>
        </footer>
      </div>
    );
  return (
    <div className="page send-page">
      <StepBar
        label={t(step === "selection" ? "导出 · 1 / 3" : "导出 · 2 / 3")}
        onBack={() => (step === "review" ? setStep("selection") : onHome())}
      />
      <header className="page-header">
        <h1 ref={headingRef} tabIndex={-1}>
          {t(step === "selection" ? "带走哪些内容？" : "确认要带走的内容")}
        </h1>
        <p className="page-description">
          {t(
            step === "selection"
              ? "选好项目和对话，其他内容按需带走。"
              : "确认后，选择迁移包的保存位置。",
          )}
        </p>
      </header>
      {unsupportedCount > 0 && (
        <p className="inline-state status-warning" role="status">
          {t(
            "有 {count} 个压缩会话文件无法读取，暂不能导出。其他内容可正常迁移，请保留源文件。",
            { count: unsupportedCount, plural: unsupportedCount === 1 ? "" : "s" },
          )}
        </p>
      )}
      {step === "selection" ? (
        <>
          {!basePackage ? (
            <section className="overlay-banner" aria-label={t("叠加更新已有迁移包")}>
              <div className="overlay-banner-copy">
                <RefreshCw aria-hidden="true" />
                <span>
                  <strong>{t("已有刚导出的迁移包？可直接叠加同步最新改动")}</strong>
                  <small>
                    {t(
                      "选择已有 .rehome 包，自动恢复上次勾选并标出新增或有新消息的对话，未变文件直接复用无需重复导出。",
                    )}
                  </small>
                </span>
              </div>
              <button
                type="button"
                className="secondary-button"
                disabled={!inventory || busy}
                onClick={() => void handleLoadBasePackage()}
              >
                {baseLoadState === "picking" ? (
                  <LoaderCircle className="spin" aria-hidden="true" />
                ) : (
                  <Layers aria-hidden="true" />
                )}
                {t(baseLoadState === "picking" ? "正在读取已有迁移包…" : "叠加更新已有迁移包")}
              </button>
            </section>
          ) : (
            <section
              className="overlay-banner overlay-banner-active"
              aria-label={t("叠加更新模式")}
            >
              <div className="overlay-banner-top">
                <span className="overlay-banner-title">
                  <Layers aria-hidden="true" />
                  {t("叠加更新模式")} ·{" "}
                  <code>{basePackage.package_path.split(/[\\/]/).pop()}</code>
                </span>
                <button
                  type="button"
                  className="icon-text-button"
                  onClick={() => setBasePackage(null)}
                >
                  {t("退出叠加模式")}
                </button>
              </div>
              <div className="overlay-banner-chips">
                <span className="overlay-chip">
                  {t("上次导出：{projects} 个项目 · {conversations} 个对话", {
                    projects: basePackage.previous_counts.projects,
                    conversations: basePackage.previous_counts.conversations,
                  })}
                </span>
                {basePackage.new_conversation_ids.length > 0 && (
                  <span className="overlay-chip overlay-chip-new">
                    {t("检测到 {count} 条新增对话", {
                      count: basePackage.new_conversation_ids.length,
                    })}
                  </span>
                )}
                {basePackage.updated_conversation_ids.length > 0 && (
                  <span className="overlay-chip overlay-chip-updated">
                    {t("{count} 条对话有新消息", {
                      count: basePackage.updated_conversation_ids.length,
                    })}
                  </span>
                )}
                {basePackage.new_conversation_ids.length === 0 &&
                  basePackage.updated_conversation_ids.length === 0 && (
                    <span className="overlay-chip">
                      {t("未检测到新增对话，将自动同步最新代码与文件改动")}
                    </span>
                  )}
              </div>
              {(unselectedNewConvIds.length > 0 ||
                basePackage.missing_projects_count +
                  basePackage.missing_conversations_count >
                  0) && (
                <div className="overlay-banner-actions">
                  {unselectedNewConvIds.length > 0 && (
                    <button
                      type="button"
                      className="secondary-button"
                      onClick={selectAllNewConversations}
                    >
                      {t("一键勾选新增对话 (+{count})", {
                        count: unselectedNewConvIds.length,
                      })}
                    </button>
                  )}
                  {basePackage.missing_projects_count +
                    basePackage.missing_conversations_count >
                    0 && (
                    <small className="muted">
                      {t(
                        "原包中有 {count} 个项目/对话在本机已不存在，本次不会包含",
                        {
                          count:
                            basePackage.missing_projects_count +
                            basePackage.missing_conversations_count,
                        },
                      )}
                    </small>
                  )}
                </div>
              )}
            </section>
          )}
          <div className="selection-toolbar">
            <label className="search-field">
              <input
                type="search"
                aria-label={t("搜索项目或对话")}
                placeholder={t("搜索项目或对话")}
                value={search}
                onChange={(event) => setSearch(event.target.value)}
              />
            </label>
            <label className="global-select-toggle">
              <SelectionCheckbox
                checked={allContentSelected}
                mixed={hasContent && !allContentSelected}
                onChange={toggleAllContent}
                disabled={!hasSelectableContent}
                aria-label={t("全选迁移内容")}
              />
              <span>{t("全选迁移内容")}</span>
            </label>
          </div>
          <section
            className="workflow-section"
            aria-labelledby="send-projects-title"
          >
            <h2 id="send-projects-title" className="list-heading">
              {t("选择项目与对话")}
            </h2>
            <div className="project-list">
              {filteredGroups.map((project) => (
                <ProjectChoice
                  unsupportedPaths={inventory?.unsupported_conversation_paths}
                  key={project.project_id}
                  name={project.name}
                  path={formatDisplayPath(project.source_path)}
                  fileCount={project.file_count}
                  sourceAvailable={project.source_available}
                  conversations={project.conversations}
                  projectSelected={projects.has(project.project_id)}
                  expanded={expanded.has(project.project_id) || Boolean(query)}
                  selectedConversations={conversations}
                  newConvIds={basePackage ? baseNewConvIds : undefined}
                  updatedConvIds={basePackage ? baseUpdatedConvIds : undefined}
                  matchedConvIds={basePackage ? baseMatchedConvIds : undefined}
                  onToggleProject={() =>
                    toggleProject(project.project_id, project.conversations)
                  }
                  onToggleExpanded={() =>
                    toggle(setExpanded, expanded, project.project_id)
                  }
                  onToggleConversation={(id) => {
                    if (exportableConversations.some((item) => item.task_id === id))
                      toggle(setConversations, conversations, id);
                  }}
                  onSelectRecommended={() =>
                    selectRecommended(project.conversations)
                  }
                />
              ))}
              {!filteredGroups.length && (
                <p className="empty-state">
                  {t(
                    query
                      ? "没有匹配的项目或对话"
                      : "未检测到 Antigravity 已登记的本机项目",
                  )}
                </p>
              )}
              {unassociatedConversations.some(
                (chat) =>
                  !query || chat.title.toLocaleLowerCase().includes(query),
              ) && (
                <ProjectChoice
                  unsupportedPaths={inventory?.unsupported_conversation_paths}
                  name={t("未归属项目的对话")}
                  path={t("只迁移对话，不包含项目文件")}
                  fileCount={null}
                  conversations={unassociatedConversations.filter(
                    (chat) =>
                      !query || chat.title.toLocaleLowerCase().includes(query),
                  )}
                  projectSelected={false}
                  expanded={expanded.has("unassociated") || Boolean(query)}
                  selectedConversations={conversations}
                  newConvIds={basePackage ? baseNewConvIds : undefined}
                  updatedConvIds={basePackage ? baseUpdatedConvIds : undefined}
                  matchedConvIds={basePackage ? baseMatchedConvIds : undefined}
                  onToggleExpanded={() =>
                    toggle(setExpanded, expanded, "unassociated")
                  }
                  onToggleConversation={(id) =>
                    toggle(setConversations, conversations, id)
                  }
                  onSelectRecommended={() =>
                    selectRecommended(unassociatedConversations)
                  }
                />
              )}
            </div>
          </section>
          <div className="optional-content-list">
            <OptionalContentGroup
              id="skills"
              title="Skills"
              description={t("迁移你希望在新电脑继续使用的能力")}
              icon={<Sparkles aria-hidden="true" />}
              items={inventory?.skills ?? []}
              selected={skills}
              expanded={expanded.has("skills")}
              onToggleExpanded={() => toggle(setExpanded, expanded, "skills")}
              onChange={setSkills}
            />
            <details className="more-content">
              <summary>
                {t("更多内容")} · Plugins / {t("生成图片")}
              </summary>
              <OptionalContentGroup
                id="plugins"
                title="Plugins"
                description={t("通常可以在新电脑重装，也可以选择带走")}
                icon={<Puzzle aria-hidden="true" />}
                items={inventory?.plugins ?? []}
                selected={plugins}
                expanded={expanded.has("plugins")}
                onToggleExpanded={() =>
                  toggle(setExpanded, expanded, "plugins")
                }
                onChange={setPlugins}
              />
              <OptionalContentGroup
                id="images"
                title={t("生成图片")}
                description={t("只在需要保留历史生成物时选择")}
                icon={<Image aria-hidden="true" />}
                items={inventory?.generated_images ?? []}
                selected={images}
                expanded={expanded.has("images")}
                onToggleExpanded={() => toggle(setExpanded, expanded, "images")}
                onChange={setImages}
              />
              {inventory?.mcp_config_path && (
                <label className="confirmation-row">
                  <input
                    type="checkbox"
                    checked={includeMcpConfig}
                    onChange={(event) => setIncludeMcpConfig(event.target.checked)}
                  />
                  <span>
                    <strong>{t("包含 MCP 配置 (mcp_config.json)")}</strong>
                    <small>{t("导出 ~/.gemini/config/mcp_config.json（不含密钥）")}</small>
                  </span>
                </label>
              )}
              <label className="confirmation-row">
                <input
                  type="checkbox"
                  checked={includeBrainLogs}
                  onChange={(event) => setIncludeBrainLogs(event.target.checked)}
                />
                <span>
                  <strong>{t("包含对话运行日志 (.system_generated/logs)")}</strong>
                  <small>{t("默认仅带走文档产物与 scratch，勾选后会包含完整 transcript 日志（体积较大）")}</small>
                </span>
              </label>
            </details>
          </div>
          {inventory && inventory.warnings.length > 0 && (
            <details className="technical-details">
              <summary>{t("查看检测提示")}</summary>
              {inventory.warnings.map((warning) => (
                <p key={warning}>{warning}</p>
              ))}
            </details>
          )}
        </>
      ) : (
        <section className="export-review">
          {basePackage && (
            <>
              <div className="summary-row">
                <strong>{t("叠加目标迁移包")}</strong>
                <code>{basePackage.package_path}</code>
              </div>
              <p className="privacy-note">
                <Layers aria-hidden="true" />
                {t(
                  "未变更文件将直接复用原包数据，仅重新打包新增或改动内容；全程先验证临时包再原子替换，失败不损原包。",
                )}
              </p>
            </>
          )}
          {projectGroups
            .filter(
              (project) =>
                projects.has(project.project_id) ||
                project.conversations.some((chat) =>
                  conversations.has(chat.task_id),
                ),
            )
            .map((project) => (
              <div className="summary-row" key={project.project_id}>
                <strong>{project.name}</strong>
                <span>
                  {t("{count} 个对话", {
                    count: project.conversations.filter((chat) =>
                      conversations.has(chat.task_id),
                    ).length,
                  })}{" "}
                  ·{" "}
                  {t(
                    projects.has(project.project_id)
                      ? "包含项目文件"
                      : "仅对话",
                  )}
                </span>
              </div>
            ))}
          {unassociatedConversations.some((chat) =>
            conversations.has(chat.task_id),
          ) && (
            <div className="summary-row">
              <strong>{t("未归属项目的对话")}</strong>
              <span>
                {t("{count} 个对话", {
                  count: unassociatedConversations.filter((chat) =>
                    conversations.has(chat.task_id),
                  ).length,
                })}
              </span>
            </div>
          )}
          <div className="summary-row">
            <strong>Skills / Plugins / {t("生成图片")}</strong>
            <span>
              {skills.size} / {plugins.size} / {images.size}
            </span>
          </div>
          <p className="privacy-note">{t("登录信息和敏感文件不会打包。")}</p>
          <p className="muted">{t("体积将在创建时确定。")}</p>
            <p className="muted">{t(
              "勾选项目会包含项目文件。导出需要暂存副本和迁移包的空间；通常暂存在保存位置，若保存到所选内容内或磁盘不支持私有权限，则使用本机缓存目录。",
            )}</p>
          <details className="technical-details">
            <summary>{t("如何分批迁移？")}</summary>
            <p>{t("每次只选一部分对话，分别保存成不同的迁移包。同一项目分批迁移时，每批都保留项目勾选，并在新电脑导入到同一个项目保存位置。未变化的项目文件会跳过；有变化的文件仍需确认冲突。")}</p>
          </details>
          <details className="technical-details">
            <summary>{t("查看排除内容")}</summary>
            <p>
              {t(
                "登录凭据、OAuth Token、密钥、.env、Git 历史、依赖目录和运行中的进程不会迁移。新电脑仍需安装环境并重新登录 Antigravity。",
              )}
            </p>
          </details>
        </section>
      )}
      {(dependencyBlockReason || dependencies.linkedHistory.length > 0) && (
        <section id="export-source-dependencies" className="inline-state lineage-notice" aria-label={t("需要一起迁移的原对话")} role="status">
          <strong>{t("需要一起迁移的原对话")}</strong>
          {dependencies.missing.length > 0 && (
            <p>{t("所选分叉对话引用了原对话的历史。请确认下面的内容可以一起带走；未勾选前不会打包。")}</p>
          )}
          <ul>
            {dependencies.invalid.map(({ id, title }) => (
              <li key={id}>{title} · {t("历史引用不一致")} ({id})</li>
            ))}
            {dependencies.linkedHistory.map(({ id, title }) => (
              <li key={id}>
                {title} · <span>{t("找到同一会话的历史片段，创建迁移包时会校验并一起保存。")}</span>
              </li>
            ))}
            {dependencies.missing.map(({ id, item, hasMatchingRollout }) => (
              <li key={id}>
                {item?.title ?? id}
                {!item && ` · ${t(hasMatchingRollout
                  ? "找到文件名匹配的历史片段，暂无法随对话导出。请保留原文件。"
                  : "源记录未找到，请保留旧电脑数据")}`}
              </li>
            ))}
          </ul>
          {dependencies.cycle && (
            <>
              <p>{t("对话依赖形成循环，请保留源文件并联系支持。")}</p>
              <p className="lineage-cycle-ids">
                {t("首组循环的会话 ID")} <code>{dependencies.cycle.join(" → ")}</code>
              </p>
            </>
          )}
          {dependencies.missing.some(({ item }) => item && !isUnsupportedConversation(item, inventory?.unsupported_conversation_paths)) && (
            <button className="secondary-button" onClick={() => {
              const next = new Set(conversations);
              for (const { item } of dependencies.missing) {
                if (item && !isUnsupportedConversation(item, inventory?.unsupported_conversation_paths)) next.add(item.task_id);
              }
              setConversations(next);
            }}>{t("勾选这些原对话")}</button>
          )}
          {dependencies.blockedSelections.length > 0 && (
            <button className="secondary-button" onClick={() => {
              const next = new Set(conversations);
              for (const id of dependencies.blockedSelections) next.delete(id);
              setConversations(next);
            }}>
              {t("取消选择 {count} 条受阻对话", { count: dependencies.blockedSelections.length })}
            </button>
          )}
        </section>
      )}
      {error && (
        <p className="inline-state status-error" role="alert">
          {error}
        </p>
      )}
      {failedChat && conversations.has(failedChat) && (
        <button className="secondary-button" onClick={skipFailedHistory}>
          {t("取消选择「{title}」", { title: inventory?.conversations.find((c) => c.task_id === failedChat)?.title || failedChat })}
        </button>
      )}
      {historyIssue && step === "review" && (
        <button className="secondary-button" onClick={() => setStep("selection")}>
          {t("返回检查对话")}
        </button>
      )}
      {supportId && (
        <SupportPanel deferHelp={historyIssue}
          key={supportId}
          source={{ kind: "incident", support_id: supportId }}
        />
      )}
      <footer className="action-footer">
        <div>
          <strong>{summary}</strong>
          <small>
            {t("Plugins {plugins} · 生成图片 {images}", {
              plugins: plugins.size,
              images: images.size,
            })}
          </small>
          {dependencyBlockReason && (
            <p id="export-blocked-reason" className="export-blocked-reason" role="status">
              {dependencyBlockReason}{" "}
              <a href="#export-source-dependencies">{t("查看原因")}</a>
            </p>
          )}
        </div>
        {step === "selection" ? (
          <button
            className="command-button"
            disabled={!canCreate}
            aria-describedby={dependencyBlockReason ? "export-blocked-reason" : undefined}
            onClick={() => setStep("review")}
          >
            {t("继续")}
          </button>
        ) : (
          <div className="footer-buttons">
            <button
              className="secondary-button"
              onClick={() => setStep("selection")}
            >
              {t("修改选择")}
            </button>
            {basePackage ? (
              <>
                <button
                  className="secondary-button"
                  disabled={!canCreate}
                  aria-describedby={
                    dependencyBlockReason ? "export-blocked-reason" : undefined
                  }
                  onClick={() => void handleCreate(false)}
                >
                  {t("另存为新迁移包")}
                </button>
                <button
                  className="command-button"
                  disabled={!canCreate}
                  aria-describedby={
                    dependencyBlockReason ? "export-blocked-reason" : undefined
                  }
                  onClick={() => void handleCreate(true)}
                >
                  <RefreshCw aria-hidden="true" />
                  {t("直接叠加更新原迁移包")}
                </button>
              </>
            ) : (
              <button
                className="command-button"
                disabled={!canCreate}
                aria-describedby={
                  dependencyBlockReason ? "export-blocked-reason" : undefined
                }
                onClick={() => void handleCreate(false)}
              >
                <PackagePlus aria-hidden="true" />
                {t("选择保存位置并创建")}
              </button>
            )}
          </div>
        )}
      </footer>
    </div>
  );
}

interface ProjectChoiceProps {
  unsupportedPaths?: string[];
  name: string;
  path: string;
  fileCount: number | null;
  sourceAvailable?: boolean;
  conversations: ConversationEntry[];
  projectSelected: boolean;
  expanded: boolean;
  selectedConversations: Set<string>;
  newConvIds?: Set<string>;
  updatedConvIds?: Set<string>;
  matchedConvIds?: Set<string>;
  onToggleProject?: () => void;
  onToggleExpanded: () => void;
  onToggleConversation: (id: string) => void;
  onSelectRecommended: () => void;
}

function ProjectChoice({
  unsupportedPaths,
  name,
  path,
  fileCount,
  sourceAvailable = true,
  conversations,
  projectSelected,
  expanded,
  selectedConversations,
  newConvIds,
  updatedConvIds,
  matchedConvIds,
  onToggleProject,
  onToggleExpanded,
  onToggleConversation,
  onSelectRecommended,
}: ProjectChoiceProps) {
  const { locale, t } = useI18n();
  const exportable = conversations.filter((item) => !isUnsupportedConversation(item, unsupportedPaths));
  const subagents = exportable.filter(
    (conversation) => isSubagent(conversation),
  ).length;
  const mainConversations = exportable.length - subagents;
  return (
    <div
      className={`project-choice${sourceAvailable ? "" : " project-choice-missing"}`}
    >
      <div className="project-choice-header">
        {onToggleProject ? (
          <label className="project-file-toggle">
            <SelectionCheckbox
              mixed={
                (projectSelected ||
                  conversations.some((item) =>
                    selectedConversations.has(item.task_id),
                  )) &&
                (!projectSelected ||
                  !exportable.every((item) =>
                    selectedConversations.has(item.task_id),
                  ))
              }
              checked={projectSelected}
              onChange={onToggleProject}
              disabled={!sourceAvailable}
              aria-label={t("选择项目 {name}", { name })}
            />
            <span className="project-copy">
              <strong>{name}</strong>
              <code>{path}</code>
              {!sourceAvailable && (
                <small>{t("项目文件夹已不存在，仅可迁移下面的对话")}</small>
              )}
            </span>
          </label>
        ) : (
          <span className="project-copy project-copy-unassociated">
            <strong>{name}</strong>
            <small>{path}</small>
          </span>
        )}
        <button
          className="project-expand"
          type="button"
          aria-expanded={expanded}
          aria-label={t(expanded ? "收起项目 {name}" : "展开项目 {name}", {
            name,
          })}
          onClick={onToggleExpanded}
        >
          <span>
            {t("{count} 个对话", { count: conversations.length })}
            {fileCount !== null &&
              (sourceAvailable
                ? ` · ${fileCount ? t("{count} 个文件", { count: fileCount }) : t("项目文件将在打包时统计")}`
                : ` · ${t("项目文件缺失")}`)}
          </span>
          {expanded ? (
            <ChevronDown aria-hidden="true" />
          ) : (
            <ChevronRight aria-hidden="true" />
          )}
        </button>
      </div>
      {expanded && (
        <div
          className="project-conversations"
          aria-label={t("{name} 的对话", { name })}
        >
          {conversations.length > 0 && (
            <div className="conversation-toolbar">
              <span>
                {t(
                  "主对话 {main} · 子 Agent {subagents} · 单独勾对话不含项目文件",
                  { main: mainConversations, subagents },
                )}
              </span>
              {mainConversations > 0 && (
                <button type="button" onClick={onSelectRecommended}>
                  {t("只选主对话")}
                </button>
              )}
            </div>
          )}
          {conversations.map((conversation) => (
            <label className="conversation-choice" key={conversation.task_id}>
              <input
                type="checkbox"
                checked={selectedConversations.has(conversation.task_id)}
                disabled={isUnsupportedConversation(conversation, unsupportedPaths)}
                onChange={() => onToggleConversation(conversation.task_id)}
                aria-label={t("选择对话 {name}", { name: conversation.title })}
              />
              {isSubagent(conversation) ? (
                <Bot aria-hidden="true" />
              ) : (
                <MessageSquareText aria-hidden="true" />
              )}
              <span>
                <strong>{conversation.title === "Codex compressed conversation" ? t("Codex 压缩会话") : conversation.title}</strong>
                <small className="conversation-details">
                  <span
                    className={
                      isSubagent(conversation)
                        ? "conversation-badge badge-subagent"
                        : "conversation-badge badge-main"
                    }
                  >
                    {isUnsupportedConversation(conversation, unsupportedPaths) ? t("文件无法读取 · 暂不能导出") : conversation.classification?.fork_only ? t("分叉对话") : conversation.classification
                      ? `${t("子 Agent")}${conversation.classification.depth ? ` · L${conversation.classification.depth}` : ""}`
                      : t("主对话")}
                  </span>
                  {newConvIds?.has(conversation.task_id) && (
                    <span className="conversation-badge badge-new">
                      {t("新对话")}
                    </span>
                  )}
                  {updatedConvIds?.has(conversation.task_id) && (
                    <span className="conversation-badge badge-updated">
                      {t("有新消息")}
                    </span>
                  )}
                  {matchedConvIds?.has(conversation.task_id) &&
                    !updatedConvIds?.has(conversation.task_id) && (
                      <span className="conversation-badge badge-base">
                        {t("已在原包")}
                      </span>
                    )}
                  {!isUnsupportedConversation(conversation, unsupportedPaths) && <span>
                    {t(
                      isSubagent(conversation)
                        ? "辅助记录，通常可不迁移"
                        : "建议迁移",
                    )}
                  </span>}
                  <time>{formatDate(conversation.updated_at, locale)}</time>
                </small>
              </span>
            </label>
          ))}
          {!conversations.length && (
            <p className="project-empty">{t("这个项目下暂无可迁移对话")}</p>
          )}
        </div>
      )}
    </div>
  );
}

interface OptionalContentGroupProps {
  id: string;
  title: string;
  description: string;
  icon: ReactNode;
  items: OptionalContentEntry[];
  selected: Set<string>;
  expanded: boolean;
  onToggleExpanded: () => void;
  onChange: (value: Set<string>) => void;
}

function OptionalContentGroup({
  id,
  title,
  description,
  icon,
  items,
  selected,
  expanded,
  onToggleExpanded,
  onChange,
}: OptionalContentGroupProps) {
  const { t } = useI18n();
  const allSelected =
    items.length > 0 && items.every((item) => selected.has(item.content_id));
  function toggleItem(contentId: string) {
    const next = new Set(selected);
    if (next.has(contentId)) next.delete(contentId);
    else next.add(contentId);
    onChange(next);
  }
  function toggleAll() {
    onChange(
      allSelected ? new Set() : new Set(items.map((item) => item.content_id)),
    );
  }

  return (
    <div className="optional-content-group">
      <div className="optional-content-header">
        <label className="optional-all-toggle">
          <SelectionCheckbox
            mixed={selected.size > 0 && !allSelected}
            checked={allSelected}
            onChange={toggleAll}
            disabled={!items.length}
            aria-label={t("全选 {name}", { name: title })}
          />
          {icon}
          <span>
            <strong>{title}</strong>
            <small>{description}</small>
          </span>
        </label>
        <button
          type="button"
          className="project-expand"
          aria-expanded={expanded}
          aria-controls={`optional-${id}`}
          onClick={onToggleExpanded}
        >
          <span>
            {t("已选 {selected} / {total}", {
              selected: selected.size,
              total: items.length,
            })}
          </span>
          {expanded ? (
            <ChevronDown aria-hidden="true" />
          ) : (
            <ChevronRight aria-hidden="true" />
          )}
        </button>
      </div>
      {expanded && (
        <div className="optional-items" id={`optional-${id}`}>
          {items.map((item) => (
            <div
              className={`optional-item${item.thumbnail_data_url ? " optional-item-image" : ""}`}
              key={item.content_id}
            >
              <input
                type="checkbox"
                checked={selected.has(item.content_id)}
                onChange={() => toggleItem(item.content_id)}
                aria-label={t("选择 {name}", { name: item.name })}
              />
              {item.thumbnail_data_url && (
                <img
                  className="image-thumbnail"
                  src={item.thumbnail_data_url}
                  alt=""
                />
              )}
              <span>
                <strong>{item.name}</strong>
                <small>{item.relative_path}</small>
              </span>
              <small className="item-size">
                {formatBytes(item.size_bytes)}
              </small>
              {item.reveal_id && (
                <button
                  className="icon-button image-reveal-button"
                  type="button"
                  title={t("在文件夹中显示")}
                  aria-label={t("在文件夹中显示 {name}", { name: item.name })}
                  onClick={() => void openPath(item.reveal_id!)}
                >
                  <FolderOpen aria-hidden="true" />
                </button>
              )}
            </div>
          ))}
          {!items.length && (
            <p className="project-empty">{t("没有检测到这类内容")}</p>
          )}
        </div>
      )}
    </div>
  );
}

function formatDisplayPath(value: string): string {
  return value.startsWith("\\\\?\\") ? value.slice(4) : value;
}

function formatDate(value: string, locale: "zh-CN" | "en"): string {
  if (!value) return locale === "en" ? "Time unknown" : "时间未知";
  const date = new Date(value);
  return Number.isNaN(date.getTime())
    ? value
    : date.toLocaleString(locale, { hour12: false });
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}
