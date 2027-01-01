import { useEffect, useState, type RefObject } from "react";
import { Check, Clock, FileText, HardDrive, Layers, LoaderCircle } from "lucide-react";

import { useI18n } from "../lib/i18n";
import type { MigrationProgress, ProgressPhase } from "../lib/types";

export interface MigratedFileEntry {
  id: number;
  phase: ProgressPhase;
  path: string;
}

export type ProgressViewMode = "export" | "overlay" | "load_base" | "import";

interface MigrationProgressViewProps {
  mode: ProgressViewMode;
  headingRef: RefObject<HTMLHeadingElement | null>;
  progress: MigrationProgress | null;
  migratedFiles: MigratedFileEntry[];
  summary?: string;
  choosing?: boolean;
}

const PHASE_LABELS: Record<ProgressPhase, string> = {
  preparing: "正在检查并准备迁移任务",
  scanning: "正在扫描待迁移文件并统计体积",
  staging: "正在整理源文件并计算 SHA-256 校验",
  writing: "正在压缩并写入 .rehome 迁移包",
  backing_up: "正在创建目标文件安全备份",
  restoring: "正在恢复文件到目标位置",
  rewriting: "正在重写跨平台路径与对话索引",
  merging: "正在合并会话摘要数据库与插件配置",
  verifying: "正在校验文件完整性与数据库一致性",
};

const PHASE_BADGES: Record<ProgressPhase, string> = {
  preparing: "准备",
  scanning: "扫描",
  staging: "整理",
  writing: "打包",
  backing_up: "备份",
  restoring: "还原",
  rewriting: "重写",
  merging: "合并",
  verifying: "校验",
};

const EXPORT_STEPS: Array<{ key: string; label: string; phases: ProgressPhase[] }> = [
  { key: "scan", label: "扫描统计", phases: ["preparing", "scanning"] },
  { key: "stage", label: "整理校验", phases: ["staging"] },
  { key: "write", label: "打包写入", phases: ["writing"] },
  { key: "verify", label: "完成核验", phases: ["verifying"] },
];

const OVERLAY_STEPS: Array<{ key: string; label: string; phases: ProgressPhase[] }> = [
  { key: "scan", label: "校验原包", phases: ["preparing", "scanning"] },
  { key: "stage", label: "比对与复用", phases: ["staging"] },
  { key: "write", label: "合并写入", phases: ["writing"] },
  { key: "verify", label: "完成核验", phases: ["verifying"] },
];

const LOAD_BASE_STEPS: Array<{ key: string; label: string; phases: ProgressPhase[] }> = [
  { key: "hash", label: "读取包体", phases: ["scanning"] },
  { key: "verify", label: "校验包内文件", phases: ["verifying"] },
  { key: "diff", label: "比对本机变更", phases: ["preparing"] },
];

const IMPORT_STEPS: Array<{ key: string; label: string; phases: ProgressPhase[] }> = [
  { key: "prepare", label: "校验包体", phases: ["preparing", "scanning"] },
  { key: "backup", label: "安全备份", phases: ["backing_up"] },
  { key: "restore", label: "还原与重写", phases: ["restoring", "rewriting"] },
  { key: "merge", label: "合并与核验", phases: ["merging", "verifying"] },
];

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatClock(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  const secs = totalSec % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return hours > 0 ? `${hours}:${pad(mins)}:${pad(secs)}` : `${pad(mins)}:${pad(secs)}`;
}

function formatEta(
  etaSeconds: number | null,
  percent: number,
  t: (key: string, vars?: Record<string, string | number>) => string,
): string {
  if (percent >= 100) return t("即将完成");
  if (etaSeconds === null || etaSeconds === undefined) return t("正在估算…");
  if (etaSeconds <= 1) return t("不到 1 秒");
  if (etaSeconds < 60) return t("约 {seconds} 秒", { seconds: etaSeconds });
  const mins = Math.floor(etaSeconds / 60);
  const secs = etaSeconds % 60;
  if (mins < 60) {
    return secs > 0
      ? t("约 {minutes} 分 {seconds} 秒", { minutes: mins, seconds: secs })
      : t("约 {minutes} 分钟", { minutes: mins });
  }
  const hours = Math.floor(mins / 60);
  const remMins = mins % 60;
  return remMins > 0
    ? t("约 {hours} 小时 {minutes} 分", { hours, minutes: remMins })
    : t("约 {hours} 小时", { hours });
}

