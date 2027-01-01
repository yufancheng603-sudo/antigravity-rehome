use rehome_desktop_lib::core::{
    discovery::discover_antigravity,
    models::{CreatePackageRequest, RestoreOptions, SourceOs, TargetInventory},
    package::{create_package, inspect_package},
    paths::{local_path_to_uri, PathRewriter},
    planner::build_restore_plan,
    protobuf_wire::{
        encode_agyhub_entry, encode_wire_fields, parse_agyhub_summaries, parse_wire_fields,
        rewrite_proto_bytes, WireField,
    },
    restore::{apply_restore, rollback},
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, path::Path};
use tempfile::tempdir;
use uuid::Uuid;

fn create_conv_db(path: &Path, cid: Uuid, uri_enc: &str, uri_col: &str, native_path: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text, trajectory_type integer, source integer);
        CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer DEFAULT 0, status integer DEFAULT 0,
            has_subtrajectory numeric DEFAULT 0, metadata blob, error_details blob, permissions blob,
            task_details blob, render_info blob, step_payload blob, step_format integer DEFAULT 0);
        CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob, size integer DEFAULT 0);
        CREATE TABLE executor_metadata (idx integer PRIMARY KEY, data blob);
        CREATE TABLE parent_references (idx integer PRIMARY KEY, data blob);
        CREATE TABLE trajectory_metadata_blob (id text PRIMARY KEY DEFAULT 'main', data blob);
        CREATE TABLE battle_mode_infos (idx integer PRIMARY KEY, data blob);
        "#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO trajectory_meta VALUES (?1, ?2, 1, 1)",
        params![Uuid::new_v4().to_string(), cid.to_string()],
    )
    .unwrap();
    let opaque: Vec<u8> = [0xFE, 0xFF, 0x06, 0x07].into_iter().cycle().take(40).collect();
    let tmb = encode_wire_fields(&[
        WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: encode_wire_fields(&[WireField {
                field_num: 1,
                wire_type: 2,
                raw_value: uri_col.as_bytes().to_vec(),
            }]),
        },
        WireField {
            field_num: 6,
            wire_type: 2,
            raw_value: cid.to_string().into_bytes(),
        },
        WireField {
            field_num: 7,
            wire_type: 2,
            raw_value: uri_enc.as_bytes().to_vec(),
        },
        WireField {
            field_num: 15,
            wire_type: 2,
            raw_value: opaque,
        },
    ]);
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
        params![tmb],
    )
    .unwrap();
    let step_payload = encode_wire_fields(&[WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: format!("Editing {native_path}\\main.rs").into_bytes(),
    }]);
    conn.execute(
        "INSERT INTO steps (idx, step_payload) VALUES (0, ?1)",
        params![step_payload],
    )
    .unwrap();
}

