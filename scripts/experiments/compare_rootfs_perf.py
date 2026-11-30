#!/usr/bin/env python3
"""Compare the exact same ArgosFS workload on a shared runner."""
from __future__ import annotations

import argparse
import math
import statistics
from pathlib import Path

from render_rootfs_perf_report import read_records

SCENARIO = "argosfs-loop-fuse-default"
METRICS = (
    ("large_write_mib_s", "Sequential write (MiB/s)"),
    ("large_read_mib_s", "Sequential read (MiB/s)"),
    ("small_create_files_s", "Small file create (files/s)"),
    ("small_stat_files_s", "Small file stat (files/s)"),
)
WORKLOAD = ("mode", "file_mib", "small_files", "seed", "iterations")


def samples(records: list[dict]) -> tuple[tuple, list[dict]]:
    environment = [r for r in records if r.get("scenario") == "environment"]
    if len(environment) != 1:
        raise ValueError("expected one benchmark environment record")
    env = environment[0]
    selected = [r for r in records if r.get("scenario") == SCENARIO]
    if not selected or any(r.get("status") != "passed" for r in selected):
        raise ValueError("ArgosFS comparison requires successful samples")
    if sorted(r.get("iteration") for r in selected) != list(range(1, env["iterations"] + 1)):
        raise ValueError("incomplete or duplicated benchmark iterations")
    for row in selected:
        for key in ("mode", "file_mib", "small_files", "seed"):
            if row.get(key) != env.get(key):
                raise ValueError(f"sample/environment mismatch: {key}")
        for key, _ in METRICS:
            value = row.get(key)
            if not isinstance(value, (float, int)) or not math.isfinite(value) or value <= 0:
                raise ValueError(f"invalid sample: {key}")
    return tuple(env.get(key) for key in WORKLOAD), selected


def compare(base: list[dict], candidate: list[dict], base_id: str, candidate_id: str) -> str:
    base_work, base_rows = samples(base)
    candidate_work, candidate_rows = samples(candidate)
    if base_work != candidate_work:
        raise ValueError("benchmark workloads differ")
    lines = [
        "## ArgosFS PR base comparison", "",
        f"Base `{base_id}`; candidate `{candidate_id}`; {len(base_rows)} samples per build.",
        "", "| Metric | Base median | Candidate median | Candidate / base |",
        "|---|---:|---:|---:|",
    ]
    for key, label in METRICS:
        before = statistics.median(r[key] for r in base_rows)
        after = statistics.median(r[key] for r in candidate_rows)
        lines.append(f"| {label} | {before:.2f} | {after:.2f} | {after / before:.3f}x |")
    lines += ["", "Both builds use the same workload and runner, but measurements are sequential, not interleaved. Ratios are diagnostic; no throughput threshold is applied.", ""]
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base_records", type=Path)
    parser.add_argument("candidate_records", type=Path)
    parser.add_argument("--base", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    args.output.write_text(compare(read_records(args.base_records), read_records(args.candidate_records), args.base, args.candidate), encoding="utf-8")


if __name__ == "__main__":
    main()
