use rehome_desktop_lib::core::{
    discovery::discover_antigravity,
    models::{CreatePackageRequest, MigrationProgress, ProgressPhase, RestoreOptions, SourceOs, TargetInventory},
    package::{
        create_package, create_package_replacing_observed, inspect_package,
        match_base_package_observed,
    },
    paths::{local_path_to_uri, PathRewriter},
    planner::build_restore_plan,
    protobuf_wire::{
        encode_agyhub_entry, encode_wire_fields, parse_agyhub_summaries, parse_wire_fields,
        rewrite_proto_bytes, WireField,
    },
    restore::{apply_restore_observed, rollback},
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
    let mut export_events: Vec<MigrationProgress> = Vec::new();
    let pack = create_package_replacing_observed(
        CreatePackageRequest {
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
            base_package_path: None,
        },
        |p| export_events.push(p),
    )
    .unwrap();
    assert!(pack.bytes_written > 0);
    assert_eq!(pack.reused_files, 0);
    assert!(pack.updated_files > 0);
    assert!(export_events.len() >= 3);
    assert_eq!(export_events.last().unwrap().percent, 100);
    assert_eq!(export_events.last().unwrap().remaining_files, 0);
    assert!(export_events
        .iter()
        .any(|e| e.phase == ProgressPhase::Writing && e.total_files > 0));
    assert!(export_events
        .iter()
        .flat_map(|e| e.recent_items.iter())
        .any(|item| item.ends_with("README.md")));
    for pair in export_events.windows(2) {
        assert!(pair[1].percent >= pair[0].percent);
    }

    // Smoke-check non-replacing create_package still fails when target exists
    assert!(create_package(CreatePackageRequest {
        gemini_home: src_gemini.clone(),
        project_ids: vec![pid],
        conversation_ids: vec![cid],
        output_path: pkg_path.clone(),
        source_device_id: Uuid::new_v4(),
        skill_paths: vec![],
        plugin_paths: vec![],
        generated_image_paths: vec![],
        include_mcp_config: false,
        include_brain_logs: false,
        base_package_path: None,
    })
    .is_err());

    // 1b. Incremental in-place overlay update test!
    // Simulate working 10 minutes later: add a new project file, modify README.md, and create a 2nd conversation!
    fs::write(src_proj.join("src").join("new_feature.rs"), "pub fn hi() {}\n").unwrap();
    fs::write(src_proj.join("README.md"), "# Alpha App v2\n").unwrap();
    let cid2 = Uuid::new_v4();
    create_conv_db(
        &src_agy.join("conversations").join(format!("{cid2}.db")),
        cid2,
        &uri_enc,
        &uri_col,
        &proj_norm,
    );
    let raw_summary2 = encode_wire_fields(&[WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: b"Followup Chat 10m Later".to_vec(),
    }]);
    let sconn2 = Connection::open(src_agy.join("conversation_summaries.db")).unwrap();
    sconn2
        .execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
            ) VALUES (?1, 'Followup Chat 10m Later', 'new', 1, '2026-12-30 10:10:00+00:00',
                ?2, 'CASCADE_RUN_STATUS_IDLE', '', ?3, '', '', 0, '', '', 0, 0,
                '2026-12-30 10:10:00+00:00', 1, 'antigravity', ?4, '')",
            params![
                cid2.to_string(),
                serde_json::to_string(&vec![&uri_enc]).unwrap(),
                pid.to_string(),
                raw_summary2
            ],
        )
        .unwrap();
    drop(sconn2);

    let inv2 = discover_antigravity(Some(src_gemini.clone())).unwrap();
    let mut load_base_events: Vec<MigrationProgress> = Vec::new();
    let matched = match_base_package_observed(&pkg_path, &inv2, |p| load_base_events.push(p)).unwrap();
    assert!(load_base_events.len() >= 3);
    assert_eq!(load_base_events.last().unwrap().percent, 100);
    assert_eq!(load_base_events.last().unwrap().remaining_files, 0);
    for pair in load_base_events.windows(2) {
        assert!(pair[1].percent >= pair[0].percent);
    }
    assert_eq!(matched.matched_project_ids, vec![pid]);
    assert_eq!(matched.matched_conversation_ids, vec![cid]);
    assert_eq!(matched.new_conversation_ids, vec![cid2]);
    assert_eq!(matched.matched_plugin_ids.len(), 1);

    let mut overlay_events: Vec<MigrationProgress> = Vec::new();
    let overlay_report = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini.clone(),
            project_ids: vec![pid],
            conversation_ids: vec![cid, cid2],
            output_path: pkg_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: inv2.plugin_paths.clone(),
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: Some(pkg_path.clone()),
        },
        |p| overlay_events.push(p),
    )
    .unwrap();
    assert!(overlay_events.len() >= 4);
    assert_eq!(overlay_events.last().unwrap().percent, 100);
    assert_eq!(overlay_events.last().unwrap().remaining_files, 0);
    assert!(overlay_events
        .iter()
        .flat_map(|e| e.recent_items.iter())
        .any(|item| item.ends_with("new_feature.rs")));
    for pair in overlay_events.windows(2) {
        assert!(pair[1].percent >= pair[0].percent);
    }
    assert_eq!(overlay_report.parent_package_id, Some(pack.package_id));
    // Unchanged src/main.rs, project config, brain/plan.md, and plugin files must be reused raw!
    assert!(overlay_report.reused_files >= 5);
    assert!(overlay_report.updated_files >= 2);
    assert_eq!(overlay_report.counts.conversations, 2);

    // Verify zero leftover .tmp files in package output directory after atomic sibling swap!
    let leftover_tmps: Vec<_> = fs::read_dir(&root_path)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "leftover .tmp files found after atomic swap: {leftover_tmps:?}"
    );

    // 2. Inspect updated single package & verify exclusions + both chats + updated files
    let preview = inspect_package(&pkg_path).unwrap();
    assert!(preview.checksum_valid);
    assert_eq!(preview.forbidden_files_total, 0);
    assert_eq!(preview.manifest.parent_checkpoint, Some(pack.package_id));
    assert!(preview
        .entries
        .iter()
        .any(|e| e.ends_with("src/new_feature.rs")));
    assert!(preview
        .entries
        .iter()
        .any(|e| e == &format!("antigravity/conversations/{cid2}.db")));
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

    let mut import_events: Vec<MigrationProgress> = Vec::new();
    let report = apply_restore_observed(
        plan,
        RestoreOptions {
            antigravity_closed_confirmed: true,
            backup_root: backup_root.clone(),
            register_projects: false,
        },
        |p| import_events.push(p),
    )
    .unwrap();
    assert!(import_events.len() >= 4);
    assert_eq!(import_events.last().unwrap().percent, 100);
    assert_eq!(import_events.last().unwrap().remaining_files, 0);
    assert!(import_events
        .iter()
        .any(|e| e.phase == ProgressPhase::Restoring && e.total_files > 0));
    assert!(import_events
        .iter()
        .flat_map(|e| e.recent_items.iter())
        .any(|item| item.ends_with("README.md")));
    for pair in import_events.windows(2) {
        assert!(pair[1].percent >= pair[0].percent);
    }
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
    assert_eq!(pb_entries.len(), 3);
    assert_eq!(
        fs::read_to_string(dst_projects.join("Alpha App").join("README.md")).unwrap(),
        "# Alpha App v2\n"
    );
    assert!(dst_projects
        .join("Alpha App")
        .join("src")
        .join("new_feature.rs")
        .is_file());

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

