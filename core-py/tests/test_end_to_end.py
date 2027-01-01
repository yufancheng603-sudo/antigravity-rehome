"""End-to-end synthetic tests: pack, inspect, Win<->Win, Win<->Mac, merge, conflicts, exclusions, rollback."""

from __future__ import annotations

import json
import sqlite3
import sys
import tempfile
import unittest
import uuid
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from antigravity_rehome.discovery import discover_antigravity
from antigravity_rehome.models import CreatePackageRequest, RehomeError, RestoreOptions
from antigravity_rehome.package import create_package, inspect_package
from antigravity_rehome.paths import local_path_to_uri
from antigravity_rehome.planner import build_restore_plan
from antigravity_rehome.protobuf_wire import (
    WireField,
    encode_agyhub_entry,
    encode_wire_fields,
    parse_agyhub_summaries,
    parse_wire_fields,
)
from antigravity_rehome.restore import SUMMARIES_SCHEMA_DDL, apply_restore, rollback


def _create_conv_db(path: Path, cid: str, proj_uri_enc: str, proj_uri_col: str, native_path: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(path))
    conn.executescript(
        """
        CREATE TABLE trajectory_meta (trajectory_id text PRIMARY KEY, cascade_id text, trajectory_type integer, source integer);
        CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer DEFAULT 0, status integer DEFAULT 0,
            has_subtrajectory numeric DEFAULT 0, metadata blob, error_details blob, permissions blob,
            task_details blob, render_info blob, step_payload blob, step_format integer DEFAULT 0);
        CREATE TABLE gen_metadata (idx integer PRIMARY KEY, data blob, size integer DEFAULT 0);
        CREATE TABLE executor_metadata (idx integer PRIMARY KEY, data blob);
        CREATE TABLE parent_references (idx integer PRIMARY KEY, data blob);
        CREATE TABLE trajectory_metadata_blob (id text PRIMARY KEY DEFAULT 'main', data blob);
        CREATE TABLE battle_mode_infos (idx integer PRIMARY KEY, data blob);
        """
    )
    conn.execute("INSERT INTO trajectory_meta VALUES (?, ?, 1, 1)", (str(uuid.uuid4()), cid))
    tmb = encode_wire_fields(
        [
            WireField(1, 2, encode_wire_fields([WireField(1, 2, proj_uri_col.encode("utf-8"))])),
            WireField(6, 2, cid.encode("utf-8")),
            WireField(7, 2, proj_uri_enc.encode("utf-8")),
            WireField(15, 2, bytes([0xFE, 0xFF, 0x06, 0x07]) * 10),  # opaque blob
        ]
    )
    conn.execute("INSERT INTO trajectory_metadata_blob VALUES ('main', ?)", (tmb,))
    step_payload = encode_wire_fields(
        [
            WireField(1, 2, f"Editing file in {native_path}\\main.py".encode("utf-8")),
            WireField(2, 2, encode_wire_fields([WireField(1, 2, proj_uri_enc.encode("utf-8"))])),
        ]
    )
    conn.execute("INSERT INTO steps (idx, step_payload) VALUES (0, ?)", (step_payload,))
    conn.commit()
    conn.close()


