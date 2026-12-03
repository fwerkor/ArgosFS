"""Test topology semantics, resource cleanup and historical reporting."""
from collections import defaultdict
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import perf_topologies as topology
import render_rootfs_perf_report as report
import run_multi_perf as multi
import run_rootfs_perf as runner


class MultiPerfTests(unittest.TestCase):
    def test_profiles_and_redundancy_classes(self):
        quick, full = topology.selected("quick"), topology.selected("full")
        self.assertTrue(set(quick) < set(full))
        self.assertIn("zfs-pool", quick)
        self.assertIn("argosfs-mirror2", quick)
        self.assertIn("argosfs-parity6", quick)
        self.assertEqual(len(quick), 42)
        self.assertEqual(len(full), 118)
        self.assertEqual(sum(name.startswith("argosfs-") for name in full), 28)
        self.assertEqual(sum(name.startswith("argosfs-") for name in quick), 8)
        self.assertFalse(any("copies4" in name for name in full))
        self.assertIn("argosfs-parity16-4", full)
        self.assertEqual(topology.baseline("argosfs-parity16-3"), "zfs-parity16-3")
        self.assertEqual(topology.baseline("argosfs-parity16-4"), "")
        self.assertEqual(topology.CASES["argosfs-parity6"].k, 4)
        self.assertEqual(topology.CASES["argosfs-parity6"].m, 2)
        self.assertNotIn("argosfs-copies4", full)
        for case in topology.CASES.values():
            if case.fs == "argosfs":
                self.assertEqual(case.k + case.m, case.disks)
            baseline = topology.baseline(case.name)
            if baseline:
                self.assertIn(baseline, full)
                self.assertEqual(topology.group(baseline), case.topology)
            else:
                self.assertEqual(case.fs, "argosfs")
                self.assertEqual(case.m, 4)

    def test_missing_zfs_tool_is_explicit_skip(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            out = root / "out.jsonl"
            with patch.object(runner, "command", return_value=None):
                multi.measure(runner, topology.CASES["zfs-mirror2"],
                              out, "quick", root, 16, 256)
            record = json.loads(out.read_text())
            self.assertEqual(record["status"], "skipped")
            self.assertIn("zpool", record["reason"])

    def test_btrfs_raid6_uses_mirrored_metadata_and_cleans_loop_devices(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            out = root / "out.jsonl"
            calls = []
            attached = 0
            mounted = False

            def fake_run(cmd, check=True):
                nonlocal attached, mounted
                calls.append(cmd)
                stdout = ""
                code = 0
                if cmd[:3] == ["losetup", "--find", "--show"]:
                    attached += 1
                    stdout = f"/dev/loop{attached}"
                if cmd[0] == "mount":
                    mounted = True
                if cmd[0] == "mountpoint":
                    code = 0 if mounted else 1
                return subprocess.CompletedProcess(cmd, code, stdout, "")

            def fake_unmount(_root):
                nonlocal mounted
                mounted = False

            with patch.object(runner, "command", return_value="/usr/bin/tool"), \
                    patch.object(runner, "privileged", side_effect=lambda cmd: cmd), \
                    patch.object(runner, "run", side_effect=fake_run), \
                    patch.object(runner, "unmount", side_effect=fake_unmount), \
                    patch.object(runner, "workload", side_effect=OSError("test failure")):
                multi.measure(runner, topology.CASES["btrfs-parity6"],
                              out, "quick", root, 16, 256)
            self.assertEqual(json.loads(out.read_text())["status"], "failed")
            self.assertIn(["mkfs.btrfs", "-f", "-q", "-d", "raid6", "-m", "raid1c3",
                           *[f"/dev/loop{i}" for i in range(1, 7)]], calls)
            self.assertEqual(sum(cmd[:2] == ["losetup", "-d"] for cmd in calls), 6)

    def test_report_never_uses_single_ext4_for_parity(self):
        names = ["ext4-loop", "argosfs-parity4", "ext4-md-parity4", "zfs-parity4"]
        records = [{"scenario": "environment", "status": "info", "iterations": 1},
                   {"scenario": "plan", "status": "info", "requested": names}]
        aggs = defaultdict(lambda: defaultdict(list))
        for name, value in zip(names, [1000, 100, 200]):
            records.append({"scenario": name, "status": "passed", "iteration": 1})
            for metric, _, _ in report.METRICS:
                aggs[name][metric] = [value]
        with tempfile.TemporaryDirectory() as temp:
            md = Path(temp) / "report.md"
            report.render_markdown(records, aggs, md, "test")
            content = md.read_text()
        self.assertIn("100.0 MiB/s (0.50x)", content)
        self.assertNotIn("100.0 MiB/s (0.10x)", content)
        self.assertIn("OpenZFS (raidz1) | missing", content)

    def test_workload_runs_all_eight_metrics(self):
        with tempfile.TemporaryDirectory() as temp:
            metrics = runner.workload(Path(temp), file_mib=1, small_files=12)
            for key, _, _ in report.ALL_METRICS:
                self.assertGreater(metrics[key], 0)


if __name__ == "__main__":
    unittest.main()
