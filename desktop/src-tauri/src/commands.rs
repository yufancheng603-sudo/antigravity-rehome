pub use crate::workflow::*;

#[cfg(test)]
mod tests {
    use crate::core::models::{
        AntigravityInventory, ContentCounts, ConversationEntry, ProjectEntry, RecoveryStatus,
        SourceOs, TransactionSummary,
    };
    use crate::workflow::{
        authorize_transaction_path, open_transaction_by_id, resolve_create_package_request,
        rollback_transaction_by_id, validate_local_dialog_path, validate_rollback_action,
        ApplyRestoreSelection, BuildRestorePlanRequest, CreatePackageSelection, RollbackAction,
        WorkflowState,
    };
    use serde_json::json;
    use std::{fs, path::PathBuf};
    use tempfile::tempdir;
    use uuid::Uuid;

    #[test]
    fn renderer_requests_reject_forged_roots_paths_and_unc_outputs() {
        let project_id = Uuid::new_v4();
        let selection = json!({
            "project_ids": [project_id],
            "conversation_ids": [],
            "skill_ids": [],
            "plugin_ids": [],
            "generated_image_ids": [],
            "gemini_home": "C:\\forged\\.gemini"
        });
        assert!(serde_json::from_value::<CreatePackageSelection>(selection).is_err());

        let build = json!({
            "action": "build",
            "package_selection_id": Uuid::new_v4(),
            "destination_selection_id": Uuid::new_v4(),
            "target_gemini_home": "C:\\forged\\.gemini"
        });
        assert!(serde_json::from_value::<BuildRestorePlanRequest>(build).is_err());

        let apply = json!({
            "plan_id": Uuid::new_v4(),
            "antigravity_closed_confirmed": true,
            "register_projects": true,
            "backup_root": "\\\\server\\share\\backup"
        });
        assert!(serde_json::from_value::<ApplyRestoreSelection>(apply).is_err());
        assert!(
            validate_local_dialog_path(&PathBuf::from("\\\\server\\share\\handoff.rehome"))
                .is_err()
        );
    }

    #[test]
    fn package_selection_uses_fresh_inventory_ids() {
        let alpha = Uuid::new_v4();
        let chat = Uuid::new_v4();
        let inventory = AntigravityInventory {
            gemini_home: PathBuf::from("C:\\Users\\Me\\.gemini"),
            source_os: SourceOs::Windows,
            source_arch: "x86_64".into(),
            source_device_id: Uuid::new_v4(),
            counts: ContentCounts::default(),
            projects: vec![ProjectEntry {
                project_id: alpha,
                name: "alpha".into(),
                source_path: "C:\\Work\\alpha".into(),
                source_available: true,
                archive_path: format!("projects/{alpha}/files"),
                file_count: 1,
                content_bytes: 1,
                config_archive_path: Some(format!("antigravity/config/projects/{alpha}.json")),
                folder_uri: Some("file:///c%3A/Work/alpha".into()),
                is_workspace_only: false,
                is_sidecar_only: false,
                git_remote: None,
                git_branch: None,
                git_head: None,
            }],
            project_paths: vec![PathBuf::from("C:\\Work\\alpha")],
            conversations: vec![ConversationEntry {
                task_id: chat,
                project_id: Some(alpha),
                title: "Chat".into(),
                updated_at: "2026-12-30T10:00:00Z".into(),
                content_hash: String::new(),
                archive_path: format!("antigravity/conversations/{chat}.db"),
                workspace_uris: vec![],
                step_count: 2,
                has_brain: false,
                classification: None,
            }],
            conversation_paths: vec![],
            unsupported_conversation_paths: vec![],
            summaries_db_path: None,
            agyhub_proto_path: None,
            mcp_config_path: None,
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            skills: vec![],
            plugins: vec![],
            generated_images: vec![],
            warnings: vec![],
        };

        let resolved = resolve_create_package_request(
            &inventory,
            CreatePackageSelection {
                project_ids: vec![alpha],
                conversation_ids: vec![chat],
                skill_ids: vec![],
                plugin_ids: vec![],
                generated_image_ids: vec![],
                include_mcp_config: false,
                include_brain_logs: false,
                base_selection_id: None,
                update_in_place: false,
            },
            PathBuf::from("C:\\selected\\handoff.rehome"),
        )
        .unwrap();
        assert_eq!(resolved.project_ids, vec![alpha]);
        assert_eq!(resolved.conversation_ids, vec![chat]);
    }

    #[test]
    fn rollback_actions_and_missing_transactions() {
        assert!(validate_rollback_action(RecoveryStatus::Committed, RollbackAction::Rollback).is_ok());
        assert!(validate_rollback_action(RecoveryStatus::Applying, RollbackAction::Resume).is_ok());
        assert!(validate_rollback_action(RecoveryStatus::Committed, RollbackAction::Resume).is_err());

        let tx_id = Uuid::new_v4();
        assert_eq!(
            rollback_transaction_by_id(tx_id).unwrap_err().code,
            crate::core::error::ErrorCode::RollbackFailed
        );
        assert_eq!(
            open_transaction_by_id(tx_id).unwrap_err().code,
            crate::core::error::ErrorCode::RestoreFailed
        );

        let root = tempdir().unwrap();
        let backup = root.path().join("backup");
        let project = root.path().join("projects").join("demo");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&project).unwrap();
        let summary = TransactionSummary {
            transaction_id: tx_id,
            package_id: Uuid::new_v4(),
            created_at: "2026-12-30T00:00:00Z".into(),
            status: RecoveryStatus::Committed,
            backup_root: root.path().to_path_buf(),
            transaction_backup_path: fs::canonicalize(&backup).unwrap(),
            target_gemini_home: root.path().join(".gemini"),
            projects_root: root.path().join("projects"),
            restored_project_paths: vec![fs::canonicalize(&project).unwrap()],
            changed_files: 1,
        };
        assert!(authorize_transaction_path(&summary.restored_project_paths[0], &summary, true).is_ok());
        let state = WorkflowState::default();
        assert!(state.resolve_package(Uuid::new_v4()).is_err());
    }
}
