#!/usr/bin/env python3
"""Render repeated rootfs microbenchmarks as Markdown and CSV."""

from __future__ import annotations

import argparse
import csv
import json
import statistics
from collections import defaultdict
from pathlib import Path
from typing import Any
from perf_topologies import CASES, GROUPS, group, baseline as baseline_name

METRICS = (
    ("large_write_mib_s", "Large write", "MiB/s"),
    ("large_read_mib_s", "Large read", "MiB/s"),
    ("small_create_files_s", "Small create", "files/s"),
    ("small_stat_files_s", "Small stat", "files/s"),
)
EXTRA_METRICS = (
    ("random_write_iops", "4 KiB random write", "IOPS"),
    ("random_read_iops", "4 KiB random read", "IOPS"),
    ("parallel_create_files_s", "4-worker create", "files/s"),
    ("small_delete_files_s", "Small delete", "files/s"),
)
ALL_METRICS = METRICS + EXTRA_METRICS
SCENARIO_ORDER = (
    "argosfs-loop-fuse-default",
    "argosfs-loop-fuse-strict",
    "argosfs-loop-fuse-deferred",
    "argosfs-loop-fuse-batched",
    "ext4-loop",
    "xfs-loop",
    "btrfs-loop",
    "f2fs-loop",
    "zfs-pool",
    "host-directory",
)
SCENARIO_LABELS = {
    "argosfs-loop-fuse-default": "ArgosFS default (bounded group commit)",
    "argosfs-loop-fuse-strict": "ArgosFS strict",
    "argosfs-loop-fuse-deferred": "ArgosFS deferred journal",
    "argosfs-loop-fuse-batched": "ArgosFS batched metadata/data",
    "ext4-loop": "ext4 loop baseline",
    "xfs-loop": "XFS loop baseline",
    "btrfs-loop": "Btrfs loop baseline",
    "f2fs-loop": "F2FS loop baseline",
    "zfs-pool": "OpenZFS file-vdev pool",
    "host-directory": "Runner host filesystem",
}


