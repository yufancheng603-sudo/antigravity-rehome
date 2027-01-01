"""CLI entrypoint for Antigravity ReHome (discover, pack, inspect, plan, restore, rollback)."""

from __future__ import annotations

import argparse
import json
import sys
from dataclasses import asdict
from pathlib import Path

from .discovery import discover_antigravity
from .models import CreatePackageRequest, RehomeError, RestoreOptions
from .package import create_package, inspect_package
from .planner import build_restore_plan
from .restore import apply_restore, rollback


def _print_json(obj: object) -> None:
    print(json.dumps(obj, ensure_ascii=False, indent=2, default=str))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="antigravity-rehome",
        description="Offline Google Antigravity Desktop migration tool (Windows & macOS).",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_disc = sub.add_parser("discover", help="Discover local Antigravity projects, conversations, skills, and plugins.")
    p_disc.add_argument("--gemini-home", default=None, help="Override ~/.gemini directory")

    p_pack = sub.add_parser("pack", help="Create a verified .rehome migration archive.")
    p_pack.add_argument("--gemini-home", default=None, help="Override ~/.gemini directory")
    p_pack.add_argument("--output", required=True, help="Output .rehome file path")
    p_pack.add_argument("--project", action="append", default=[], help="Project ID to include (repeatable)")
    p_pack.add_argument("--conversation", action="append", default=[], help="Conversation ID to include (repeatable)")
    p_pack.add_argument("--skill", action="append", default=[], help="Skill content_id to include (repeatable)")
    p_pack.add_argument("--plugin", action="append", default=[], help="Plugin content_id to include (repeatable)")
    p_pack.add_argument("--all-projects", action="store_true", help="Include all available workspace projects")
    p_pack.add_argument("--all-conversations", action="store_true", help="Include all conversations")
    p_pack.add_argument("--all-skills", action="store_true", help="Include all skills")
    p_pack.add_argument("--all-plugins", action="store_true", help="Include all plugins")
    p_pack.add_argument("--include-mcp", action="store_true", help="Include ~/.gemini/config/mcp_config.json")
    p_pack.add_argument("--include-brain-logs", action="store_true", help="Include brain/.system_generated/logs")
    p_pack.add_argument("--base-package", default=None, help="Existing .rehome package to incrementally update (append-only in-place)")
    p_pack.add_argument("--replace", action="store_true", help="Overwrite existing output file")

    p_insp = sub.add_parser("inspect", help="Verify checksums and inspect a .rehome archive.")
    p_insp.add_argument("package", help="Path to .rehome file")

    p_plan = sub.add_parser("plan", help="Build a restore plan and preview path mappings/conflicts.")
    p_plan.add_argument("package", help="Path to .rehome file")
    p_plan.add_argument("--target-gemini-home", required=True, help="Target ~/.gemini directory")
    p_plan.add_argument("--projects-root", required=True, help="Parent folder for restored projects")
    p_plan.add_argument("--target-os", choices=["windows", "macos"], default=None)
    p_plan.add_argument("--on-conflict", choices=["keep_existing", "use_package"], default=None)

    p_rest = sub.add_parser("restore", help="Apply a verified restore transaction with automatic backup & rollback.")
    p_rest.add_argument("package", help="Path to .rehome file")
    p_rest.add_argument("--target-gemini-home", required=True, help="Target ~/.gemini directory")
    p_rest.add_argument("--projects-root", required=True, help="Parent folder for restored projects")
    p_rest.add_argument("--backup-root", required=True, help="Directory for transactional backups")
    p_rest.add_argument("--target-os", choices=["windows", "macos"], default=None)
    p_rest.add_argument("--on-conflict", choices=["keep_existing", "use_package"], default=None)
    p_rest.add_argument("--confirm-closed", action="store_true", help="Confirm Antigravity is completely closed")
    p_rest.add_argument("--skip-process-check", action="store_true", help="Skip live OS process check (isolated targets)")

    p_rb = sub.add_parser("rollback", help="Roll back a previous restore transaction.")
    p_rb.add_argument("--backup-root", required=True)
    p_rb.add_argument("--transaction-id", required=True)

    args = parser.parse_args(argv)
    try:
        if args.cmd == "discover":
            inv = discover_antigravity(args.gemini_home)
            _print_json(asdict(inv))
        elif args.cmd == "pack":
            inv = discover_antigravity(args.gemini_home)
            pids = list(args.project)
            if args.all_projects:
                pids = [p.project_id for p in inv.projects if p.source_available and not p.is_sidecar_only]
            cids = list(args.conversation)
            if args.all_conversations:
                cids = [c.task_id for c in inv.conversations]
            sids = list(args.skill)
            if args.all_skills:
                sids = [s.content_id for s in inv.skills]
            plids = list(args.plugin)
            if args.all_plugins:
                plids = [p.content_id for p in inv.plugins]
            report = create_package(
                CreatePackageRequest(
                    gemini_home=inv.gemini_home,
                    output_path=args.output,
                    project_ids=pids,
                    conversation_ids=cids,
                    skill_ids=sids,
                    plugin_ids=plids,
                    include_mcp_config=args.include_mcp,
                    include_brain_logs=args.include_brain_logs,
                    replace_existing=args.replace or bool(args.base_package and Path(args.base_package).resolve() == Path(args.output).resolve()),
                    base_package_path=args.base_package,
                )
            )
            _print_json(asdict(report))
        elif args.cmd == "inspect":
            prev = inspect_package(args.package)
            _print_json(asdict(prev))
        elif args.cmd == "plan":
            prev = inspect_package(args.package)
            plan = build_restore_plan(
                prev,
                target_gemini_home=args.target_gemini_home,
                projects_root=args.projects_root,
                target_os=args.target_os,
                conflict_resolution=args.on_conflict,
            )
            _print_json(asdict(plan))
        elif args.cmd == "restore":
            prev = inspect_package(args.package)
            plan = build_restore_plan(
                prev,
                target_gemini_home=args.target_gemini_home,
                projects_root=args.projects_root,
                target_os=args.target_os,
                conflict_resolution=args.on_conflict,
            )
            report = apply_restore(
                plan,
                RestoreOptions(
                    antigravity_closed_confirmed=args.confirm_closed,
                    backup_root=args.backup_root,
                    skip_process_check=args.skip_process_check,
                ),
            )
            _print_json(asdict(report))
        elif args.cmd == "rollback":
            rb = rollback(args.backup_root, args.transaction_id)
            _print_json(asdict(rb))
        return 0
    except RehomeError as err:
        _print_json(err.to_dict())
        return 2


if __name__ == "__main__":
    sys.exit(main())