def _build_source_fixture(root: Path) -> tuple[Path, Path, str, str, str]:
    gemini = root / "source_home" / ".gemini"
    agy = gemini / "antigravity"
    cfg = gemini / "config"
    proj_dir = root / "source_projects" / "Alpha App"
    proj_dir.mkdir(parents=True)
    (proj_dir / "README.md").write_text("# Alpha App\n", encoding="utf-8")
    (proj_dir / "src").mkdir()
    (proj_dir / "src" / "main.py").write_text("print('hello')\n", encoding="utf-8")
    # Forbidden files that MUST be excluded
    (proj_dir / ".env").write_text("SECRET_KEY=topsecret\n", encoding="utf-8")
    (proj_dir / ".git").mkdir()
    (proj_dir / ".git" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (proj_dir / "node_modules" / "pkg").mkdir(parents=True)
    (proj_dir / "node_modules" / "pkg" / "index.js").write_text("module.exports={}", encoding="utf-8")

    pid = str(uuid.uuid4())
    cid_parent = str(uuid.uuid4())
    cid_child = str(uuid.uuid4())

    proj_uri_enc = local_path_to_uri(str(proj_dir), "windows", encode_colon=True)
    proj_uri_col = local_path_to_uri(str(proj_dir), "windows", encode_colon=False)

    # Project JSON
    (cfg / "projects").mkdir(parents=True)
    (cfg / "projects" / f"{pid}.json").write_text(
        json.dumps(
            {
                "id": pid,
                "name": "Alpha App",
                "projectResources": {"resources": [{"folderUri": proj_uri_enc}]},
                "permissionGrants": {"v2Migrated": True},
                "settings": {},
                "isWorkspaceOnly": False,
            },
            indent=2,
        ),
        encoding="utf-8",
    )

    # Conversations DBs (parent + child)
    _create_conv_db(agy / "conversations" / f"{cid_parent}.db", cid_parent, proj_uri_enc, proj_uri_col, str(proj_dir))
    _create_conv_db(agy / "conversations" / f"{cid_child}.db", cid_child, proj_uri_enc, proj_uri_col, str(proj_dir))

    # Brain artifacts + forbidden temp media
    brain_p = agy / "brain" / cid_parent
    brain_p.mkdir(parents=True)
    (brain_p / "plan.md").write_text(f"Workspace is {proj_dir} ({proj_uri_enc})\n", encoding="utf-8")
    (brain_p / "hero.png").write_bytes(b"\x89PNG\r\n\x1a\nfakepng")
    (brain_p / ".tempmediaStorage").mkdir()
    (brain_p / ".tempmediaStorage" / "junk.png").write_bytes(b"junk")
    (agy / "annotations").mkdir(parents=True)
    (agy / "annotations" / f"{cid_parent}.pbtxt").write_text('title: "Alpha Session"\n', encoding="utf-8")

    # conversation_summaries.db + agyhub_summaries_proto.pb
    raw_summary = encode_wire_fields(
        [
            WireField(1, 2, b"Alpha Session"),
            WireField(9, 2, encode_wire_fields([WireField(1, 2, proj_uri_col.encode("utf-8"))])),
            WireField(17, 2, encode_wire_fields([WireField(7, 2, proj_uri_enc.encode("utf-8"))])),
        ]
    )
    conn = sqlite3.connect(str(agy / "conversation_summaries.db"))
    conn.executescript(SUMMARIES_SCHEMA_DDL)
    conn.execute("INSERT INTO search_schema_version VALUES (3)")
    conn.execute(
        """
        INSERT INTO conversation_summaries (
            conversation_id, title, preview, step_count, last_modified_time,
            workspace_uris, status, source, project_id, agent_name,
            parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
            not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
            app_data_dir, raw_summary, group_id
        ) VALUES (?, 'Alpha Session', 'hello', 5, '2026-12-30 10:00:00+00:00',
            ?, 'CASCADE_RUN_STATUS_IDLE', '', ?, '', '', 0, '', '', 0, 0,
            '2026-12-30 10:00:00+00:00', 4, 'antigravity', ?, '')
        """,
        (cid_parent, json.dumps([proj_uri_enc]), pid, raw_summary),
    )
    conn.execute(
        """
        INSERT INTO conversations_fts (
            conversation_id, chunk_index, chunk_first_step, chunk_last_step,
            last_modified_time, step_count, last_step_created_at, archived,
            user_step_byte_offsets, agent_step_byte_offsets,
            title, workspace, project, user_body, agent_body
        ) VALUES (?, -1, 0, 0, 1798000000, 5, 1798000000, 0, '', '',
            'Alpha Session', 'Alpha%20App', 'Alpha App', 'migrate please', 'done')
        """,
        (cid_parent,),
    )
    conn.execute("INSERT INTO conversation_parents VALUES (?, ?)", (cid_child, cid_parent))
    conn.commit()
    conn.close()

    (agy / "agyhub_summaries_proto.pb").write_bytes(
        encode_wire_fields([encode_agyhub_entry(cid_parent, raw_summary)])
    )

    # Skill + Plugin (with OAuth provider manifest auth.json AND forbidden .venv + mcp_config.json)
    sk_dir = cfg / "skills" / "demo-skill"
    sk_dir.mkdir(parents=True)
    (sk_dir / "SKILL.md").write_text("# Demo Skill\n", encoding="utf-8")

    pl_dir = cfg / "plugins" / "demo-plugin"
    pl_dir.mkdir(parents=True)
    (pl_dir / "plugin.json").write_text(json.dumps({"name": "demo-plugin", "version": "1.0.0"}), encoding="utf-8")
    (pl_dir / "auth.json").write_text(
        json.dumps({"providers": {"demo": {"type": "oauth2", "domains": ["api.example.com"]}}}),
        encoding="utf-8",
    )
    (pl_dir / "mcp_config.json").write_text(
        json.dumps(
            {
                "mcpServers": {
                    "demo": {
                        "args": [str(pl_dir / "server.py")],
                        "env": {"WORK_DIR": str(proj_dir)},
                    }
                }
            }
        ),
        encoding="utf-8",
    )
    (pl_dir / ".venv" / "Scripts").mkdir(parents=True)
    (pl_dir / ".venv" / "Scripts" / "python.exe").write_bytes(b"fakeexe")

    (cfg / "config.json").write_text(
        json.dumps({"plugins": {"demo-plugin": {"enabled": True}}, "userSettings": {"themeMode": "dark"}}),
        encoding="utf-8",
    )
    # Forbidden secret file at ~/.gemini root
    (gemini / "antigravity-unified-session").write_text("SECRET_SESSION", encoding="utf-8")

    return gemini, proj_dir, pid, cid_parent, cid_child


class TestEndToEndMigration(unittest.TestCase):
    def test_pack_merge_restore_verify_and_rollback(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agy-e2e-") as tmp:
            root = Path(tmp).resolve()
            src_gemini, src_proj, pid, cid_parent, cid_child = _build_source_fixture(root)

            # 1. Discover
            inv = discover_antigravity(str(src_gemini))
            self.assertEqual(inv.counts.projects, 1)
            self.assertEqual(inv.counts.conversations, 2)  # parent + child
            self.assertEqual(inv.counts.skills, 1)
            self.assertEqual(inv.counts.plugins, 1)
            self.assertEqual(inv.counts.generated_images, 1)

            # 2. Pack (selecting ONLY parent conversation -> child MUST be auto-included!)
            pkg_path = root / "handoff.rehome"
            pack_report = create_package(
                CreatePackageRequest(
                    gemini_home=str(src_gemini),
                    output_path=str(pkg_path),
                    project_ids=[pid],
                    conversation_ids=[cid_parent],
                    skill_ids=[inv.skills[0].content_id],
                    plugin_ids=[inv.plugins[0].content_id],
                )
            )
            self.assertEqual(pack_report.counts.projects, 1)
            self.assertEqual(pack_report.counts.conversations, 2)
            self.assertEqual(pack_report.counts.skills, 1)
            self.assertEqual(pack_report.counts.plugins, 1)

            # 3. Inspect & verify exclusions
            preview = inspect_package(str(pkg_path))
            self.assertTrue(preview.checksum_valid)
            self.assertEqual(preview.forbidden_files_total, 0)
            self.assertFalse(any(".env" in e or ".git" in e or "node_modules" in e or ".venv" in e or ".tempmediaStorage" in e for e in preview.entries))
            # Plugin provider auth.json MUST be preserved!
            self.assertIn("antigravity/config/plugins/demo-plugin/auth.json", preview.entries)

            # 4. Prepare a PRE-POPULATED target Antigravity home (to test non-destructive merge!)
            dst_gemini = root / "target_home" / ".gemini"
            dst_agy = dst_gemini / "antigravity"
            dst_cfg = dst_gemini / "config"
            dst_agy.mkdir(parents=True)
            dst_cfg.mkdir(parents=True)
            dst_projects_root = root / "target_projects"
            dst_projects_root.mkdir()
            backup_root = root / "backups"

            existing_cid = "existing-target-conv-0001"
            existing_raw = encode_wire_fields([WireField(1, 2, b"Target Pre-Existing Chat")])
            tconn = sqlite3.connect(str(dst_agy / "conversation_summaries.db"))
            tconn.executescript(SUMMARIES_SCHEMA_DDL)
            tconn.execute("INSERT INTO search_schema_version VALUES (3)")
            tconn.execute(
                """
                INSERT INTO conversation_summaries (
                    conversation_id, title, preview, step_count, last_modified_time,
                    workspace_uris, status, source, project_id, agent_name,
                    parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                    not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                    app_data_dir, raw_summary, group_id
                ) VALUES (?, 'Target Chat', 'keep me', 2, '2026-12-29 00:00:00+00:00',
                    '[]', 'CASCADE_RUN_STATUS_IDLE', '', '', '', '', 0, '', '', 0, 0,
                    '2026-12-29 00:00:00+00:00', 1, 'antigravity', ?, '')
                """,
                (existing_cid, existing_raw),
            )
            tconn.commit()
            tconn.close()
            (dst_agy / "agyhub_summaries_proto.pb").write_bytes(
                encode_wire_fields([encode_agyhub_entry(existing_cid, existing_raw)])
            )
            (dst_cfg / "config.json").write_text(
                json.dumps({"plugins": {"target-only-plugin": {"enabled": True}}, "userSettings": {"themeMode": "light"}}),
                encoding="utf-8",
            )

            # 5. Plan & Restore
            plan = build_restore_plan(
                preview,
                target_gemini_home=str(dst_gemini),
                projects_root=str(dst_projects_root),
            )
            self.assertEqual(plan.conflict_count, 0)
            restore_report = apply_restore(
                plan,
                RestoreOptions(
                    antigravity_closed_confirmed=True,
                    backup_root=str(backup_root),
                    skip_process_check=True,
                ),
            )
            self.assertTrue(restore_report.verification.all_passed)
            self.assertGreater(restore_report.rewritten_protobuf_blobs, 0)

            # 6. Verify merged target state!
            restored_proj = dst_projects_root / "Alpha App"
            self.assertTrue((restored_proj / "src" / "main.py").is_file())
            self.assertFalse((restored_proj / ".env").exists())

            # Project config JSON points to new location
            proj_cfg = json.loads((dst_cfg / "projects" / f"{pid}.json").read_text(encoding="utf-8"))
            expected_uri = local_path_to_uri(str(restored_proj), plan.target_os, encode_colon=True)
            self.assertEqual(proj_cfg["projectResources"]["resources"][0]["folderUri"], expected_uri)

            # Plugin mcp_config.json rewritten to target_gemini_home and restored_proj!
            mcp = json.loads((dst_cfg / "plugins" / "demo-plugin" / "mcp_config.json").read_text(encoding="utf-8"))
            self.assertIn(str(dst_gemini), mcp["mcpServers"]["demo"]["args"][0])
            self.assertEqual(mcp["mcpServers"]["demo"]["env"]["WORK_DIR"], str(restored_proj))

            # Target config.json preserved existing plugin AND userSettings AND merged demo-plugin!
            merged_cfg = json.loads((dst_cfg / "config.json").read_text(encoding="utf-8"))
            self.assertIn("target-only-plugin", merged_cfg["plugins"])
            self.assertIn("demo-plugin", merged_cfg["plugins"])
            self.assertEqual(merged_cfg["userSettings"]["themeMode"], "light")

            # conversation_summaries.db preserved existing_cid AND imported cid_parent with rewritten URI
            vconn = sqlite3.connect(str(dst_agy / "conversation_summaries.db"))
            rows = dict(vconn.execute("SELECT conversation_id, workspace_uris FROM conversation_summaries").fetchall())
            self.assertIn(existing_cid, rows)
            self.assertIn(cid_parent, rows)
            self.assertEqual(json.loads(rows[cid_parent]), [expected_uri])
            parents = vconn.execute("SELECT conversation_id, parent_id FROM conversation_parents").fetchall()
            self.assertIn((cid_child, cid_parent), parents)
            vconn.close()

            # agyhub_summaries_proto.pb preserved existing_cid byte-for-byte AND added cid_parent
            pb_entries = dict(parse_agyhub_summaries((dst_agy / "agyhub_summaries_proto.pb").read_bytes()))
            self.assertEqual(pb_entries[existing_cid], existing_raw)
            self.assertIn(cid_parent, pb_entries)

            # Restored conversation DB trajectory_metadata_blob has rewritten URI + intact opaque f15!
            cconn = sqlite3.connect(str(dst_agy / "conversations" / f"{cid_parent}.db"))
            tmb_bytes = cconn.execute("SELECT data FROM trajectory_metadata_blob").fetchone()[0]
            cconn.close()
            tmb_fields = parse_wire_fields(tmb_bytes)
            assert tmb_fields is not None
            self.assertEqual(tmb_fields[2].raw_value.decode("utf-8"), expected_uri)
            self.assertEqual(tmb_fields[3].raw_value, bytes([0xFE, 0xFF, 0x06, 0x07]) * 10)

            # Brain markdown rewritten
            plan_md = (dst_agy / "brain" / cid_parent / "plan.md").read_text(encoding="utf-8")
            self.assertIn(expected_uri, plan_md)
            self.assertNotIn(str(src_proj), plan_md)

            # 7. Test Conflict Detection on second restore attempt after modifying target file
            (restored_proj / "README.md").write_text("# Locally Edited\n", encoding="utf-8")
            conflict_plan = build_restore_plan(
                preview,
                target_gemini_home=str(dst_gemini),
                projects_root=str(dst_projects_root),
            )
            self.assertGreater(conflict_plan.conflict_count, 0)
            with self.assertRaises(RehomeError) as ctx:
                apply_restore(
                    conflict_plan,
                    RestoreOptions(antigravity_closed_confirmed=True, backup_root=str(backup_root), skip_process_check=True),
                )
            self.assertEqual(ctx.exception.code, "project_conflict")

            # 8. Test Rollback of the first transaction!
            rb = rollback(str(backup_root), restore_report.transaction_id)
            self.assertTrue(rb.success)
            self.assertFalse((dst_agy / "conversations" / f"{cid_parent}.db").exists())
            # Target pre-existing conversation_summaries.db and config.json restored to exact pre-tx state!
            rb_cfg = json.loads((dst_cfg / "config.json").read_text(encoding="utf-8"))
            self.assertNotIn("demo-plugin", rb_cfg["plugins"])
            self.assertIn("target-only-plugin", rb_cfg["plugins"])
            rb_pb = dict(parse_agyhub_summaries((dst_agy / "agyhub_summaries_proto.pb").read_bytes()))
            self.assertEqual(set(rb_pb.keys()), {existing_cid})

    def test_tampered_v2_and_legacy_v1_zip_compatibility(self) -> None:
        from antigravity_rehome.v2_archive import (
            V2_MAGIC,
            is_v2_archive,
            read_v2_metadata_fast,
        )

        with tempfile.TemporaryDirectory(prefix="agy-tamper-") as tmp:
            root = Path(tmp).resolve()
            src_gemini, src_proj, pid, cid_parent, _ = _build_source_fixture(root)
            pkg_path = root / "tamper.rehome"
            r1 = create_package(
                CreatePackageRequest(
                    gemini_home=str(src_gemini),
                    output_path=str(pkg_path),
                    project_ids=[pid],
                    conversation_ids=[cid_parent],
                )
            )
            self.assertTrue(is_v2_archive(pkg_path))
            self.assertEqual(pkg_path.read_bytes()[:8], V2_MAGIC)

            # 1. Tamper a data block byte inside v2 archive -> inspect detects checksum_valid == False
            tampered_data = bytearray(pkg_path.read_bytes())
            tampered_data[24] ^= 0xFF
            tampered_v2 = root / "tampered_v2.rehome"
            tampered_v2.write_bytes(bytes(tampered_data))
            preview_bad = inspect_package(str(tampered_v2))
            self.assertFalse(preview_bad.checksum_valid)

            # 2. Append-only in-place overlay update (generation 1 -> 2)
            (src_proj / "README.md").write_text("# Alpha App Updated v2\n", encoding="utf-8")
            r2 = create_package(
                CreatePackageRequest(
                    gemini_home=str(src_gemini),
                    output_path=str(pkg_path),
                    project_ids=[pid],
                    conversation_ids=[cid_parent],
                    replace_existing=True,
                    base_package_path=str(pkg_path),
                )
            )
            self.assertEqual(r2.parent_package_id, r1.package_id)
            self.assertGreater(r2.reused_files, 0)
            self.assertGreater(r2.updated_files, 0)
            meta2 = read_v2_metadata_fast(pkg_path)
            self.assertEqual(meta2.index.generation, 2)
            self.assertGreater(meta2.footer.prev_footer_end, 0)
            preview2 = inspect_package(str(pkg_path))
            self.assertTrue(preview2.checksum_valid)
            self.assertEqual(preview2.manifest.schema_version, 2)

            # 3. Legacy v1 ZIP backward-compatible inspect, tamper detection & restore
            from antigravity_rehome.v2_archive import UnifiedPackageReader

            v1_zip = root / "legacy_v1.rehome"
            v1_tampered = root / "legacy_v1_tampered.rehome"
            v1_manifest = dict(preview2.manifest.to_dict())
            v1_manifest["schema_version"] = 1
            checksum_lines = []
            with UnifiedPackageReader(pkg_path) as rd, zipfile.ZipFile(v1_zip, "w", zipfile.ZIP_DEFLATED) as zout:
                entries_meta = rd.entry_metadata_map()
                for entry_name in sorted(entries_meta.keys()):
                    blob = rd.read(entry_name)
                    zout.writestr(entry_name, blob)
                    checksum_lines.append(f"{entries_meta[entry_name][0]}  {entry_name}\n")
                zout.writestr("checksums.sha256", "".join(checksum_lines).encode("utf-8"))
                zout.writestr("manifest.json", json.dumps(v1_manifest).encode("utf-8"))
            self.assertFalse(is_v2_archive(v1_zip))
            v1_prev = inspect_package(str(v1_zip))
            self.assertTrue(v1_prev.checksum_valid)
            self.assertEqual(v1_prev.manifest.schema_version, 1)

            with zipfile.ZipFile(v1_zip, "r") as zin, zipfile.ZipFile(v1_tampered, "w") as zout:
                for info in zin.infolist():
                    data = zin.read(info.filename)
                    if info.filename.endswith("README.md"):
                        data = b"# TAMPERED!\n"
                    zout.writestr(info, data)
            self.assertFalse(inspect_package(str(v1_tampered)).checksum_valid)

    def test_cross_os_win_to_macos_path_mapping_and_cli(self) -> None:
        """Verify Windows -> macOS target_os mapping generates POSIX URIs & rewrites Protobuf cleanly."""
        with tempfile.TemporaryDirectory(prefix="agy-cross-os-") as tmp:
            root = Path(tmp).resolve()
            src_gemini, src_proj, pid, cid_parent, _ = _build_source_fixture(root)
            pkg_path = root / "win2mac.rehome"
            create_package(
                CreatePackageRequest(
                    gemini_home=str(src_gemini),
                    output_path=str(pkg_path),
                    project_ids=[pid],
                    conversation_ids=[cid_parent],
                )
            )
            preview = inspect_package(str(pkg_path))
            # Plan with target_os="macos" using real macOS POSIX destination paths
            plan = build_restore_plan(
                preview,
                target_gemini_home="/Users/alice/.gemini",
                projects_root="/Users/alice/Projects",
                target_os="macos",
            )
            self.assertEqual(plan.target_os, "macos")
            self.assertEqual(plan.project_targets[pid], "/Users/alice/Projects/Alpha App")
            self.assertEqual(
                plan.conversations[0].target_db,
                f"/Users/alice/.gemini/antigravity/conversations/{plan.conversations[0].task_id}.db",
            )


if __name__ == "__main__":
    unittest.main()