def read_records(path: Path) -> list[dict[str, Any]]:
    return [
        json.loads(line)
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def median(values: list[float]) -> float:
    return statistics.median(values) if values else 0.0


def variation(values: list[float]) -> float:
    if len(values) < 2:
        return 0.0
    mean = statistics.fmean(values)
    return statistics.stdev(values) / mean * 100.0 if mean else 0.0


def format_value(value: float) -> str:
    if value >= 1000:
        return f"{value:,.0f}"
    if value >= 100:
        return f"{value:,.1f}"
    return f"{value:,.2f}"


def format_ratio(value: float, baseline: float) -> str:
    if not baseline:
        return "n/a"
    ratio = value / baseline
    if ratio < 0.01:
        return f"{ratio:.4f}x"
    if ratio < 0.1:
        return f"{ratio:.3f}x"
    return f"{ratio:.2f}x"


def ordered_scenarios(scenarios: set[str]) -> list[str]:
    known = [scenario for scenario in SCENARIO_ORDER if scenario in scenarios]
    return known + [name for name in CASES if name in scenarios] + sorted(scenarios.difference(known).difference(CASES))


def measured_scenarios(records: list[dict[str, Any]]) -> list[str]:
    observed = {str(record["scenario"]) for record in records
                if record.get("status") != "info"}
    planned = {name for record in records if record.get("scenario") == "plan"
               for name in record.get("requested", [])}
    return ordered_scenarios(observed | planned)


def sample_status(records: list[dict[str, Any]], scenario: str) -> str:
    statuses = [
        record.get("status", "unknown") for record in records
        if record.get("scenario") == scenario
    ]
    expected = next((record.get("iterations") for record in records
                     if record.get("scenario") == "environment"), None)
    if expected and len(statuses) < expected:
        return "partial" if statuses else "missing"
    if statuses and all(status == "passed" for status in statuses):
        return "passed"
    if statuses and all(status == "skipped" for status in statuses):
        return "skipped"
    if "failed" in statuses:
        return "failed" if "passed" not in statuses else "partial"
    return "partial" if "passed" in statuses else "missing"


def render_markdown(
    records: list[dict[str, Any]],
    aggregates: dict[str, dict[str, list[float]]],
    output: Path,
    commit: str,
) -> None:
    environment = next(
        (record for record in records if record.get("scenario") == "environment"), {}
    )
    scenarios = measured_scenarios(records)
    mode = environment.get("mode", "unknown")
    iterations = environment.get("iterations", 0)
    lines = [
        "# ArgosFS performance report", "",
        f"- Commit: `{commit or 'unknown'}`",
        f"- Mode: **{mode}** · {iterations} requested repetitions",
        f"- Workload: {environment.get('file_mib', 'unknown')} MiB sequential file; "
        f"{environment.get('small_files', 'unknown')} small files",
        f"- Runner: `{environment.get('platform', 'unknown')}` · "
        f"{environment.get('cpu_count', 'unknown')} logical CPUs",
        f"- CPU model: {environment.get('cpu_model', 'unknown')}",
        "",
        "Median throughput; higher is better. Parentheses show the ratio to ext4 "
        "with the **same protection class** (md RAID for multi-device cases). "
        "If that baseline is unavailable, no ratio is shown. "
        "See the CPU model before comparing different CI runs.",
        "",
        "## Overview", "",
        "| Topology | ArgosFS layout | Write (MiB/s) | Read (MiB/s) | Create (files/s) | Stat (files/s) |",
        "|---|---|---:|---:|---:|---:|",
    ]

    def label(name):
        if name in CASES:
            case = CASES[name]
            fs = {"argosfs": "ArgosFS", "zfs": "OpenZFS", "btrfs": "Btrfs",
                  "bcachefs": "bcachefs", "ext4-md": "ext4 + md", "xfs-md": "XFS + md"}[case.fs]
            return f"{fs} ({case.layout})"
        return SCENARIO_LABELS.get(name, name)

    def cell(name, metric, unit, ratio=True):
        samples = aggregates[name][metric]
        if not samples:
            return "n/a"
        value = median(samples)
        base = aggregates[baseline_name(name)][metric]
        suffix = f" ({format_ratio(value, median(base))})" if ratio and base else ""
        return f"{format_value(value)} {unit}{suffix}"

    for topology, heading in GROUPS.items():
        names = [name for name in scenarios if group(name) == topology]
        if not names:
            continue
        argos = next((name for name in names if name == "argosfs-loop-fuse-default"
                      or name in CASES and CASES[name].fs == "argosfs"), None)
        cells = [heading, label(argos) if argos else "Not applicable"]
        cells.extend(cell(argos, metric, unit) if argos else "—" for metric, _, unit in METRICS)
        lines.append("| " + " | ".join(cells) + " |")

    for topology, heading in GROUPS.items():
        names = [name for name in scenarios if group(name) == topology]
        if not names:
            continue
        lines.extend(["", f"## {heading}", "",
                      "| Filesystem / layout | Status | Samples | Large write | Large read | Small create | Small stat |",
                      "|---|---|---:|---:|---:|---:|---:|"])
        for name in names:
            cells = [label(name), sample_status(records, name),
                     str(len(aggregates[name][METRICS[0][0]]))]
            cells.extend(cell(name, metric, unit) for metric, _, unit in METRICS)
            lines.append("| " + " | ".join(cells) + " |")
        if any(aggregates[name][metric] for name in names for metric, _, _ in EXTRA_METRICS):
            lines.extend(["", "<details><summary>Random I/O, concurrent creation and deletion</summary>", "",
                          "| Filesystem / layout | 4 KiB write | 4 KiB read | 4-worker create | Delete |",
                          "|---|---:|---:|---:|---:|"])
            for name in names:
                lines.append("| " + " | ".join([label(name), *(cell(name, metric, unit)
                             for metric, _, unit in EXTRA_METRICS)]) + " |")
            lines.extend(["", "</details>"])
        lines.extend(["", "<details><summary>Sample variability (CV)</summary>", "",
                      "| Filesystem / layout | " + " | ".join(title for _, title, _ in ALL_METRICS) + " |",
                      "|---|" + "---:|" * len(ALL_METRICS)])
        for name in names:
            lines.append("| " + " | ".join([label(name), *(
                f"{variation(aggregates[name][metric]):.1f}%" if len(aggregates[name][metric]) > 1 else "n/a"
                for metric, _, _ in ALL_METRICS)]) + " |")
        lines.extend(["", "</details>"])

    incomplete = [record for record in records if record.get("status") not in {"passed", "info"}]
    missing = [name for name in scenarios if sample_status(records, name) in ("partial", "missing")]
    if incomplete or missing:
        lines.extend(["", "## Incomplete samples", ""])
        for name in missing:
            lines.append(f"- `{name}`: missing or incomplete repetitions")
        for record in incomplete:
            reason = str(record.get("reason", "no reason")).replace("\n", " ")
            lines.append(f"- Iteration {record.get('iteration', '?')}, `{record.get('scenario')}`: "
                         f"{record.get('status')} — {reason}")
    lines.extend(["", "## Interpretation limits", "",
        "- All devices are disposable files on the same runner storage; this measures software overhead, not physical-disk scaling.",
        "- ArgosFS uses FUSE; native drivers have different caching and metadata policies. ZFS compression is off; Btrfs RAID5/6 uses mirrored metadata. Bcachefs replica allocation is not fixed striping.",
        "- The four-device two-copy group is distinct from 2+2 erasure coding; ArgosFS has no equivalent two-copy placement policy here.",
        "- Sequential and random reads are warm/buffered; writes include a final fsync, small-file creation/deletion does not. Random I/O is 4 KiB, queue depth 1; concurrent creation uses four workers.",
        "- RAID parity/mirror groups compare nominal data redundancy, not identical crash semantics. md arrays are initialized with assume-clean on new zero-filled images.",
        "- Hosted runner hardware varies. Results are diagnostic, not regression gates.",
        ""])
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text("\n".join(lines), encoding="utf-8")


def render_csv(
    records: list[dict[str, Any]],
    aggregates: dict[str, dict[str, list[float]]],
    output: Path,
) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("w", encoding="utf-8", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["scenario", "status", "samples", "topology", "baseline",
                         *(column for metric, _, _ in ALL_METRICS for column in (
                             f"{metric}_median", f"{metric}_vs_ext4",
                             f"{metric}_cv_percent", f"{metric}_vs_topology_baseline"))])
        for scenario in measured_scenarios(records):
            baseline = baseline_name(scenario)
            row = [scenario, sample_status(records, scenario),
                   len(aggregates[scenario][METRICS[0][0]]), group(scenario), baseline]
            for metric, _, _ in ALL_METRICS:
                samples = aggregates[scenario][metric]
                value = median(samples)
                base = median(aggregates[baseline][metric])
                ratio = value / base if samples and base else ""
                row.extend([value if samples else "", ratio if group(scenario) == "single" else "",
                            variation(samples) if len(samples) > 1 else "", ratio])
            writer.writerow(row)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("input", type=Path)
    parser.add_argument("--markdown", type=Path, required=True)
    parser.add_argument("--csv", type=Path, required=True)
    parser.add_argument("--commit", default="")
    args = parser.parse_args()

    records = read_records(args.input)
    aggregates: dict[str, dict[str, list[float]]] = defaultdict(
        lambda: defaultdict(list)
    )
    for record in records:
        if record.get("status") != "passed":
            continue
        scenario = str(record.get("scenario", "unknown"))
        for metric, _, _ in ALL_METRICS:
            if metric in record:
                aggregates[scenario][metric].append(float(record[metric]))

    render_markdown(records, aggregates, args.markdown, args.commit)
    render_csv(records, aggregates, args.csv)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
