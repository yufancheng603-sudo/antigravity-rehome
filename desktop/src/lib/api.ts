import { Channel, invoke } from "@tauri-apps/api/core";

import type {
  AntigravityInventory,
  CreatePackageReport,
  CreatePackageRequest,
  FileConflictResolution,
  LoadedBasePackage,
  MigrationProgress,
  PackagePreview,
  RegistrationStatus,
  RestoreOptions,
  RestoreLocationSelection,
  RestorePlan,
  RestoreReport,
  RollbackAction,
  RollbackReport,
  TransactionHistory,
  SupportSource,
  SupportPreview,
  RecheckReport,
} from "./types";

export function prepareSupport(
  source: SupportSource,
  locale: "zh-CN" | "en",
  userNote?: string,
  failureConfirmed = false,
): Promise<SupportPreview> {
  return invoke("prepare_support", {
    selection: {
      source,
      locale,
      user_note: userNote ?? null,
      failure_confirmed: failureConfirmed,
    },
  });
}

export function copySupportText(
  supportId: string,
  kind: "agent" | "github",
  locale: "zh-CN" | "en",
): Promise<void> {
  return invoke("copy_support_text", {
    selection: { support_id: supportId, kind, locale },
  });
}

export function openSupportIssue(
  supportId: string,
  locale: "zh-CN" | "en",
): Promise<"opened" | "copy_required"> {
  return invoke("open_support_issue", {
    selection: { support_id: supportId, locale },
  });
}

export function recheckSupport(supportId: string): Promise<RecheckReport> {
  return invoke("recheck_support", { selection: { support_id: supportId } });
}

export function discoverAntigravity(): Promise<AntigravityInventory> {
  return invoke("discover_antigravity");
}

export async function loadExistingPackageForUpdate(
  onProgress?: (progress: MigrationProgress) => void,
): Promise<LoadedBasePackage | null> {
  const progress = new Channel<MigrationProgress>(onProgress ?? (() => {}));
  try {
    return await invoke("load_existing_package_for_update", { progress });
  } finally {
    progress.onmessage = () => {};
  }
}

export async function createPackage(
  selection: CreatePackageRequest,
  onProgress: (progress: MigrationProgress) => void,
): Promise<CreatePackageReport | null> {
  const progress = new Channel<MigrationProgress>(onProgress);
  try {
    return await invoke("create_package", { selection, progress });
  } finally {
    progress.onmessage = () => {};
  }
}

export function inspectPackage(): Promise<PackagePreview | null> {
  return invoke("inspect_package");
}

export async function selectRestoreDestinations(
  packageSelectionId: string,
): Promise<RestoreLocationSelection | null> {
  const response = await invoke<
    | ({ action: "destinations" } & RestoreLocationSelection)
    | { action: "plan"; plan: RestorePlan }
    | null
  >("build_restore_plan", {
    request: {
      action: "select_destinations",
      package_selection_id: packageSelectionId,
    },
  });
  return response?.action === "destinations" ? response : null;
}

export async function buildRestorePlan(
  packageSelectionId: string,
  destinationSelectionId: string,
  conflictResolution?: FileConflictResolution,
): Promise<RestorePlan> {
  const response = await invoke<{ action: "plan"; plan: RestorePlan } | null>(
    "build_restore_plan",
    {
      request: {
        action: "build",
        package_selection_id: packageSelectionId,
        destination_selection_id: destinationSelectionId,
        conflict_resolution: conflictResolution,
      },
    },
  );
  if (response?.action !== "plan") throw new Error("恢复位置选择已取消");
  return response.plan;
}

export async function applyRestore(
  planId: string,
  options: RestoreOptions,
  onProgress?: (progress: MigrationProgress) => void,
): Promise<RestoreReport> {
  const progress = new Channel<MigrationProgress>(onProgress ?? (() => {}));
  try {
    return await invoke("apply_restore", {
      selection: { plan_id: planId, ...options },
      progress,
    });
  } finally {
    progress.onmessage = () => {};
  }
}

export function listTransactions(): Promise<TransactionHistory> {
  return invoke("list_transactions");
}

export function rollbackTransaction(
  transactionId: string,
  action: RollbackAction,
): Promise<RollbackReport> {
  return invoke("rollback_transaction", {
    selection: { transaction_id: transactionId, action },
  });
}

export function openPath(
  pathOrObjectId: string,
  transactionId?: string,
): Promise<void> {
  const selection = transactionId
    ? { kind: "transaction", path: pathOrObjectId, transaction_id: transactionId }
    : { kind: "granted", object_id: pathOrObjectId };
  return invoke("open_path", { selection });
}

export function openRestoredThread(
  path: string,
  transactionId: string,
): Promise<RegistrationStatus> {
  return invoke("open_restored_thread", {
    selection: { path, transaction_id: transactionId },
  });
}
