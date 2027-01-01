export type SourceOs = "windows" | "macos";
export type ProgressPhase =
  | "preparing"
  | "scanning"
  | "staging"
  | "writing"
  | "backing_up"
  | "restoring"
  | "rewriting"
  | "merging"
  | "verifying";

export interface MigrationProgress {
  phase: ProgressPhase;
  current_item: string | null;
  completed_files: number;
  total_files: number;
  remaining_files: number;
  completed_bytes: number;
  total_bytes: number;
  percent: number;
  elapsed_ms: number;
  eta_seconds: number | null;
  recent_items: string[];
}
export type RecoveryStatus =
  | "prepared"
  | "applying"
  | "verifying"
  | "committed"
  | "rolling_back"
  | "rolled_back"
  | "rollback_failed";
export type ChangeKind = "add" | "update" | "unchanged" | "preserve" | "conflict";
export type FileConflictResolution = "keep_existing" | "use_package";
export type RegistrationStatus =
  | "registered"
  | "command_unavailable"
  | "manual_open_required"
  | { invocation_failed: { message: string } };

export interface RehomeError {
  code: string;
  message: string;
  support_id?: string;
  reason?: string;
  affected_chat_id?: string;
}

export type SupportSource =
  | { kind: "incident"; support_id: string }
  | { kind: "transaction"; transaction_id: string };

export interface SupportPreview {
  support_id: string;
  agent_text: string;
  github_text: string;
  reveal_id: string | null;
  saved: boolean;
  can_recheck: boolean;
}

export interface RecheckReport {
  checked_at: string;
  omitted_sessions: number;
  checks: Array<{
    subject: string;
    code: string;
    status: "pass" | "fail" | "unknown" | "not_applicable";
  }>;
}

export function failureReason(error: unknown): string {
  return typeof error === "object" &&
    error !== null &&
    "reason" in error &&
    typeof error.reason === "string"
    ? error.reason
    : "unknown";
}

export function supportIdFromError(error: unknown): string | null {
  if (
    typeof error === "object" &&
    error !== null &&
    "support_id" in error &&
    typeof error.support_id === "string"
  )
    return error.support_id;
  return null;
}

export interface ContentCounts {
  projects: number;
  project_files: number;
  conversations: number;
  skills: number;
  plugins: number;
  generated_images: number;
  sqlite_threads: number;
}

export interface ProjectEntry {
  project_id: string;
  name: string;
  source_path: string;
  source_available: boolean;
  archive_path: string;
  file_count: number;
  content_bytes: number;
  config_archive_path?: string | null;
  folder_uri?: string | null;
  is_workspace_only?: boolean;
  is_sidecar_only?: boolean;
  git_remote: string | null;
  git_branch: string | null;
  git_head: string | null;
}

export interface ConversationEntry {
  task_id: string;
  project_id: string | null;
  title: string;
  updated_at: string;
  content_hash: string;
  archive_path: string;
  workspace_uris?: string[];
  step_count?: number;
  has_brain?: boolean;
  classification: {
    fork_only?: boolean;
    history_invalid?: boolean;
    linked_segments?: boolean;
    required_source_id?: string | null;
    parent_task_id: string | null;
    child_task_ids?: string[];
    agent_path: string | null;
    agent_nickname: string | null;
    depth: number | null;
  } | null;
}

export interface OptionalContentEntry {
  content_id: string;
  name: string;
  source_path: string;
  relative_path: string;
  size_bytes: number;
  thumbnail_data_url: string | null;
  reveal_id: string | null;
}

export interface AntigravityInventory {
  gemini_home: string;
  source_os: SourceOs;
  source_arch: string;
  source_device_id: string;
  counts: ContentCounts;
  projects: ProjectEntry[];
  project_paths: string[];
  conversations: ConversationEntry[];
  conversation_paths: string[];
  unsupported_conversation_paths?: string[];
  summaries_db_path: string | null;
  agyhub_proto_path: string | null;
  mcp_config_path: string | null;
  skill_paths: string[];
  plugin_paths: string[];
  generated_image_paths: string[];
  skills: OptionalContentEntry[];
  plugins: OptionalContentEntry[];
  generated_images: OptionalContentEntry[];
  warnings: string[];
}

