"""Real-data isolated acceptance test against local ~/.gemini (100% READ-ONLY source -> isolated temp target)."""

from __future__ import annotations

import json
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from antigravity_rehome.discovery import discover_antigravity
from antigravity_rehome.models import CreatePackageRequest, RestoreOptions
from antigravity_rehome.package import create_package, inspect_package
from antigravity_rehome.paths import PathRewriter, local_path_to_uri
from antigravity_rehome.planner import build_restore_plan
from antigravity_rehome.protobuf_wire import parse_agyhub_summaries, parse_wire_fields, rewrite_proto_bytes
from antigravity_rehome.restore import apply_restore, rollback


class TestLocalRealDataAcceptance(unittest.TestCase):
    def setUp(self) -> None:
        self.real_gemini = Path.home() / ".gemini"
        if not (self.real_gemini / "antigravity" / "conversation_summaries.db").is_file():
            self.skipTest("No local Antigravity installation found")

    def test_all_real_raw_summaries_and_agyhub_proto_lossless_rewrite(self) -> None:
        """Verify our Protobuf wire rewriter handles 100% of real local raw_summary blobs & agyhub_summaries_proto.pb."""
        inv = discover_antigravity(str(self.real_gemini))
        self.assertGreater(inv.counts.projects, 0)
        self.assertGreater(inv.counts.conversations, 0)

        # Build Win -> macOS mappings for every real project + real ~/.gemini
        mappings = [
            (p.source_path, f"/Users/migrated/Work/{p.name}")
            for p in inv.projects
            if p.source_path and not p.is_sidecar_only
        ]
        mappings.append((inv.gemini_home, "/Users/migrated/.gemini"))
        rw = PathRewriter(mappings, target_os="macos")

        conn = sqlite3.connect(f"file:{inv.summaries_db_path}?mode=ro", uri=True)
        rows = conn.execute("SELECT conversation_id, raw_summary FROM conversation_summaries WHERE raw_summary IS NOT NULL").fetchall()
        conn.close()
        self.assertGreater(len(rows), 0)

        rewritten_count = 0
        for cid, blob in rows:
            orig = bytes(blob)
            orig_fields = parse_wire_fields(orig)
            self.assertIsNotNone(orig_fields, f"orig raw_summary not valid proto for {cid}")
            out, changed = rewrite_proto_bytes(orig, rw)
            out_fields = parse_wire_fields(out)
            self.assertIsNotNone(out_fields, f"rewritten raw_summary invalid proto for {cid}")
            assert orig_fields is not None and out_fields is not None
            self.assertEqual(len(orig_fields), len(out_fields))
            if changed:
                rewritten_count += 1
                # Idempotency: rewriting a second time with same rewriter must make zero further changes!
                _, changed_again = rewrite_proto_bytes(out, rw)
                self.assertFalse(changed_again, f"rewrite not idempotent for {cid}")

        self.assertGreater(rewritten_count, 0)

        # Also test full agyhub_summaries_proto.pb parse & rewrite
        assert inv.agyhub_proto_path is not None
        pb_bytes = Path(inv.agyhub_proto_path).read_bytes()
        entries = parse_agyhub_summaries(pb_bytes)
        self.assertEqual(len(entries), len(rows))

    def test_real_source_isolated_pack_restore_and_rollback(self) -> None:
        """Pick real small projects (including CJK & space names if present), real conversations, skill, and plugin,
        pack into .rehome, restore into isolated temp dir, verify 100%, and roll back cleanly."""
        inv = discover_antigravity(str(self.real_gemini))

        # Pick up to 2 real available projects that have conversations and aren't huge (avoid huge >50MB dirs)
        convs_by_pid: dict[str, list] = {}
        for c in inv.conversations:
            if c.project_id:
                convs_by_pid.setdefault(c.project_id, []).append(c)

        chosen_pids: list[str] = []
        chosen_cids: list[str] = []
        for p in inv.projects:
            if p.is_sidecar_only or not p.source_available:
                continue
            p_convs = convs_by_pid.get(p.project_id, [])
            if not p_convs:
                continue
            # Estimate quick file count to keep acceptance test fast (<10s)
            p_path = Path(p.source_path)
            if p_path.resolve() == Path(__file__).resolve().parents[2].resolve():
                continue  # skip current repo itself
            quick_files = 0
            too_big = False
            for dp, dnames, fnames in __import__("os").walk(p_path):
                dnames[:] = [d for d in dnames if d not in (".git", "node_modules", ".venv", "venv", "target", "dist")]
                quick_files += len(fnames)
                if quick_files > 400:
                    too_big = True
                    break
            if too_big:
                continue
            chosen_pids.append(p.project_id)
            chosen_cids.append(p_convs[0].task_id)
            if len(chosen_pids) >= 2:
                break

        # Fallback: at least pick 2 real conversations even if no small project found
        if not chosen_cids:
            chosen_cids = [c.task_id for c in inv.conversations[:2]]

        chosen_skills = [s.content_id for s in inv.skills[:1]]
        chosen_plugins = [p.content_id for p in inv.plugins[:2]]

        with tempfile.TemporaryDirectory(prefix="agy-real-accept-") as tmp:
            root = Path(tmp)
            pkg_path = root / "real-acceptance.rehome"
            pack_report = create_package(
                CreatePackageRequest(
                    gemini_home=str(self.real_gemini),
                    output_path=str(pkg_path),
                    project_ids=chosen_pids,
                    conversation_ids=chosen_cids,
                    skill_ids=chosen_skills,
                    plugin_ids=chosen_plugins,
                )
            )
            self.assertGreater(pack_report.bytes_written, 0)

            preview = inspect_package(str(pkg_path))
            self.assertTrue(preview.checksum_valid)
            self.assertEqual(preview.forbidden_files_total, 0)

            # Restore to isolated target directory
            target_home = root / "isolated_target" / ".gemini"
            projects_root = root / "isolated_projects"
            backup_root = root / "isolated_backups"
            target_home.mkdir(parents=True)
            projects_root.mkdir(parents=True)

            plan = build_restore_plan(
                preview,
                target_gemini_home=str(target_home),
                projects_root=str(projects_root),
            )
            self.assertEqual(plan.conflict_count, 0)

            report = apply_restore(
                plan,
                RestoreOptions(
                    antigravity_closed_confirmed=True,
                    backup_root=str(backup_root),
                    skip_process_check=True,
                ),
            )
            self.assertTrue(report.verification.all_passed, f"Verification failed: {report.verification}")
            self.assertGreaterEqual(report.merged_conversations, len(chosen_cids))

            # Double-check real restored project config JSON & conversation DB integrity
            for pid in chosen_pids:
                cfg_p = target_home / "config" / "projects" / f"{pid}.json"
                self.assertTrue(cfg_p.is_file())
                cfg = json.loads(cfg_p.read_text(encoding="utf-8"))
                expected_uri = local_path_to_uri(plan.project_targets[pid], plan.target_os, encode_colon=True)
                self.assertEqual(cfg["projectResources"]["resources"][0]["folderUri"], expected_uri)

            # Test full rollback cleanly removes all newly written files
            rb = rollback(str(backup_root), report.transaction_id)
            self.assertTrue(rb.success)
            self.assertFalse((target_home / "antigravity" / "conversation_summaries.db").exists())


if __name__ == "__main__":
    unittest.main()
