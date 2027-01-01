"""Data models for Antigravity ReHome, aligned 1:1 with the Rust Tauri core."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
from typing import Any, Literal, Optional

SourceOs = Literal["windows", "macos"]
ChangeKind = Literal["add", "update", "unchanged", "preserve", "conflict"]
FileConflictResolution = Literal["keep_existing", "use_package"]
SessionAction = Literal["skip", "import", "update"]
RecoveryStatus = Literal[
    "prepared",
    "applying",
    "verifying",
    "committed",
    "rolling_back",
    "rolled_back",
    "rollback_failed",
]

FORMAT_NAME = "antigravity-rehome"
SCHEMA_VERSION = 1
V2_SCHEMA_VERSION = 2


class RehomeError(Exception):
    """Structured domain error matching Rust ErrorCode semantics."""

    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code
        self.message = message

    def to_dict(self) -> dict[str, str]:
        return {"code": self.code, "message": self.message}


@dataclass
class ContentCounts:
    projects: int = 0
    project_files: int = 0
    conversations: int = 0
    skills: int = 0
    plugins: int = 0
    generated_images: int = 0
    sqlite_threads: int = 0


@dataclass
class ProjectEntry:
    project_id: str
    name: str
    source_path: str
    source_available: bool
    archive_path: str
    file_count: int = 0
    content_bytes: int = 0
    config_archive_path: Optional[str] = None
    folder_uri: Optional[str] = None
    is_workspace_only: bool = False
    is_sidecar_only: bool = False
    git_remote: Optional[str] = None
    git_branch: Optional[str] = None
    git_head: Optional[str] = None

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "ProjectEntry":
        return cls(
            project_id=str(d["project_id"]),
            name=str(d["name"]),
            source_path=str(d["source_path"]),
            source_available=bool(d.get("source_available", True)),
            archive_path=str(d["archive_path"]),
            file_count=int(d.get("file_count", 0)),
            content_bytes=int(d.get("content_bytes", 0)),
            config_archive_path=d.get("config_archive_path"),
            folder_uri=d.get("folder_uri"),
            is_workspace_only=bool(d.get("is_workspace_only", False)),
            is_sidecar_only=bool(d.get("is_sidecar_only", False)),
            git_remote=d.get("git_remote"),
            git_branch=d.get("git_branch"),
            git_head=d.get("git_head"),
        )


@dataclass
class ConversationClassification:
    parent_task_id: Optional[str] = None
    child_task_ids: list[str] = field(default_factory=list)
    nesting_depth: int = 0
    agent_name: Optional[str] = None
    fork_only: bool = False
    required_source_id: Optional[str] = None
    history_invalid: bool = False
    linked_segments: bool = False
    agent_path: Optional[str] = None
    agent_nickname: Optional[str] = None
    depth: Optional[int] = None

    @classmethod
    def from_dict(cls, d: dict[str, Any]) -> "ConversationClassification":
        depth_val = d.get("depth")
        nesting = int(d.get("nesting_depth", depth_val if depth_val is not None else 0))
        agent_name = d.get("agent_name") or d.get("agent_nickname")
        return cls(
            parent_task_id=d.get("parent_task_id"),
            child_task_ids=list(d.get("child_task_ids", [])),
            nesting_depth=nesting,
            agent_name=agent_name,
            fork_only=bool(d.get("fork_only", False)),
            required_source_id=d.get("required_source_id"),
            history_invalid=bool(d.get("history_invalid", False)),
            linked_segments=bool(d.get("linked_segments", False)),
            agent_path=d.get("agent_path"),
            agent_nickname=d.get("agent_nickname") or agent_name,
            depth=int(depth_val) if depth_val is not None else nesting,
        )


@dataclass
class ConversationEntry:
    task_id: str
    project_id: Optional[str]
    title: str
    updated_at: str
    content_hash: str
    archive_path: str
    workspace_uris: list[str] = field(default_factory=list)
    step_count: int = 0
    has_brain: bool = False
    classification: Optional[ConversationClassification] = None


@dataclass
class OptionalContentEntry:
    content_id: str
    name: str
    source_path: str
    relative_path: str
    size_bytes: int = 0
    conversation_id: Optional[str] = None


@dataclass
class ExclusionSummary:
    excluded_files: int = 0
    excluded_bytes: int = 0
    rules: list[str] = field(default_factory=list)


@dataclass
class PackageManifest:
    format: str
    schema_version: int
    package_id: str
    created_at: str
    source_os: SourceOs
    source_arch: str
    source_device_id: str
    source_gemini_home: str
    mode: str
    counts: ContentCounts
    projects: list[ProjectEntry]
    conversations: list[ConversationEntry]
    exclusions: ExclusionSummary
    parent_checkpoint: Optional[str] = None
    skills: list[str] = field(default_factory=list)
    plugins: list[str] = field(default_factory=list)
    generated_images: list[str] = field(default_factory=list)
    include_mcp_config: bool = False

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "PackageManifest":
        counts = ContentCounts(**data.get("counts", {}))
        projects = [ProjectEntry.from_dict(p) for p in data.get("projects", [])]
        conversations = []
        for c in data.get("conversations", []):
            c_copy = dict(c)
            cls_data = c_copy.get("classification")
            c_copy["classification"] = (
                ConversationClassification.from_dict(cls_data) if cls_data else None
            )
            conversations.append(ConversationEntry(**c_copy))
        exclusions = ExclusionSummary(**data.get("exclusions", {}))
        return cls(
            format=data["format"],
            schema_version=int(data["schema_version"]),
            package_id=data["package_id"],
            created_at=data["created_at"],
            source_os=data["source_os"],
            source_arch=data["source_arch"],
            source_device_id=data["source_device_id"],
            source_gemini_home=data.get("source_gemini_home", ""),
            mode=data.get("mode", "full"),
            parent_checkpoint=data.get("parent_checkpoint"),
            counts=counts,
            projects=projects,
            conversations=conversations,
            exclusions=exclusions,
            skills=list(data.get("skills", [])),
            plugins=list(data.get("plugins", [])),
            generated_images=list(data.get("generated_images", [])),
            include_mcp_config=bool(data.get("include_mcp_config", False)),
        )


@dataclass
class AntigravityInventory:
    gemini_home: str
    antigravity_dir: str
    config_dir: str
    source_os: SourceOs
    source_arch: str
    source_device_id: str
    counts: ContentCounts
    projects: list[ProjectEntry]
    conversations: list[ConversationEntry]
    summaries_db_path: Optional[str]
    agyhub_proto_path: Optional[str]
    mcp_config_path: Optional[str]
    skills: list[OptionalContentEntry]
    plugins: list[OptionalContentEntry]
    generated_images: list[OptionalContentEntry]
    warnings: list[str] = field(default_factory=list)


@dataclass
class CreatePackageRequest:
    gemini_home: str
    output_path: str
    project_ids: list[str] = field(default_factory=list)
    conversation_ids: list[str] = field(default_factory=list)
    skill_ids: list[str] = field(default_factory=list)
    plugin_ids: list[str] = field(default_factory=list)
    generated_image_ids: list[str] = field(default_factory=list)
    include_mcp_config: bool = False
    include_brain_logs: bool = False
    source_device_id: str = "00000000-0000-0000-0000-000000000000"
    replace_existing: bool = False
    base_package_path: Optional[str] = None


@dataclass
class CreatePackageReport:
    package_path: str
    package_id: str
    archive_hash: str
    bytes_written: int
    counts: ContentCounts
    reused_files: int = 0
    updated_files: int = 0
    parent_package_id: Optional[str] = None


@dataclass
class PackagePreview:
    package_path: str
    archive_hash: str
    manifest: PackageManifest
    checksum_valid: bool
    entries: list[str]
    forbidden_files_total: int


@dataclass
class ReferenceRewrite:
    kind: Literal["project_path", "gemini_home"]
    source_path: str
    target_path: str
    project_id: Optional[str] = None
    target_dir_name: Optional[str] = None


@dataclass
class PlannedOperation:
    package_source: str
    target: str
    expected_previous_hash: Optional[str]
    action: ChangeKind
    rollback_required: bool
    category: str = "file"


@dataclass
class PlannedConversation:
    task_id: str
    package_source: str
    target_db: str
    title: str
    action: SessionAction
    source_content_hash: str


@dataclass
class RestorePlan:
    plan_id: str
    package_path: str
    package_id: str
    archive_hash: str
    target_gemini_home: str
    target_os: SourceOs
    projects_root: str
    operations: list[PlannedOperation]
    conversations: list[PlannedConversation]
    reference_rewrites: list[ReferenceRewrite]
    project_targets: dict[str, str]
    conflict_count: int
    required_bytes: int


@dataclass
class RestoreOptions:
    antigravity_closed_confirmed: bool
    backup_root: str
    skip_process_check: bool = False


@dataclass
class VerificationReport:
    package_checksum_valid: bool
    files_valid: bool
    conversations_valid: bool
    summaries_db_valid: bool
    agyhub_proto_valid: bool
    path_mapping_valid: bool
    forbidden_files_absent: bool
    project_files_valid: bool
    project_configs_valid: bool

    @property
    def all_passed(self) -> bool:
        return (
            self.package_checksum_valid
            and self.files_valid
            and self.conversations_valid
            and self.summaries_db_valid
            and self.agyhub_proto_valid
            and self.path_mapping_valid
            and self.forbidden_files_absent
            and self.project_files_valid
            and self.project_configs_valid
        )


@dataclass
class RestoreReport:
    transaction_id: str
    package_id: str
    completed_at: str
    restored_files: int
    restored_bytes: int
    merged_conversations: int
    rewritten_protobuf_blobs: int
    verification: VerificationReport


@dataclass
class RollbackReport:
    transaction_id: str
    completed_at: str
    restored_files: int
    removed_files: int
    success: bool