export interface CreatePackageRequest {
  project_ids: string[];
  conversation_ids: string[];
  skill_ids: string[];
  plugin_ids: string[];
  generated_image_ids: string[];
  include_mcp_config?: boolean;
  include_brain_logs?: boolean;
  base_selection_id?: string | null;
  update_in_place?: boolean;
}

export interface LoadedBasePackage {
  base_selection_id: string;
  package_path: string;
  package_id: string;
  archive_hash: string;
  created_at: string;
  source_os: SourceOs;
  previous_counts: ContentCounts;
  matched_project_ids: string[];
  matched_conversation_ids: string[];
  matched_skill_ids: string[];
  matched_plugin_ids: string[];
  matched_generated_image_ids: string[];
  include_mcp_config: boolean;
  include_brain_logs: boolean;
  new_conversation_ids: string[];
  updated_conversation_ids: string[];
  new_project_ids: string[];
  missing_projects_count: number;
  missing_conversations_count: number;
}

export interface CreatePackageReport {
  package_path: string;
  package_id: string;
  bytes_written: number;
  counts: ContentCounts;
  archive_hash: string;
  reveal_id: string;
  reused_files?: number;
  updated_files?: number;
  parent_package_id?: string | null;
}

export interface PackageManifest {
  format: string;
  schema_version: number;
  package_id: string;
  created_at: string;
  source_os: SourceOs;
  source_arch: string;
  source_device_id: string;
  source_gemini_home?: string;
  mode: "full";
  parent_checkpoint: string | null;
  counts: ContentCounts;
  projects: ProjectEntry[];
  conversations: ConversationEntry[];
  exclusions: {
    excluded_files: number;
    excluded_bytes: number;
    rules: string[];
  };
}

export interface PackagePreview {
  selection_id: string;
  package_path: string;
  archive_hash: string;
  manifest: PackageManifest;
  checksum_valid: boolean;
  entries: string[];
  forbidden_files_total: number;
}

export interface PlannedOperation {
  package_source: string;
  target: string;
  expected_previous_hash: string | null;
  action: ChangeKind;
  rollback_required: boolean;
  category?: string;
}

export interface RestorePlan {
  plan_id: string;
  package_path: string;
  package_id: string;
  archive_hash: string;
  target_gemini_home: string;
  target_os?: SourceOs;
  projects_root: string;
  operations: PlannedOperation[];
  sessions: unknown[];
  reference_rewrites: unknown[];
  bridge_verification: {
    summaries_database: string | null;
    agyhub_proto: string | null;
    config_json: string | null;
  };
  conflict_count: number;
  required_bytes: number;
}

export interface RestoreOptions {
  antigravity_closed_confirmed: boolean;
  register_projects: boolean;
}

export interface RestoreLocationSelection {
  selection_id: string;
  target_gemini_home: string;
  projects_root: string;
  backup_root: string;
}

export interface VerificationReport {
  package_checksum_valid: boolean;
  files_valid: boolean;
  sessions_valid: boolean;
  summaries_db_valid: boolean;
  agyhub_proto_valid: boolean;
  path_mapping_valid: boolean;
  forbidden_files_absent: boolean;
  project_files_valid: boolean;
  project_configs_valid: boolean;
  app_registration_valid: boolean;
  app_visible_ready: boolean;
}

export interface ProjectRegistration {
  project_id: string;
  project_path: string;
  status: RegistrationStatus;
}

export interface RestoreReport {
  transaction_id: string;
  package_id: string;
  completed_at: string;
  restored_files: number;
  restored_bytes: number;
  registrations: ProjectRegistration[];
  verification: VerificationReport;
}

export interface RollbackReport {
  transaction_id: string;
  completed_at: string;
  restored_files: number;
  success: boolean;
}

export interface TransactionSummary {
  transaction_id: string;
  package_id: string;
  created_at: string;
  status: RecoveryStatus;
  backup_root: string;
  transaction_backup_path: string;
  target_gemini_home: string;
  projects_root: string;
  restored_project_paths: string[];
  changed_files: number;
}

export interface TransactionHistory {
  transactions: TransactionSummary[];
  warnings: string[];
}

export type RollbackAction = "rollback" | "resume";

export function errorMessage(error: unknown): string {
  if (typeof error === "object" && error !== null && "message" in error) {
    return String((error as { message: unknown }).message);
  }
  return String(error);
}

export function registrationIsComplete(status: RegistrationStatus): boolean {
  return status === "registered";
}