export default function MigrationProgressView({
  mode,
  headingRef,
  progress,
  migratedFiles,
  summary,
  choosing = false,
}: MigrationProgressViewProps) {
  const { t } = useI18n();
  const [startedAt] = useState(() => Date.now());
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (choosing) return;
    const timer = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(timer);
  }, [choosing]);

  const title =
    mode === "export"
      ? t("正在创建迁移包")
      : mode === "overlay"
        ? t("正在叠加更新迁移包")
        : mode === "load_base"
          ? t("正在读取并比对已有迁移包")
          : t("正在恢复你的工作");
  const subtitle = choosing
    ? t(
        mode === "load_base"
          ? "请选择要叠加更新的迁移包。"
          : "请选择迁移包的保存位置。",
      )
    : progress
      ? t(
          mode === "load_base" && progress.phase === "preparing"
            ? "正在比对已有迁移包与本机最新对话变化"
            : PHASE_LABELS[progress.phase],
        )
      : mode === "load_base"
        ? t("正在读取已有迁移包…")
        : mode === "export" || mode === "overlay"
          ? t("正在检查所选内容")
          : t("请保持 ReHome 打开，完成后再重启 Antigravity。");

  const percent = choosing ? 0 : (progress?.percent ?? 0);
  const completedFiles = progress?.completed_files ?? 0;
  const totalFiles = progress?.total_files ?? 0;
  const remainingFiles = progress?.remaining_files ?? 0;
  const completedBytes = progress?.completed_bytes ?? 0;
  const totalBytes = progress?.total_bytes ?? 0;
  const elapsedMs = choosing ? 0 : Math.max(progress?.elapsed_ms ?? 0, now - startedAt);

  const steps =
    mode === "export"
      ? EXPORT_STEPS
      : mode === "overlay"
        ? OVERLAY_STEPS
        : mode === "load_base"
          ? LOAD_BASE_STEPS
          : IMPORT_STEPS;
  const activeStepIndex = progress
    ? Math.max(0, steps.findIndex((s) => s.phases.includes(progress.phase)))
    : 0;

  return (
    <div className="page migration-progress-page" aria-busy="true">
      <header className="migration-progress-header">
        <div className="migration-progress-title-row">
          <LoaderCircle className="processing-icon spin" aria-hidden="true" />
          <div>
            <h1 ref={headingRef} tabIndex={-1}>
              {title}
            </h1>
            <p role="status" className="migration-progress-subtitle">
              {subtitle}
            </p>
          </div>
          {!choosing && (
            <div className="migration-progress-percent" aria-live="polite">
              {percent}%
            </div>
          )}
        </div>
        {summary && <p className="muted migration-progress-summary">{summary}</p>}
      </header>

      {!choosing && (
        <>
          <ol
            className={`migration-stepper${steps.length === 3 ? " migration-stepper-3" : ""}`}
            aria-label={t("迁移阶段")}
          >
            {steps.map((step, index) => {
              const status =
                percent >= 100 || index < activeStepIndex
                  ? "done"
                  : index === activeStepIndex
                    ? "active"
                    : "pending";
              return (
                <li key={step.key} className={`migration-step migration-step-${status}`}>
                  <span className="migration-step-dot" aria-hidden="true">
                    {status === "done" ? <Check /> : index + 1}
                  </span>
                  <span>{t(step.label)}</span>
                </li>
              );
            })}
          </ol>

          <div className="migration-bar-card">
            <div
              className="migration-bar-track"
              role="progressbar"
              aria-label={t("迁移总体进度")}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent}
            >
              <div
                className="migration-bar-fill"
                style={{ width: `${Math.max(percent, progress ? 2 : 0)}%` }}
              />
            </div>

            <div className="migration-metrics-grid">
              <div className="migration-metric-card">
                <span className="migration-metric-label">
                  <FileText aria-hidden="true" />
                  {t("已处理文件")}
                </span>
                <strong className="migration-metric-value">
                  {totalFiles > 0
                    ? `${completedFiles.toLocaleString()} / ${totalFiles.toLocaleString()}`
                    : t("统计中…")}
                </strong>
                <small className="migration-metric-hint">
                  {progress ? t(PHASE_BADGES[progress.phase]) : t("准备")}
                </small>
              </div>

              <div className="migration-metric-card migration-metric-highlight">
                <span className="migration-metric-label">
                  <Layers aria-hidden="true" />
                  {t(mode === "load_base" ? "剩余待校验" : "剩余未迁移")}
                </span>
                <strong className="migration-metric-value">
                  {totalFiles > 0
                    ? t("{count} 个文件", { count: remainingFiles.toLocaleString() })
                    : t("统计中…")}
                </strong>
                <small className="migration-metric-hint">
                  {totalFiles > 0 && remainingFiles === 0
                    ? t("本阶段文件已全部处理")
                    : t("实时随文件处理递减")}
                </small>
              </div>

              <div className="migration-metric-card">
                <span className="migration-metric-label">
                  <HardDrive aria-hidden="true" />
                  {t("已处理数据")}
                </span>
                <strong className="migration-metric-value">
                  {totalBytes > 0
                    ? `${formatBytes(completedBytes)} / ${formatBytes(totalBytes)}`
                    : "—"}
                </strong>
                <small className="migration-metric-hint">
                  {totalBytes > 0
                    ? `${Math.min(100, Math.round((completedBytes / totalBytes) * 100))}%`
                    : t("正在计算大小")}
                </small>
              </div>

              <div className="migration-metric-card">
                <span className="migration-metric-label">
                  <Clock aria-hidden="true" />
                  {t("预计剩余时间")}
                </span>
                <strong className="migration-metric-value">
                  {formatEta(progress?.eta_seconds ?? null, percent, t)}
                </strong>
                <small className="migration-metric-hint">
                  {t("已用时 {time}", { time: formatClock(elapsedMs) })}
                </small>
              </div>
            </div>
          </div>

          <section className="migration-current-card" aria-label={t("当前正在处理的文件")}>
            <span className="migration-current-label">{t("正在处理")}</span>
            <code title={progress?.current_item ?? undefined}>
              {progress?.current_item ?? t("正在初始化迁移任务…")}
            </code>
          </section>

          <section className="migration-feed-card" aria-label={t("已迁移文件列表")}>
            <div className="migration-feed-header">
              <h2>{t("文件迁移记录")}</h2>
              <span className="muted">
                {t("已显示最近 {count} 项", { count: migratedFiles.length })}
              </span>
            </div>
            {migratedFiles.length === 0 ? (
              <p className="migration-feed-empty">
                {t("文件开始处理后，这里会实时列出已迁移的文件路径。")}
              </p>
            ) : (
              <ul className="migration-feed-list">
                {migratedFiles.map((entry) => (
                  <li key={entry.id} className="migration-feed-item">
                    <Check className="migration-feed-check" aria-hidden="true" />
                    <span className="migration-feed-badge">
                      {t(PHASE_BADGES[entry.phase])}
                    </span>
                    <code title={entry.path}>{entry.path}</code>
                  </li>
                ))}
              </ul>
            )}
          </section>

          {mode === "import" && (
            <p className="muted migration-progress-footnote">
              {t("请保持 ReHome 打开，完成后再重启 Antigravity。")}
            </p>
          )}
        </>
      )}
    </div>
  );
}