#[test]
fn performance_smoke_multi_file_export_overlay_and_restore() {
    use std::time::Instant;

    let root = tempdir().unwrap();
    let root_path = fs::canonicalize(root.path()).unwrap();
    let src_gemini = root_path.join("src_home").join(".gemini");
    let src_agy = src_gemini.join("antigravity");
    let src_cfg = src_gemini.join("config");
    let src_proj = root_path.join("src_projects").join("PerfProj");
    fs::create_dir_all(src_proj.join("src")).unwrap();
    fs::create_dir_all(src_proj.join("assets")).unwrap();

    // Create 200 code files (~1 MB) + 12 MB of pre-compressed-extension media (.png/.mp4)
    let code_body = "export function compute(x: number) { return x * 42; }\n".repeat(100);
    for i in 0..200 {
        fs::write(src_proj.join("src").join(format!("mod_{i:03}.ts")), &code_body).unwrap();
    }
    let pseudo_media: Vec<u8> = (0..(4 * 1024 * 1024_u32))
        .map(|i| ((i.wrapping_mul(2654435761) >> 24) & 0xFF) as u8)
        .collect();
    for i in 0..3 {
        fs::write(
            src_proj.join("assets").join(format!("video_{i}.mp4")),
            &pseudo_media,
        )
        .unwrap();
    }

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

    fs::create_dir_all(src_cfg.join("projects")).unwrap();
    fs::write(
        src_cfg.join("projects").join(format!("{pid}.json")),
        serde_json::to_vec_pretty(&json!({
            "id": pid.to_string(),
            "name": "PerfProj",
            "projectResources": { "resources": [{ "folderUri": uri_enc }] },
            "permissionGrants": { "v2Migrated": true },
            "settings": {},
            "isWorkspaceOnly": false
        }))
        .unwrap(),
    )
    .unwrap();
    create_conv_db(
        &src_agy.join("conversations").join(format!("{cid}.db")),
        cid,
        &uri_enc,
        &uri_col,
        &proj_norm,
    );
    let raw_summary = encode_wire_fields(&[WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: b"Perf Chat".to_vec(),
    }]);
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
            ) VALUES (?1, 'Perf Chat', 'hi', 1, '2026-12-30 10:00:00+00:00',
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

    let pkg_path = root_path.join("perf.rehome");
    let t0 = Instant::now();
    let initial = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini.clone(),
            project_ids: vec![pid],
            conversation_ids: vec![cid],
            output_path: pkg_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: None,
        },
        |_| {},
    )
    .unwrap();
    let export_ms = t0.elapsed().as_millis();

    // Modify just 1 file and run incremental overlay
    fs::write(src_proj.join("src").join("mod_000.ts"), "// updated\n").unwrap();
    let inv = discover_antigravity(Some(src_gemini.clone())).unwrap();
    let t1 = Instant::now();
    let _matched = match_base_package_observed(&pkg_path, &inv, |_| {}).unwrap();
    let load_base_ms = t1.elapsed().as_millis();

    let t2 = Instant::now();
    let overlay = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini.clone(),
            project_ids: vec![pid],
            conversation_ids: vec![cid],
            output_path: pkg_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: Some(pkg_path.clone()),
        },
        |_| {},
    )
    .unwrap();
    let overlay_ms = t2.elapsed().as_millis();
    assert!(overlay.reused_files >= 203);

    // Full merge-restore into clean target
    let dst_gemini = root_path.join("dst_home").join(".gemini");
    let dst_projects = root_path.join("dst_projects");
    let backup_root = root_path.join("backups");
    fs::create_dir_all(&dst_gemini).unwrap();
    fs::create_dir_all(&dst_projects).unwrap();
    let preview = inspect_package(&pkg_path).unwrap();
    let plan = build_restore_plan(
        &preview,
        &TargetInventory {
            gemini_home: dst_gemini,
            target_os: src_os,
            target_arch: std::env::consts::ARCH.to_owned(),
            counts: Default::default(),
            projects: vec![],
            conversations: vec![],
        },
        &dst_projects,
    )
    .unwrap();
    let t3 = Instant::now();
    let restored = apply_restore_observed(
        plan,
        RestoreOptions {
            antigravity_closed_confirmed: true,
            backup_root,
            register_projects: false,
        },
        |_| {},
    )
    .unwrap();
    let restore_ms = t3.elapsed().as_millis();
    assert!(restored.verification.files_valid);
    assert!(restored.verification.project_files_valid);
    assert_eq!(initial.counts.project_files, 203);
    println!(
        "PERF_BENCH (203 files / ~13 MB): export={}ms load_base={}ms overlay={}ms (reused={}) restore={}ms",
        export_ms, load_base_ms, overlay_ms, overlay.reused_files, restore_ms
    );
}