#[test]
fn end_to_end_antigravity_pack_merge_restore_verify_and_rollback() {
    let root = tempdir().unwrap();
    let root_path = fs::canonicalize(root.path()).unwrap();
    let src_gemini = root_path.join("src_home").join(".gemini");
    let src_agy = src_gemini.join("antigravity");
    let src_cfg = src_gemini.join("config");
    let src_proj = root_path.join("src_projects").join("Alpha App");
    fs::create_dir_all(src_proj.join("src")).unwrap();
    fs::write(src_proj.join("README.md"), "# Alpha App\n").unwrap();
    fs::write(src_proj.join("src").join("main.rs"), "fn main() {}\n").unwrap();
    // Forbidden files that must be excluded
    fs::write(src_proj.join(".env"), "API_KEY=secret\n").unwrap();
    fs::create_dir_all(src_proj.join(".git")).unwrap();
    fs::write(src_proj.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();

    let pid = Uuid::new_v4();
    let cid = Uuid::new_v4();
    let proj_norm = src_proj
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned();
    let src_os = if cfg!(target_os = "macos") {
        SourceOs::Macos
    } else {
        SourceOs::Windows
    };
    let uri_enc = local_path_to_uri(&proj_norm, src_os, true);
    let uri_col = local_path_to_uri(&proj_norm, src_os, false);

    // Project JSON
    fs::create_dir_all(src_cfg.join("projects")).unwrap();
    fs::write(
        src_cfg.join("projects").join(format!("{pid}.json")),
        serde_json::to_vec_pretty(&json!({
            "id": pid.to_string(),
            "name": "Alpha App",
            "projectResources": { "resources": [{ "folderUri": uri_enc }] },
            "permissionGrants": { "v2Migrated": true },
            "settings": {},
            "isWorkspaceOnly": false
        }))
        .unwrap(),
    )
    .unwrap();

    // Conversation DB + brain + summaries DB + agyhub_summaries_proto.pb
    create_conv_db(
        &src_agy.join("conversations").join(format!("{cid}.db")),
        cid,
        &uri_enc,
        &uri_col,
        &proj_norm,
    );
    let brain = src_agy.join("brain").join(cid.to_string());
    fs::create_dir_all(brain.join(".tempmediaStorage")).unwrap();
    fs::write(brain.join("plan.md"), format!("Workspace: {uri_enc}\n")).unwrap();
    fs::write(brain.join(".tempmediaStorage").join("skip.png"), b"junk").unwrap();

    let raw_summary = encode_wire_fields(&[
        WireField {
            field_num: 1,
            wire_type: 2,
            raw_value: b"Alpha Chat".to_vec(),
        },
        WireField {
            field_num: 9,
            wire_type: 2,
            raw_value: encode_wire_fields(&[WireField {
                field_num: 1,
                wire_type: 2,
                raw_value: uri_col.as_bytes().to_vec(),
            }]),
        },
    ]);
    let sconn = Connection::open(src_agy.join("conversation_summaries.db")).unwrap();
    sconn
        .execute_batch(rehome_desktop_lib::core::bridge::SUMMARIES_SCHEMA_DDL)
        .unwrap();
    sconn
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
            ) VALUES (?1, 'Alpha Chat', 'hi', 2, '2026-12-30 10:00:00+00:00',
                ?2, 'CASCADE_RUN_STATUS_IDLE', '', ?3, '', '', 0, '', '', 0, 0,
                '2026-12-30 10:00:00+00:00', 1, 'antigravity', ?4, '')",
            params![
                cid.to_string(),
                serde_json::to_string(&vec![&uri_enc]).unwrap(),
                pid.to_string(),
                raw_summary
            ],
        )
        .unwrap();
    drop(sconn);
    fs::write(
        src_agy.join("agyhub_summaries_proto.pb"),
        encode_wire_fields(&[encode_agyhub_entry(&cid.to_string(), &raw_summary)]),
    )
    .unwrap();

    // Plugin with OAuth provider auth.json manifest + mcp_config.json
    let pl_dir = src_cfg.join("plugins").join("demo-plugin");
    fs::create_dir_all(&pl_dir).unwrap();
    fs::write(
        pl_dir.join("plugin.json"),
        serde_json::to_vec(&json!({"name": "demo-plugin", "version": "1.0.0"})).unwrap(),
    )
    .unwrap();
    fs::write(
        pl_dir.join("auth.json"),
        serde_json::to_vec(&json!({"providers": {"demo": {"type": "oauth2"}}})).unwrap(),
    )
    .unwrap();
    fs::write(
        pl_dir.join("mcp_config.json"),
        serde_json::to_vec(&json!({"mcpServers": {"demo": {"env": {"ROOT": proj_norm}}}})).unwrap(),
    )
    .unwrap();
    fs::write(
        src_cfg.join("config.json"),
        serde_json::to_vec(&json!({"plugins": {"demo-plugin": {"enabled": true}}})).unwrap(),
    )
    .unwrap();

    // 1. Discover & Pack
    let inv = discover_antigravity(Some(src_gemini.clone())).unwrap();
    assert_eq!(inv.counts.projects, 1);
    assert_eq!(inv.counts.conversations, 1);
    assert_eq!(inv.counts.plugins, 1);

    let pkg_path = root_path.join("handoff.rehome");
    let pack = create_package(CreatePackageRequest {
        gemini_home: src_gemini.clone(),
        project_ids: vec![pid],
        conversation_ids: vec![cid],
        output_path: pkg_path.clone(),
        source_device_id: Uuid::new_v4(),
        skill_paths: vec![],
        plugin_paths: inv.plugin_paths.clone(),
        generated_image_paths: vec![],
        include_mcp_config: false,
        include_brain_logs: false,
    })
    .unwrap();
    assert!(pack.bytes_written > 0);

    // 2. Inspect & verify exclusions
    let preview = inspect_package(&pkg_path).unwrap();
    assert!(preview.checksum_valid);
    assert_eq!(preview.forbidden_files_total, 0);
    assert!(preview
        .entries
        .iter()
        .any(|e| e == "antigravity/config/plugins/demo-plugin/auth.json"));
    assert!(!preview
        .entries
        .iter()
        .any(|e| e.contains(".env") || e.contains(".git") || e.contains(".tempmediaStorage")));

    // 3. Pre-populated target Antigravity home (merge test!)
    let dst_gemini = root_path.join("dst_home").join(".gemini");
    let dst_agy = dst_gemini.join("antigravity");
    let dst_cfg = dst_gemini.join("config");
    let dst_projects = root_path.join("dst_projects");
    let backup_root = root_path.join("backups");
    fs::create_dir_all(&dst_agy).unwrap();
    fs::create_dir_all(&dst_cfg).unwrap();
    fs::create_dir_all(&dst_projects).unwrap();

    let existing_cid = Uuid::new_v4();
    let existing_raw = encode_wire_fields(&[WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: b"Existing Target Chat".to_vec(),
    }]);
    let tconn = Connection::open(dst_agy.join("conversation_summaries.db")).unwrap();
    tconn
        .execute_batch(rehome_desktop_lib::core::bridge::SUMMARIES_SCHEMA_DDL)
        .unwrap();
    tconn
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
            ) VALUES (?1, 'Existing', 'keep', 1, '2026-12-29 00:00:00+00:00',
                '[]', 'CASCADE_RUN_STATUS_IDLE', '', '', '', '', 0, '', '', 0, 0,
                '2026-12-29 00:00:00+00:00', 0, 'antigravity', ?2, '')",
            params![existing_cid.to_string(), existing_raw],
        )
        .unwrap();
    drop(tconn);
    fs::write(
        dst_agy.join("agyhub_summaries_proto.pb"),
        encode_wire_fields(&[encode_agyhub_entry(&existing_cid.to_string(), &existing_raw)]),
    )
    .unwrap();
    fs::write(
        dst_cfg.join("config.json"),
        serde_json::to_vec(&json!({"plugins": {"target-only": {"enabled": true}}, "userSettings": {"themeMode": "light"}})).unwrap(),
    )
    .unwrap();

    // 4. Plan & Apply Restore
    let target = TargetInventory {
        gemini_home: dst_gemini.clone(),
        target_os: src_os,
        target_arch: std::env::consts::ARCH.to_owned(),
        counts: Default::default(),
        projects: vec![],
        conversations: vec![],
    };
    let plan = build_restore_plan(&preview, &target, &dst_projects).unwrap();
    assert_eq!(plan.conflict_count, 0);

    let report = apply_restore(
        plan,
        RestoreOptions {
            antigravity_closed_confirmed: true,
            backup_root: backup_root.clone(),
            register_projects: false,
        },
    )
    .unwrap();
    assert!(report.verification.package_checksum_valid);
    assert!(report.verification.files_valid);
    assert!(report.verification.sessions_valid);
    assert!(report.verification.summaries_db_valid);
    assert!(report.verification.agyhub_proto_valid);
    assert!(report.verification.path_mapping_valid);
    assert!(report.verification.project_files_valid);
    assert!(report.verification.project_configs_valid);

    // Verify merge preserved existing target data AND imported new data
    let merged_cfg: Value =
        serde_json::from_slice(&fs::read(dst_cfg.join("config.json")).unwrap()).unwrap();
    assert!(merged_cfg["plugins"]["target-only"]["enabled"].as_bool().unwrap());
    assert!(merged_cfg["plugins"]["demo-plugin"]["enabled"].as_bool().unwrap());
    assert_eq!(merged_cfg["userSettings"]["themeMode"], "light");

    let pb_entries =
        parse_agyhub_summaries(&fs::read(dst_agy.join("agyhub_summaries_proto.pb")).unwrap())
            .unwrap();
    assert_eq!(pb_entries.len(), 2);

    // Verify opaque f15 blob inside restored conversation DB is still intact
    let cconn = Connection::open(dst_agy.join("conversations").join(format!("{cid}.db"))).unwrap();
    let tmb_after: Vec<u8> = cconn
        .query_row("SELECT data FROM trajectory_metadata_blob", [], |r| r.get(0))
        .unwrap();
    drop(cconn);
    let fields = parse_wire_fields(&tmb_after).unwrap();
    let expected_opaque: Vec<u8> = [0xFE, 0xFF, 0x06, 0x07].into_iter().cycle().take(40).collect();
    assert_eq!(fields[3].raw_value, expected_opaque);

    // 5. Rollback and verify clean revert!
    let rb = rollback(report.transaction_id).unwrap();
    assert!(rb.success);
    assert!(!dst_agy.join("conversations").join(format!("{cid}.db")).exists());
    let pb_after_rb =
        parse_agyhub_summaries(&fs::read(dst_agy.join("agyhub_summaries_proto.pb")).unwrap())
            .unwrap();
    assert_eq!(pb_after_rb.len(), 1);
    assert_eq!(pb_after_rb[0].0, existing_cid.to_string());
}

