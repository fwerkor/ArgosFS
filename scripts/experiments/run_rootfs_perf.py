#!/usr/bin/env python3
"""Run rootfs-oriented microbenchmarks against ArgosFS loop FUSE and baselines."""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import random
import json
import os
import platform
import signal
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable

from common import REPO, binary, seed
from perf_topologies import CASES, selected, optional as optional_case
from run_multi_perf import measure


CURRENT_ITERATION = 1


def run(cmd: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(cmd, cwd=REPO, text=True, capture_output=True, check=check)


def command(name: str) -> str | None:
    return shutil.which(name)


def privileged(cmd: list[str]) -> list[str]:
    if os.geteuid() == 0:
        return cmd
    sudo = command("sudo")
    return [sudo, *cmd] if sudo else cmd


def emit(out: Path, record: dict[str, Any]) -> None:
    record.setdefault("seed", seed())
    record.setdefault("iteration", CURRENT_ITERATION)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("a", encoding="utf-8") as f:
        f.write(json.dumps(record, sort_keys=True) + "\n")


def skip(out: Path, mode: str, scenario: str, reason: str) -> None:
    emit(
        out,
        {
            "mode": mode,
            "scenario": scenario,
            "status": "skipped",
            "reason": reason,
        },
    )


def wait_for_mount(
    mountpoint: Path, proc: subprocess.Popen[str], attempts: int = 100
) -> None:
    for _ in range(attempts):
        if proc.poll() is not None:
            raise RuntimeError(
                f"mount process exited early with status {proc.returncode}"
            )
        if subprocess.run(["mountpoint", "-q", str(mountpoint)]).returncode == 0:
            return
        time.sleep(0.1)
    raise RuntimeError(f"mountpoint was not ready: {mountpoint}")


def unmount(mountpoint: Path) -> None:
    for cmd in (
        ["fusermount3", "-u", str(mountpoint)],
        privileged(["umount", str(mountpoint)]),
    ):
        if command(cmd[0]) and subprocess.run(cmd, capture_output=True).returncode == 0:
            return


def remove_path(path: Path) -> None:
    if (
        command("mountpoint")
        and subprocess.run(
            ["mountpoint", "-q", str(path)], capture_output=True
        ).returncode
        == 0
    ):
        unmount(path)
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    elif path.exists():
        path.unlink()


def write_large(path: Path, mib: int) -> tuple[float, str]:
    block = bytes((index % 251 for index in range(1024 * 1024)))
    started = time.perf_counter()
    with path.open("wb") as f:
        for _ in range(mib):
            f.write(block)
        f.flush()
        os.fsync(f.fileno())
    elapsed = time.perf_counter() - started
    return elapsed, "pattern-251"


def read_large(path: Path) -> float:
    started = time.perf_counter()
    with path.open("rb") as f:
        while f.read(1024 * 1024):
            pass
    return time.perf_counter() - started


def create_small_files(root: Path, count: int) -> float:
    small = root / "small"
    small.mkdir()
    payload = b"argosfs-rootfs-small-file\n" * 128
    started = time.perf_counter()
    for index in range(count):
        path = small / f"file-{index:05}.txt"
        with path.open("wb") as f:
            f.write(payload)
    return time.perf_counter() - started


def stat_small_files(root: Path) -> float:
    small = root / "small"
    started = time.perf_counter()
    for path in small.iterdir():
        path.stat()
    return time.perf_counter() - started


def workload(root: Path, *, file_mib: int, small_files: int) -> dict[str, Any]:
    root.mkdir(parents=True, exist_ok=True)
    large = root / "large.bin"
    write_sec, pattern = write_large(large, file_mib)
    read_sec = read_large(large)
    small_create_sec = create_small_files(root, small_files)
    stat_sec = stat_small_files(root)
    metrics = {
        "file_mib": file_mib,
        "large_pattern": pattern,
        "large_write_sec": write_sec,
        "large_write_mib_s": file_mib / write_sec if write_sec else 0.0,
        "large_read_sec": read_sec,
        "large_read_mib_s": file_mib / read_sec if read_sec else 0.0,
        "small_files": small_files,
        "small_create_sec": small_create_sec,
        "small_create_files_s": small_files / small_create_sec
        if small_create_sec
        else 0.0,
        "small_stat_sec": stat_sec,
        "small_stat_files_s": small_files / stat_sec if stat_sec else 0.0,
    }
    # Preserve the historical four measurements, then exercise additional paths.
    # Random I/O is buffered; the write phase includes one final fsync.
    count = small_files
    rng = random.Random(seed())
    offsets = [rng.randrange(file_mib * 256) * 4096 for _ in range(count)]
    fd = os.open(large, os.O_RDWR)
    try:
        payload = bytes(range(256)) * 16
        started = time.perf_counter()
        for offset in offsets:
            if os.pwrite(fd, payload, offset) != len(payload):
                raise OSError("short random write")
        os.fsync(fd)
        metrics["random_write_iops"] = count / (time.perf_counter() - started)
        started = time.perf_counter()
        for offset in offsets:
            if len(os.pread(fd, 4096, offset)) != 4096:
                raise OSError("short random read")
        metrics["random_read_iops"] = count / (time.perf_counter() - started)
    finally:
        os.close(fd)
    parallel = root / "parallel"
    parallel.mkdir()
    for worker in range(4):
        (parallel / str(worker)).mkdir()

    def create(worker):
        for index in range(worker, count, 4):
            (parallel / str(worker) / str(index)).write_bytes(payload)

    with ThreadPoolExecutor(max_workers=4) as executor:
        started = time.perf_counter()
        list(executor.map(create, range(4)))
        metrics["parallel_create_files_s"] = count / (time.perf_counter() - started)
    started = time.perf_counter()
    for path in (root / "small").iterdir():
        path.unlink()
    metrics["small_delete_files_s"] = count / (time.perf_counter() - started)
    return metrics


def run_host_directory(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    root = work / "host-directory"
    remove_path(root)
    started = time.perf_counter()
    metrics = workload(root, file_mib=file_mib, small_files=small_files)
    metrics.update(
        {
            "mode": mode,
            "scenario": "host-directory",
            "status": "passed",
            "elapsed_sec": time.perf_counter() - started,
            "reason": "regular directory baseline on the runner filesystem",
        }
    )
    emit(out, metrics)


def run_argosfs_loop_default(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    run_argosfs_loop_variant(
        out,
        mode,
        work,
        file_mib,
        small_files,
        defer_flush=False,
        batch_metadata=False,
        default_policy=True,
    )


def run_argosfs_loop(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    run_argosfs_loop_variant(
        out, mode, work, file_mib, small_files, defer_flush=False, batch_metadata=False
    )


def run_argosfs_loop_deferred(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    run_argosfs_loop_variant(
        out, mode, work, file_mib, small_files, defer_flush=True, batch_metadata=False
    )


def run_argosfs_loop_batched(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    run_argosfs_loop_variant(
        out, mode, work, file_mib, small_files, defer_flush=True, batch_metadata=True
    )


def run_argosfs_loop_variant(
    out: Path,
    mode: str,
    work: Path,
    file_mib: int,
    small_files: int,
    *,
    defer_flush: bool,
    batch_metadata: bool,
    default_policy: bool = False,
) -> None:
    if default_policy:
        scenario = "argosfs-loop-fuse-default"
    elif batch_metadata:
        scenario = "argosfs-loop-fuse-batched"
    else:
        scenario = (
            "argosfs-loop-fuse-deferred" if defer_flush else "argosfs-loop-fuse-strict"
        )
    if not Path("/dev/fuse").exists():
        skip(out, mode, scenario, "/dev/fuse unavailable")
        return
    for required in ("mountpoint", "fusermount3"):
        if not command(required):
            skip(out, mode, scenario, f"{required} unavailable")
            return
    bin_path = binary()
    suffix = (
        "default"
        if default_policy
        else ("batched" if batch_metadata else ("deferred" if defer_flush else "strict"))
    )
    image = work / f"argosfs-loop-{suffix}.img"
    mountpoint = work / f"argosfs-mnt-{suffix}"
    remove_path(image)
    remove_path(mountpoint)
    mountpoint.mkdir(parents=True)
    image_size = 512 * 1024 * 1024 if mode == "full" else 128 * 1024 * 1024
    mkfs_cmd = [
        str(bin_path),
        "mkfs",
        "--backend",
        "loop",
        "--images",
        str(image),
        "--image-size",
        str(image_size),
        "--pool-name",
        "capos-root",
        "--k",
        "1",
        "--m",
        "0",
        "--compression",
        "none",
        "--force",
    ]
    chunk_size = os.environ.get("ARGOSFS_EXPERIMENT_CHUNK_SIZE")
    if chunk_size:
        mkfs_cmd.extend(["--chunk-size", chunk_size])
    if not default_policy and not defer_flush and not batch_metadata:
        mkfs_cmd.append("--strict-durability")
    if defer_flush:
        mkfs_cmd.append("--defer-journal-flush")
    if batch_metadata:
        mkfs_cmd.append("--defer-metadata-commit")
        mkfs_cmd.append("--defer-data-flush")
    run(mkfs_cmd)

    rootfs_seed = work / f"rootfs-seed-{suffix}"
    remove_path(rootfs_seed)
    for name in ("dev", "proc", "run", "sys"):
        (rootfs_seed / name).mkdir(parents=True, exist_ok=True)
    run(
        [
            str(bin_path),
            "import-tree",
            "--backend",
            "loop",
            "--images",
            str(image),
            str(rootfs_seed),
            "/",
        ]
    )

    explicit_async = default_policy and os.environ.get("ARGOSFS_EXPERIMENT_FORCE_ASYNC") == "1"
    proc = subprocess.Popen(
        [
            str(bin_path),
            "mount-root",
            "--backend",
            "loop",
            "--images",
            str(image),
            "--target",
            str(mountpoint),
            "--foreground",
        ] + (["-o", "async"] if explicit_async else []),
        cwd=REPO,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    mounted = False
    started = time.perf_counter()
    try:
        wait_for_mount(mountpoint, proc)
        mounted = True
        metrics = workload(mountpoint, file_mib=file_mib, small_files=small_files)
        metrics.update(
            {
                "mode": mode,
                "scenario": scenario,
                "status": "passed",
                "elapsed_sec": time.perf_counter() - started,
                "chunk_size_override": chunk_size,
                "reason": (
                    "ArgosFS loop backend mounted through FUSE mount-root"
                    + (
                        " with explicit async metadata policy"
                        if explicit_async
                        else " with the default mount policy"
                        if default_policy
                        else (
                            " with batched metadata commit and deferred data flush"
                            if batch_metadata
                            else (
                                " with deferred journal flush"
                                if defer_flush
                                else " with strict per-transaction durability"
                            )
                        )
                    )
                ),
            }
        )
        emit(out, metrics)
    except Exception as err:
        stdout, stderr = (
            proc.communicate(timeout=2) if proc.poll() is not None else ("", "")
        )
        emit(
            out,
            {
                "mode": mode,
                "scenario": scenario,
                "status": "failed",
                "reason": str(err),
                "stdout": stdout,
                "stderr": stderr,
            },
        )
    finally:
        if mounted:
            unmount(mountpoint)
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()


KERNEL_LOOP_FILESYSTEMS = {
    "ext4": ("mkfs.ext4", "-F", "-q"),
    "xfs": ("mkfs.xfs", "-f", "-q"),
    "btrfs": ("mkfs.btrfs", "-f", "-q"),
    "f2fs": ("mkfs.f2fs", "-f"),
}


def filesystem_image_size(mode: str, fs_type: str) -> int:
    size_mib = 512 if mode == "full" else 128
    # XFS requires at least 300 MiB (even for the quick workload).
    if fs_type == "xfs":
        size_mib = max(size_mib, 384)
    if fs_type == "zfs":
        size_mib = max(size_mib, 1024 if mode == "full" else 512)
    return size_mib * 1024 * 1024


def failed(out: Path, mode: str, scenario: str, reason: str) -> None:
    emit(out, {"mode": mode, "scenario": scenario, "status": "failed", "reason": reason})


def run_kernel_loop(
    fs_type: str, out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    scenario = f"{fs_type}-loop"
    mkfs_cmd = KERNEL_LOOP_FILESYSTEMS[fs_type]
    missing = [
        name for name in (mkfs_cmd[0], "mount", "umount", "mountpoint", "truncate")
        if not command(name)
    ]
    if missing:
        skip(out, mode, scenario, f"missing commands: {','.join(missing)}")
        return

    image = work / f"{fs_type}.img"
    mountpoint = work / f"{fs_type}-mnt"
    remove_path(image)
    remove_path(mountpoint)
    mountpoint.mkdir(parents=True)
    run(["truncate", "-s", str(filesystem_image_size(mode, fs_type)), str(image)])
    created = False
    try:
        formatted = run([*mkfs_cmd, str(image)], check=False)
        if formatted.returncode:
            raise RuntimeError(f"mkfs failed: {formatted.stderr.strip() or formatted.stdout.strip()}")
        mounted = run(
            privileged(["mount", "-o", "loop", str(image), str(mountpoint)]), check=False
        )
        if mounted.returncode:
            raise RuntimeError(f"mount failed: {mounted.stderr.strip()}")
        created = True
        owner = f"{os.getuid()}:{os.getgid()}"
        chown = run(privileged(["chown", owner, str(mountpoint)]), check=False)
        if chown.returncode:
            raise RuntimeError(f"chown failed: {chown.stderr.strip()}")
        started = time.perf_counter()
        metrics = workload(mountpoint, file_mib=file_mib, small_files=small_files)
        metrics.update({
            "mode": mode,
            "scenario": scenario,
            "status": "passed",
            "elapsed_sec": time.perf_counter() - started,
            "reason": f"{fs_type} loop image mounted on the same runner",
        })
        emit(out, metrics)
    except (OSError, RuntimeError, subprocess.CalledProcessError) as err:
        failed(out, mode, scenario, str(err))
    finally:
        if created:
            unmount(mountpoint)
            if run(["mountpoint", "-q", str(mountpoint)], check=False).returncode == 0:
                raise RuntimeError(f"failed to unmount {scenario}: {mountpoint}")


def run_ext4_loop(out: Path, mode: str, work: Path, file_mib: int, small_files: int) -> None:
    run_kernel_loop("ext4", out, mode, work, file_mib, small_files)


def run_xfs_loop(out: Path, mode: str, work: Path, file_mib: int, small_files: int) -> None:
    run_kernel_loop("xfs", out, mode, work, file_mib, small_files)


def run_btrfs_loop(out: Path, mode: str, work: Path, file_mib: int, small_files: int) -> None:
    run_kernel_loop("btrfs", out, mode, work, file_mib, small_files)


def run_f2fs_loop(out: Path, mode: str, work: Path, file_mib: int, small_files: int) -> None:
    run_kernel_loop("f2fs", out, mode, work, file_mib, small_files)


def run_zfs_pool(
    out: Path, mode: str, work: Path, file_mib: int, small_files: int
) -> None:
    scenario = "zfs-pool"
    missing = [
        name for name in ("zpool", "zfs", "modprobe", "mountpoint", "truncate")
        if not command(name)
    ]
    if missing:
        skip(out, mode, scenario, f"missing commands: {','.join(missing)}")
        return
    module = run(privileged(["modprobe", "zfs"]), check=False)
    if module.returncode:
        skip(out, mode, scenario, f"ZFS kernel module unavailable: {module.stderr.strip()}")
        return

    # Never use a shared pool name or a host disk. A file vdev is isolated to
    # this iteration and destroyed even when the workload raises an exception.
    pool = f"argosperf_{os.getpid()}_{CURRENT_ITERATION}"
    image = (work / "zfs.img").resolve()
    mountpoint = (work / "zfs-mnt").resolve()
    remove_path(image)
    remove_path(mountpoint)
    mountpoint.mkdir(parents=True)
    run(["truncate", "-s", str(filesystem_image_size(mode, "zfs")), str(image)])
    created = False
    try:
        result = run(privileged([
            "zpool", "create", "-f", "-o", "cachefile=none", "-o", "ashift=12",
            "-O", "compression=off", "-m", str(mountpoint), pool, str(image),
        ]), check=False)
        if result.returncode:
            raise RuntimeError(f"zpool create failed: {result.stderr.strip()}")
        created = True
        # Check that ZFS actually mounted the pool before timing I/O.
        if run(["mountpoint", "-q", str(mountpoint)], check=False).returncode:
            raise RuntimeError("zpool created but dataset is not mounted")
        owner = f"{os.getuid()}:{os.getgid()}"
        chown = run(privileged(["chown", owner, str(mountpoint)]), check=False)
        if chown.returncode:
            raise RuntimeError(f"chown failed: {chown.stderr.strip()}")
        started = time.perf_counter()
        metrics = workload(mountpoint, file_mib=file_mib, small_files=small_files)
        metrics.update({
            "mode": mode,
            "scenario": scenario,
            "status": "passed",
            "elapsed_sec": time.perf_counter() - started,
            "reason": "OpenZFS single-file-vdev pool, compression disabled",
        })
        emit(out, metrics)
    except (OSError, RuntimeError, subprocess.CalledProcessError) as err:
        failed(out, mode, scenario, str(err))
    finally:
        if created:
            destroyed = run(privileged(["zpool", "destroy", "-f", pool]), check=False)
            if destroyed.returncode:
                raise RuntimeError(f"failed to destroy ZFS benchmark pool {pool}: {destroyed.stderr.strip()}")


def main() -> int:
    global CURRENT_ITERATION
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=["quick", "full"], default="quick")
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("target/argosfs-artifacts/raw/rootfs-perf.jsonl"),
    )
    parser.add_argument("--workdir", type=Path)
    parser.add_argument("--keep-workdir", action="store_true")
    parser.add_argument("--iterations", type=int, default=1)
    parser.add_argument(
        "--require-all",
        action="store_true",
        help="fail if any requested scenario is skipped, fails, or is missing",
    )
    parser.add_argument(
        "--scenarios",
        default=None,
        help="comma-separated scenarios to run",
    )
    parser.add_argument(
        "--optional-scenarios", default="",
        help="comma-separated scenarios allowed to skip when --require-all is set; failures are never optional",
    )
    parser.add_argument("--strict-support", action="store_true",
                        help="do not automatically exempt unavailable optional filesystems")
    args = parser.parse_args()
    # Let timeout trigger Python finally blocks (pool/mount teardown).
    def terminate(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt("benchmark terminated")

    signal.signal(signal.SIGTERM, terminate)
    if args.iterations < 1:
        parser.error("--iterations must be positive")

    file_mib = 128 if args.mode == "full" else 16
    small_files = 2048 if args.mode == "full" else 256
    work = args.workdir or args.output.parent.parent / "work" / "rootfs-perf"
    if work.exists() and any(work.iterdir()):
        parser.error(f"workdir is not empty: {work}; use a fresh directory")
    work.mkdir(parents=True, exist_ok=True)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text("", encoding="utf-8")
    emit(
        args.output,
        {
            "mode": args.mode,
            "scenario": "environment",
            "status": "info",
            "iteration": 0,
            "platform": platform.platform(),
            "kernel": platform.release(),
            "python": sys.version.split()[0],
            "cpu_count": os.cpu_count(),
            "cpu_model": next((line.split(":", 1)[1].strip()
                               for line in Path("/proc/cpuinfo").read_text().splitlines()
                               if line.startswith("model name") and ":" in line), "unknown")
                         if Path("/proc/cpuinfo").exists() else platform.processor(),
            "iterations": args.iterations,
            "file_mib": file_mib,
            "small_files": small_files,
        },
    )

    scenario_map: dict[str, Callable[[Path, str, Path, int, int], None]] = {
        "host-directory": run_host_directory,
        "argosfs-loop-default": run_argosfs_loop_default,
        "argosfs-loop-strict": run_argosfs_loop,
        "argosfs-loop-deferred": run_argosfs_loop_deferred,
        "argosfs-loop-batched": run_argosfs_loop_batched,
        "ext4-loop": run_ext4_loop,
        "xfs-loop": run_xfs_loop,
        "btrfs-loop": run_btrfs_loop,
        "f2fs-loop": run_f2fs_loop,
        "zfs-pool": run_zfs_pool,
    }
    # Default profiles expand by workload mode; explicit scenario lists remain supported.
    scenarios = ([name.strip() for name in args.scenarios.split(",") if name.strip()]
                 if args.scenarios is not None else selected(args.mode))
    for name, case in CASES.items():
        scenario_map[name] = lambda out, mode, work, mib, count, case=case: measure(
            sys.modules[__name__], case, out, mode, work, mib, count)
    if not scenarios:
        parser.error("at least one scenario is required")
    unknown = [name for name in scenarios if name not in scenario_map]
    if unknown:
        parser.error(f"unknown scenario(s): {','.join(unknown)}")
    optional = {name.strip() for name in args.optional_scenarios.split(",") if name.strip()}
    if args.scenarios is None and not args.strict_support:
        optional.update(name for name in scenarios if optional_case(name))
    if optional.difference(scenarios):
        parser.error("--optional-scenarios must be a subset of --scenarios")
    result_scenarios = {
        "argosfs-loop-default": "argosfs-loop-fuse-default",
        "argosfs-loop-strict": "argosfs-loop-fuse-strict",
        "argosfs-loop-deferred": "argosfs-loop-fuse-deferred",
        "argosfs-loop-batched": "argosfs-loop-fuse-batched",
        "host-directory": "host-directory",
        "ext4-loop": "ext4-loop",
        "xfs-loop": "xfs-loop",
        "btrfs-loop": "btrfs-loop",
        "f2fs-loop": "f2fs-loop",
        "zfs-pool": "zfs-pool",
    }
    result_scenarios.update({name: name for name in CASES})
    emit(args.output, {"scenario": "plan", "status": "info", "mode": args.mode,
                       "iteration": 0, "requested": [result_scenarios[name] for name in scenarios]})
    for iteration in range(1, args.iterations + 1):
        CURRENT_ITERATION = iteration
        iteration_work = work / f"iteration-{iteration:02d}"
        iteration_work.mkdir(parents=True, exist_ok=True)
        offset = (iteration - 1) % len(scenarios)
        ordered_scenarios = scenarios[offset:] + scenarios[:offset]
        try:
            for scenario in ordered_scenarios:
                scenario_map[scenario](
                    args.output, args.mode, iteration_work, file_mib, small_files,
                )
        finally:
            if not args.keep_workdir:
                # Reclaim loop images after each iteration instead of growing
                # across all iterations on the 14-GiB hosted runner disk.
                mounts = run(["findmnt", "-rn", "-o", "TARGET"], check=False)
                prefix = str(iteration_work.resolve()) + "/"
                loops = run(privileged(["losetup", "-l", "-n", "-O", "BACK-FILE"]), check=False) if command("losetup") else None
                if (mounts.returncode or any(line.startswith(prefix) for line in mounts.stdout.splitlines())
                        or loops and (loops.returncode or any(line.strip().startswith(prefix) for line in loops.stdout.splitlines()))):
                    raise RuntimeError(f"cannot safely remove benchmark directory {iteration_work}")
                shutil.rmtree(iteration_work)

    if args.require_all:
        records = [
            json.loads(line)
            for line in args.output.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        observed = {
            (record.get("iteration"), record.get("scenario")): record.get("status")
            for record in records
            if record.get("scenario") != "environment"
        }
        incomplete = []
        for iteration in range(1, args.iterations + 1):
            for scenario in scenarios:
                result_scenario = result_scenarios[scenario]
                status = observed.get((iteration, result_scenario), "missing")
                if status != "passed" and not (
                    status == "skipped" and scenario in optional
                ):
                    incomplete.append(
                        f"iteration {iteration} {result_scenario}: {status}"
                    )
        if incomplete:
            print("required performance scenarios did not all pass:", file=sys.stderr)
            for item in incomplete:
                print(f"- {item}", file=sys.stderr)
            if not args.keep_workdir:
                shutil.rmtree(work, ignore_errors=True)
            return 1
    if not args.keep_workdir:
        shutil.rmtree(work, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
