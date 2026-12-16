#!/usr/bin/env python3
"""Dry-run parity harness for the two merged-branch pruners (#635).

The Python pruner (scripts/prune_merged_pr_branches.py) is the incumbent
migration-debt implementation; the Rust pruner (apps/branch-prune, built as
target/release/branch-prune.exe) is its replacement candidate. Before the
weekly cron is switched over, both must agree on the SAME candidate set for
the same repository state over a soak window.

This is a verification-only Python tool (repository language policy: Python
never implements product behaviour). It:

  * runs BOTH pruners in DRY RUN only - it has no code path that can delete a
    branch (neither --apply is ever passed, nor forwarded),
  * parses each tool's "DRY RUN <name> PR <label>" lines into a candidate map,
  * reports set equality, per-tool-only members, and PR-label disagreements,
  * writes a dated JSON report the operator can archive for the soak window.

GITHUB_TOKEN is required for the live mode: the incumbent refuses without
it and unauthenticated list endpoints are heavily rate-limited, which would
skew the comparison.

--fixture-dir switches to OFFLINE replay: the directory must hold captured
pruner stdout as "python.out" and "rust.out" (exactly what the live mode
parses). The same comparison and report pipeline runs with no network, no
token and no Rust binary, so the harness logic itself is verifiable on
machines without credentials. Fixture mode never executes anything.

Usage:
  # build the Rust pruner first:
  cargo build --release -p branch-prune
  set GITHUB_TOKEN=ghp_...
  python tools/verify_branch_prune_parity.py
  python tools/verify_branch_prune_parity.py --json-out reports/prune-parity.json
  python tools/verify_branch_prune_parity.py --fixture-dir path/to/captures
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO = "RyuuzinnRaika/IndustrialRust1710"
# "DRY RUN <name> PR <label>" - label is a PR number or "ancestor-of-main".
CANDIDATE_RE = re.compile(r"^DRY RUN (\S+) PR (\S+)$")
SKIP_RE = re.compile(r"^SKIP \(ancestry API unavailable\): (\S+)")


def run_tool(label: str, argv: list[str], env: dict[str, str]) -> subprocess.CompletedProcess:
    """Run a pruner in dry-run. argv is fixed by the caller; --apply is never
    constructed here, and both tools default to dry-run."""
    proc = subprocess.run(
        argv,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
        timeout=600,
    )
    return proc


def parse_candidates(stdout: str) -> dict[str, str]:
    candidates: dict[str, str] = {}
    for line in stdout.splitlines():
        line = line.strip()
        match = CANDIDATE_RE.match(line)
        if match:
            candidates[match.group(1)] = match.group(2)
    return candidates


def parse_skips(stdout: str) -> list[str]:
    return [m.group(1) for line in stdout.splitlines() if (m := SKIP_RE.match(line.strip()))]


def build_report(
    repo: str,
    py_stdout: str,
    rs_stdout: str,
    source: str,
) -> tuple[dict, bool]:
    """Shared comparison pipeline for the live and fixture replay modes."""
    py_cands = parse_candidates(py_stdout)
    rs_cands = parse_candidates(rs_stdout)
    py_skips = parse_skips(py_stdout)
    rs_skips = parse_skips(rs_stdout)

    only_python = sorted(set(py_cands) - set(rs_cands))
    only_rust = sorted(set(rs_cands) - set(py_cands))
    common = set(py_cands) & set(rs_cands)
    label_diffs = sorted(
        ({"branch": n, "python": py_cands[n], "rust": rs_cands[n]}
         for n in common if py_cands[n] != rs_cands[n]),
        key=lambda d: d["branch"],
    )
    match = not only_python and not only_rust and not label_diffs

    report = {
        "verified_at": datetime.now(timezone.utc).isoformat(),
        "repo": repo,
        "source": source,
        "dry_run_only": True,
        "python_candidate_count": len(py_cands),
        "rust_candidate_count": len(rs_cands),
        "python_skips": py_skips,
        "rust_skips": rs_skips,
        "match": match,
        "only_in_python": only_python,
        "only_in_rust": only_rust,
        "label_disagreements": label_diffs,
    }
    return report, match


def run_fixture(args: argparse.Namespace) -> int:
    """Replay captured pruner stdout through the comparison without any
    network access, token or pruner execution. Never writes branch state."""
    captures = {
        "python": args.fixture_dir / "python.out",
        "rust": args.fixture_dir / "rust.out",
    }
    for label, path in captures.items():
        if not path.is_file():
            print(
                f"ERROR: {label} capture not found: {path}\n"
                "       fixture mode expects python.out and rust.out files "
                "holding each pruner's captured stdout.",
                file=sys.stderr,
            )
            return 2
    outputs = {
        label: path.read_text(encoding="utf-8", errors="replace")
        for label, path in captures.items()
    }
    report, match = build_report(
        args.repo, outputs["python"], outputs["rust"], f"fixture:{args.fixture_dir}"
    )
    print(json.dumps(report, ensure_ascii=False, indent=2))
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8"
        )
    if match:
        print("PARITY: PASS - captured outputs produced the same candidate set")
        return 0
    print("PARITY: FAIL - candidate sets differ (see only_in_* / label_disagreements)")
    return 1


def main(argv: list[str] | None = None) -> int:
    here = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo",
        default=os.environ.get("GITHUB_REPOSITORY", REPO),
        help=f"repository owner/name (both tools hard-pin to {REPO})",
    )
    parser.add_argument(
        "--python-pruner",
        type=Path,
        default=here / "scripts" / "prune_merged_pr_branches.py",
    )
    parser.add_argument(
        "--rust-pruner",
        type=Path,
        default=here / "target" / "release" / (
            "branch-prune.exe" if os.name == "nt" else "branch-prune"
        ),
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        help="also write the parity report here (dated JSON)",
    )
    parser.add_argument(
        "--fixture-dir",
        type=Path,
        help="offline replay of captured pruner stdout (python.out, rust.out); "
        "requires no GITHUB_TOKEN and executes nothing",
    )
    args = parser.parse_args(argv)

    if args.fixture_dir is not None:
        return run_fixture(args)

    if not os.environ.get("GITHUB_TOKEN"):
        print(
            "ERROR: GITHUB_TOKEN must be set; the incumbent pruner refuses "
            "without it and unauthenticated list endpoints are rate-limited.",
            file=sys.stderr,
        )
        return 2
    if args.repo != REPO:
        print(f"ERROR: both pruners are pinned to {REPO}; got {args.repo}", file=sys.stderr)
        return 2
    if not args.python_pruner.is_file():
        print(f"ERROR: python pruner not found: {args.python_pruner}", file=sys.stderr)
        return 2
    if not args.rust_pruner.is_file():
        print(
            f"ERROR: rust pruner not found: {args.rust_pruner}\n"
            "       build it first: cargo build --release -p branch-prune",
            file=sys.stderr,
        )
        return 2

    env = dict(os.environ)
    # Belt and braces: neither tool runs with --apply; drop any inherited
    # override that could flip the Rust pruner into a deleting mode.
    env.pop("BRANCH_PRUNE_APPLY", None)

    py = run_tool(
        "python", [sys.executable, str(args.python_pruner), "--repo", args.repo], env
    )
    rs = run_tool("rust", [str(args.rust_pruner), "--repo", args.repo], env)

    for label, proc in (("python", py), ("rust", rs)):
        if proc.returncode != 0:
            print(
                f"ERROR: {label} pruner exited {proc.returncode}\n{proc.stderr}",
                file=sys.stderr,
            )
            return 3

    report, match = build_report(args.repo, py.stdout, rs.stdout, "live")
    print(json.dumps(report, ensure_ascii=False, indent=2))
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(
            json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8"
        )
    if match:
        print("PARITY: PASS - both pruners produced the same candidate set")
        return 0
    print(
        "PARITY: FAIL - candidate sets differ (see only_in_* / label_disagreements)"
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