#[test]
fn real_local_antigravity_raw_summaries_lossless_rewrite_if_present() {
    let Ok(inv) = discover_antigravity(None) else {
        return;
    };
    let Some(sdb) = inv.summaries_db_path else {
        return;
    };
    let mappings: Vec<(String, String)> = inv
        .projects
        .iter()
        .filter(|p| !p.source_path.is_empty() && !p.is_sidecar_only)
        .map(|p| (p.source_path.clone(), format!("/Users/migrated/Work/{}", p.name)))
        .collect();
    let rw = PathRewriter::new(&mappings, SourceOs::Macos);
    let conn = Connection::open_with_flags(
        sdb,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let mut stmt = conn
        .prepare("SELECT raw_summary FROM conversation_summaries WHERE raw_summary IS NOT NULL")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap();
    let mut count = 0;
    for blob in rows.flatten() {
        let orig_fields = parse_wire_fields(&blob).expect("valid orig protobuf");
        let (out, changed) = rewrite_proto_bytes(&blob, &rw).unwrap();
        let out_fields = parse_wire_fields(&out).expect("valid rewritten protobuf");
        assert_eq!(orig_fields.len(), out_fields.len());
        if changed {
            let (_, changed_again) = rewrite_proto_bytes(&out, &rw).unwrap();
            assert!(!changed_again, "rewrite must be idempotent");
        }
        count += 1;
    }
    assert!(count > 0);
}