#[test]
fn v2_apng_pixel_exact_media_cas_and_legacy_v1_zip_compat() {
    use rehome_desktop_lib::core::v2_archive::{
        is_v2_archive, read_v2_metadata_fast, V2_MAGIC,
    };
    use std::io::Write as _;

    let root = tempdir().unwrap();
    let root_path = fs::canonicalize(root.path()).unwrap();
    let src_gemini = root_path.join("src_home").join(".gemini");
    let src_agy = src_gemini.join("antigravity");
    let src_cfg = src_gemini.join("config");
    let src_proj = root_path.join("src_projects").join("MediaProj");
    fs::create_dir_all(&src_proj).unwrap();
    fs::write(src_proj.join("README.md"), "# Media Project\n").unwrap();

    // Generate a real 128x128 RGBA PNG with gradients (ensuring > 4096 bytes so media_cas triggers!)
    let mut img = image::RgbaImage::new(128, 128);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let r = ((x * 7 + y * 3) ^ (x.wrapping_mul(y))) as u8;
        let g = ((x * 5 + y * 11) ^ ((x + 13).wrapping_mul(y + 7))) as u8;
        let b = ((x * 13 + y * 2) ^ ((x ^ y).wrapping_mul(17))) as u8;
        let a = if (x + y) % 5 == 0 { 200 } else { 255 };
        *px = image::Rgba([r, g, b, a]);
    }
    let mut png_bytes = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
    assert!(png_bytes.len() >= 4096, "test PNG must exceed 4KB media_cas threshold");

    // Put a copy in user project (MUST stay bit-for-bit identical on restore!)
    fs::write(src_proj.join("logo.png"), &png_bytes).unwrap();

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

    fs::create_dir_all(src_cfg.join("projects")).unwrap();
    fs::write(
        src_cfg.join("projects").join(format!("{pid}.json")),
        serde_json::to_vec_pretty(&json!({
            "id": pid.to_string(),
            "name": "MediaProj",
            "projectResources": { "resources": [{ "folderUri": uri_enc }] },
            "permissionGrants": { "v2Migrated": true },
            "settings": {},
            "isWorkspaceOnly": false
        }))
        .unwrap(),
    )
    .unwrap();

    // Put the SAME PNG inside brain/<cid>/poster.png AND twice inside conversations/<cid>.db steps!
    let brain_dir = src_agy.join("brain").join(cid.to_string());
    fs::create_dir_all(&brain_dir).unwrap();
    fs::write(brain_dir.join("poster.png"), &png_bytes).unwrap();

    let db_path = src_agy.join("conversations").join(format!("{cid}.db"));
    create_conv_db(&db_path, cid, &uri_enc, &uri_col, &proj_norm);
    {
        let conn = Connection::open(&db_path).unwrap();
        let step_with_png = encode_wire_fields(&[
            WireField {
                field_num: 1,
                wire_type: 2,
                raw_value: format!("Screenshot from {proj_norm}").into_bytes(),
            },
            WireField {
                field_num: 2,
                wire_type: 2,
                raw_value: png_bytes.clone(),
            },
        ]);
        conn.execute(
            "INSERT INTO steps (idx, step_payload) VALUES (1, ?1), (2, ?1)",
            params![step_with_png],
        )
        .unwrap();
    }

    let raw_summary = encode_wire_fields(&[WireField {
        field_num: 1,
        wire_type: 2,
        raw_value: b"Media Chat".to_vec(),
    }]);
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
            ) VALUES (?1, 'Media Chat', 'img', 3, '2026-12-30 10:00:00+00:00',
                ?2, 'CASCADE_RUN_STATUS_IDLE', '', ?3, '', '', 0, '', '', 0, 0,
                '2026-12-30 10:00:00+00:00', 2, 'antigravity', ?4, '')",
            params![
                cid.to_string(),
                serde_json::to_string(&vec![&uri_enc]).unwrap(),
                pid.to_string(),
                raw_summary
            ],
        )
        .unwrap();
    drop(sconn);

    // 1. Pack into v2 (`ARH2`)
    let pkg_path = root_path.join("media_v2.rehome");
    let r1 = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini.clone(),
            project_ids: vec![pid],
            conversation_ids: vec![cid],
            output_path: pkg_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: None,
        },
        |_| {},
    )
    .unwrap();
    assert!(is_v2_archive(&pkg_path).unwrap());
    assert_eq!(&fs::read(&pkg_path).unwrap()[..8], V2_MAGIC);

    let meta1 = read_v2_metadata_fast(&pkg_path).unwrap();
    assert_eq!(meta1.index.generation, 1);
    assert_eq!(meta1.index.manifest.schema_version, 2);

    // Verify brain/poster.png and media_cas/*.png were CAS-deduplicated to the EXACT same (block_id, offset)
    let brain_entry = meta1
        .index
        .entries
        .iter()
        .find(|e| e.path.ends_with("/poster.png"))
        .unwrap();
    let cas_entry = meta1
        .index
        .entries
        .iter()
        .find(|e| e.path.starts_with("antigravity/metadata/media_cas/") && e.path.ends_with(".png"))
        .unwrap();
    assert!(brain_entry.unpacked_png);
    assert!(cas_entry.unpacked_png);
    assert_eq!(brain_entry.block_id, cas_entry.block_id);
    assert_eq!(brain_entry.offset_in_block, cas_entry.offset_in_block);

    // Verify user project logo.png was NOT APNG-transformed (must stay bit-for-bit raw!)
    let proj_logo_entry = meta1
        .index
        .entries
        .iter()
        .find(|e| e.path.ends_with("/files/logo.png"))
        .unwrap();
    assert!(!proj_logo_entry.unpacked_png);

    // 2. Append-only in-place overlay update -> generation 2 with prev_footer_end > 0
    fs::write(src_proj.join("README.md"), "# Media Project Gen 2\n").unwrap();
    let r2 = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini.clone(),
            project_ids: vec![pid],
            conversation_ids: vec![cid],
            output_path: pkg_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: Some(pkg_path.clone()),
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(r2.parent_package_id, Some(r1.package_id));
    let meta2 = read_v2_metadata_fast(&pkg_path).unwrap();
    assert_eq!(meta2.index.generation, 2);
    assert!(meta2.footer.prev_footer_end > 0);

    // 3. Tamper detection on v2 block
    let mut tampered = fs::read(&pkg_path).unwrap();
    tampered[24] ^= 0xFF;
    let tampered_path = root_path.join("tampered_v2.rehome");
    fs::write(&tampered_path, &tampered).unwrap();
    assert!(!inspect_package(&tampered_path).unwrap().checksum_valid);

    // 4. Full restore & pixel-exact verification on BOTH brain/poster.png AND re-inlined DB PNGs!
    let dst_gemini = root_path.join("dst_home").join(".gemini");
    let dst_projects = root_path.join("dst_projects");
    let backup_root = root_path.join("backups");
    fs::create_dir_all(&dst_gemini).unwrap();
    fs::create_dir_all(&dst_projects).unwrap();

    let preview = inspect_package(&pkg_path).unwrap();
    assert!(preview.checksum_valid);
    let plan = build_restore_plan(
        &preview,
        &TargetInventory {
            gemini_home: dst_gemini.clone(),
            target_os: src_os,
            target_arch: std::env::consts::ARCH.to_owned(),
            counts: Default::default(),
            projects: vec![],
            conversations: vec![],
        },
        &dst_projects,
    )
    .unwrap();
    let restored = apply_restore_observed(
        plan,
        RestoreOptions {
            antigravity_closed_confirmed: true,
            backup_root: backup_root.clone(),
            register_projects: false,
        },
        |_| {},
    )
    .unwrap();
    assert!(restored.verification.files_valid);
    assert!(restored.verification.sessions_valid);
    assert!(restored.verification.project_files_valid);

    // Project logo.png MUST be byte-for-byte identical!
    assert_eq!(
        fs::read(dst_projects.join("MediaProj").join("logo.png")).unwrap(),
        png_bytes
    );
    // Brain poster.png MUST decode to 100% identical RGBA pixels!
    let restored_brain_px = image::open(
        dst_gemini
            .join("antigravity")
            .join("brain")
            .join(cid.to_string())
            .join("poster.png"),
    )
    .unwrap()
    .to_rgba8();
    assert_eq!(restored_brain_px.dimensions(), img.dimensions());
    assert_eq!(restored_brain_px.as_raw(), img.as_raw());

    // Restored DB steps 1 & 2 MUST have re-inlined pixel-exact PNGs with ZERO leftover ARH2REF!
    let rconn =
        Connection::open(dst_gemini.join("antigravity").join("conversations").join(format!("{cid}.db")))
            .unwrap();
    let step1_blob: Vec<u8> = rconn
        .query_row("SELECT step_payload FROM steps WHERE idx = 1", [], |r| r.get(0))
        .unwrap();
    drop(rconn);
    let step_fields = parse_wire_fields(&step1_blob).unwrap();
    let reinlined_png = &step_fields[1].raw_value;
    let reinlined_px = image::load_from_memory(reinlined_png).unwrap().to_rgba8();
    assert_eq!(reinlined_px.dimensions(), img.dimensions());
    assert_eq!(reinlined_px.as_raw(), img.as_raw());

    // 5. Legacy v1 ZIP backward-compatibility test (inspect + restore + v1->v2 overlay upgrade!)
    let v1_zip_path = root_path.join("legacy_v1.rehome");
    {
        let mut v1_manifest = preview.manifest.clone();
        v1_manifest.schema_version = 1;
        let file = fs::File::create(&v1_zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut reader = rehome_desktop_lib::core::v2_archive::V2EntryReader::open(&pkg_path).unwrap();
        let mut checksums = String::new();
        for entry_path in &preview.entries {
            if entry_path.starts_with("antigravity/metadata/media_cas/") {
                continue;
            }
            let bytes = if entry_path == &format!("antigravity/conversations/{cid}.db") {
                fs::read(&db_path).unwrap()
            } else {
                reader.read_optional(entry_path).unwrap().unwrap()
            };
            use sha2::{Digest, Sha256};
            let digest = format!("{:x}", Sha256::digest(&bytes));
            checksums.push_str(&format!("{digest}  {entry_path}\n"));
            zw.start_file(entry_path, opts).unwrap();
            zw.write_all(&bytes).unwrap();
        }
        zw.start_file("checksums.sha256", opts).unwrap();
        zw.write_all(checksums.as_bytes()).unwrap();
        zw.start_file("manifest.json", opts).unwrap();
        zw.write_all(&serde_json::to_vec(&v1_manifest).unwrap()).unwrap();
        zw.finish().unwrap();
    }
    assert!(!is_v2_archive(&v1_zip_path).unwrap());
    let v1_prev = inspect_package(&v1_zip_path).unwrap();
    assert!(v1_prev.checksum_valid);
    assert_eq!(v1_prev.manifest.schema_version, 1);

    let dst_v1_gemini = root_path.join("dst_v1_home").join(".gemini");
    let dst_v1_projects = root_path.join("dst_v1_projects");
    fs::create_dir_all(&dst_v1_gemini).unwrap();
    fs::create_dir_all(&dst_v1_projects).unwrap();
    let v1_plan = build_restore_plan(
        &v1_prev,
        &TargetInventory {
            gemini_home: dst_v1_gemini,
            target_os: src_os,
            target_arch: std::env::consts::ARCH.to_owned(),
            counts: Default::default(),
            projects: vec![],
            conversations: vec![],
        },
        &dst_v1_projects,
    )
    .unwrap();
    let v1_restored = apply_restore_observed(
        v1_plan,
        RestoreOptions {
            antigravity_closed_confirmed: true,
            backup_root,
            register_projects: false,
        },
        |_| {},
    )
    .unwrap();
    assert!(v1_restored.verification.files_valid);
    assert!(v1_restored.verification.sessions_valid);
    assert_eq!(
        fs::read_to_string(dst_v1_projects.join("MediaProj").join("README.md")).unwrap(),
        "# Media Project Gen 2\n"
    );

    // Upgrade legacy v1 ZIP -> v2 ARH2 in place via overlay!
    let upgraded = create_package_replacing_observed(
        CreatePackageRequest {
            gemini_home: src_gemini,
            project_ids: vec![pid],
            conversation_ids: vec![cid],
            output_path: v1_zip_path.clone(),
            source_device_id: Uuid::new_v4(),
            skill_paths: vec![],
            plugin_paths: vec![],
            generated_image_paths: vec![],
            include_mcp_config: false,
            include_brain_logs: false,
            base_package_path: Some(v1_zip_path.clone()),
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(upgraded.parent_package_id, Some(v1_prev.manifest.package_id));
    assert!(is_v2_archive(&v1_zip_path).unwrap());
}
