#!/usr/bin/env python3
"""Run retained ArgosFS validation and write paper-ready artifacts."""

from __future__ import annotations

import argparse
import csv
import hashlib
import json
import os
import platform
import random
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path


def run(
    cmd: list[str],
    cwd: Path,
    log_dir: Path,
    env: dict[str, str] | None = None,
    expect_failure: bool = False,
) -> dict:
    started = time.perf_counter()
    child_env = os.environ.copy()
    if env:
        child_env.update(env)
    proc = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, env=child_env)
    elapsed = time.perf_counter() - started
    name = f"{int(time.time() * 1000)}-{'-'.join(Path(cmd[0]).name if i == 0 else safe(part) for i, part in enumerate(cmd[1:4]))}.log"
    log_path = log_dir / name
    log_path.write_text(
        json.dumps(
            {
                "cmd": cmd,
                "returncode": proc.returncode,
                "elapsed_sec": elapsed,
                "stdout": proc.stdout,
                "stderr": proc.stderr,
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    if expect_failure and proc.returncode == 0:
        raise RuntimeError(f"command unexpectedly succeeded: {' '.join(cmd)}")
    if proc.returncode != 0 and not expect_failure:
        raise RuntimeError(f"command failed: {' '.join(cmd)}\n{proc.stderr}")
    return {
        "cmd": cmd,
        "elapsed_sec": elapsed,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
        "log": str(log_path),
        "env": sorted(env.keys()) if env else [],
        "expected_failure": expect_failure,
    }


def safe(value: str) -> str:
    return "".join(ch if ch.isalnum() or ch in "._-" else "_" for ch in value)[:48]


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def make_dataset(dataset: Path) -> list[dict]:
    dataset.mkdir(parents=True, exist_ok=True)
    rng = random.Random(0xA2605F5)
    specs = [
        ("text-small.txt", b"ArgosFS validation text\n" * 64),
        ("zeros-1m.bin", b"\x00" * (1024 * 1024)),
        ("pattern-2m.bin", bytes((i % 251 for i in range(2 * 1024 * 1024)))),
        ("random-1m.bin", bytes(rng.getrandbits(8) for _ in range(1024 * 1024))),
    ]
    rows = []
    for name, data in specs:
        path = dataset / name
        path.write_bytes(data)
        rows.append({"name": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()})
    return rows


def free_tcp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def capture_prometheus(binary: Path, volume: Path, metrics: Path, env: dict[str, str]) -> dict:
    port = free_tcp_port()
    listen = f"127.0.0.1:{port}"
    cmd = [str(binary), "prometheus", str(volume), "--listen", listen]
    log_path = metrics / "prometheus-exporter.log"
    started = time.perf_counter()
    deadline = started + 30
    with log_path.open("w", encoding="utf-8") as log:
        proc = subprocess.Popen(
            cmd,
            stdout=log,
            stderr=subprocess.STDOUT,
            text=True,
            env={**os.environ, **env},
        )
        try:
            # Opening an encrypted pool may take several seconds on CI.
            # Retry only while the listener is not ready. Once connected, give
            # the scrape the remaining budget rather than abandoning it after
            # one second and queuing competing requests on the volume lock.
            while True:
                if proc.poll() is not None:
                    raise RuntimeError(f"Prometheus exporter exited ({proc.returncode}); see {log_path}")
                remaining = deadline - time.perf_counter()
                if remaining <= 0:
                    raise RuntimeError(f"Prometheus exporter did not start before timeout; see {log_path}")
                try:
                    with urllib.request.urlopen(f"http://{listen}/metrics", timeout=remaining) as response:
                        body = response.read().decode("utf-8")
                    break
                except urllib.error.URLError as exc:
                    if not isinstance(exc.reason, ConnectionRefusedError):
                        raise RuntimeError(f"Prometheus scrape failed: {exc}; see {log_path}") from exc
                    time.sleep(min(0.1, remaining))
                except TimeoutError as exc:
                    raise RuntimeError(f"Prometheus scrape timed out; see {log_path}") from exc
            if not body or not any(line.startswith("argosfs_txid ") for line in body.splitlines()):
                raise RuntimeError(f"Prometheus exporter returned no ArgosFS transaction metric; see {log_path}")
            path = metrics / "prometheus.txt"
            path.write_text(body, encoding="utf-8")
            return {
                "cmd": cmd,
                "elapsed_sec": time.perf_counter() - started,
                "output": str(path),
                "bytes": len(body.encode("utf-8")),
                "log": str(log_path),
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", type=Path, default=Path("target/argosfs-artifacts/runs/manual"))
    parser.add_argument("--keep-existing", action="store_true")
    args = parser.parse_args()

    repo = Path(__file__).resolve().parents[2]
    out = args.output.resolve()
    if out.exists() and not args.keep_existing:
        shutil.rmtree(out)
    (out / "logs").mkdir(parents=True, exist_ok=True)
    dataset = out / "datasets"
    volume = out / "volume"
    recovered = out / "recovered"
    metrics = out / "metrics"
    metrics.mkdir(parents=True, exist_ok=True)

    manifest = {
        "started_at": time.time(),
        "platform": platform.platform(),
        "python": sys.version,
        "repo": str(repo),
        "steps": [],
    }

    cargo = Path.home() / ".cargo" / "bin" / "cargo"
    cargo_cmd = str(cargo) if cargo.exists() else "cargo"
    prebuilt = os.environ.get("ARGOSFS_CI_PREBUILT") == "1"
    if prebuilt:
        for executable in ("argosfs", "ci-lib-tests"):
            path = repo / "target" / "debug" / executable
            if not path.is_file() or not os.access(path, os.X_OK):
                raise RuntimeError(f"missing prebuilt executable: {path}")
    else:
        manifest["steps"].append(run([cargo_cmd, "build"], repo, out / "logs"))
    binary = repo / "target" / "debug" / "argosfs"
    dataset_rows = make_dataset(dataset)
    (metrics / "datasets.json").write_text(json.dumps(dataset_rows, indent=2) + "\n", encoding="utf-8")
    key_file = metrics / "argosfs-validation.key"
    key_file.write_text("argosfs validation paper key\n", encoding="utf-8")
    key_file.chmod(0o600)
    secure_env = {"ARGOSFS_KEY_FILE": str(key_file)}

    manifest["steps"].append(
        run(
            [
                str(binary),
                "mkfs",
                str(volume),
                "--force",
                "--disks",
                "6",
                "--k",
                "4",
                "--m",
                "2",
                "--chunk-size",
                "65536",
                "--compression",
                "zstd",
            ],
            repo,
            out / "logs",
        )
    )
    manifest["steps"].append(run([str(binary), "mkdir", str(volume), "/data", "--mode", "755"], repo, out / "logs"))
    manifest["steps"].append(run([str(binary), "enable-encryption", str(volume), "--key-file", str(key_file)], repo, out / "logs"))
    manifest["steps"].append(run([str(binary), "set-io-mode", str(volume), "--mode", "io-uring"], repo, out / "logs"))

    samples = []
    for row in dataset_rows:
        src = dataset / row["name"]
        start = time.perf_counter()
        manifest["steps"].append(
            run(
                [str(binary), "put", str(volume), str(src), f"/data/{row['name']}"],
                repo,
                out / "logs",
                secure_env,
            )
        )
        put_sec = time.perf_counter() - start
        start = time.perf_counter()
        manifest["steps"].append(
            run(
                [str(binary), "get", str(volume), f"/data/{row['name']}", str(recovered / row["name"])],
                repo,
                out / "logs",
                secure_env,
            )
        )
        get_sec = time.perf_counter() - start
        samples.append(
            {
                "name": row["name"],
                "bytes": row["bytes"],
                "put_sec": put_sec,
                "get_sec": get_sec,
                "sha256_ok": sha256(recovered / row["name"]) == row["sha256"],
            }
        )
    failed_samples = [sample["name"] for sample in samples if not sample["sha256_ok"]]
    if failed_samples:
        raise RuntimeError(f"dataset round-trip checksum failed: {failed_samples}")

    with (metrics / "io_samples.csv").open("w", newline="", encoding="utf-8") as f:
        writer = csv.DictWriter(
            f,
            fieldnames=["name", "bytes", "put_sec", "get_sec", "sha256_ok"],
            lineterminator="\n",
        )
        writer.writeheader()
        writer.writerows(samples)

    acl_json = metrics / "nfs4-acl.json"
    acl_json.write_text(
        json.dumps(
            {
                "entries": [
                    {
                        "ace_type": "allow",
                        "principal": "EVERYONE@",
                        "flags": [],
                        "permissions": ["read"],
                    }
                ]
            },
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    manifest["steps"].append(
        run(
            [
                str(binary),
                "set-posix-acl",
                str(volume),
                "/data/text-small.txt",
                "user::rw-,group::r--,mask::r--,other::---",
            ],
            repo,
            out / "logs",
            secure_env,
        )
    )
    manifest["steps"].append(
        run(
            [str(binary), "set-nfs4-acl", str(volume), "/data/text-small.txt", f"@{acl_json}"],
            repo,
            out / "logs",
            secure_env,
        )
    )
    manifest["steps"].append(
        run([str(binary), "encryption-status", str(volume)], repo, out / "logs", secure_env)
    )

    # The retired on-disk JSON and journal crash hooks cannot exercise the
    # certified engine. Run its real fault fixtures and retain their logs,
    # including proof that each named test was discovered and executed.
    for test_name in (
        "managed_objects_certificate_failure_recovery_keeps_allocator_and_payload_atomic",
        "managed_namespace_atomic_write_and_rename_recover_lost_certificate",
        "managed_native_rs_reconstructs_snapshot_only_object_and_reencodes_layout",
        "managed_degraded_mount_writes_and_scrubs_snapshot_only_objects",
        "managed_member_evacuation_persists_exclusion_and_moves_historical_data",
    ):
        step = run(
            [str(repo / "target" / "debug" / "ci-lib-tests"), test_name, "--nocapture"]
            if prebuilt else [cargo_cmd, "test", "--locked", "--lib", test_name, "--", "--nocapture"],
            repo, out / "logs",
            {"RUST_MIN_STACK": os.environ.get("RUST_MIN_STACK", "8388608")} if prebuilt else None,
        )
        if "1 passed; 0 failed" not in step["stdout"]:
            raise RuntimeError(f"required fault fixture did not pass: {test_name}")
        manifest["steps"].append(step)

    # This separate CLI overwrite verifies ordinary publication, not crash recovery.
    crash_old = dataset / "crash-old.txt"
    crash_new = dataset / "crash-new.txt"
    crash_old.write_text("before overwrite\n", encoding="utf-8")
    crash_new.write_text("after overwrite\n", encoding="utf-8")
    manifest["steps"].append(
        run(
            [str(binary), "put", str(volume), str(crash_old), "/data/crash.txt"],
            repo,
            out / "logs",
            secure_env,
        )
    )
    manifest["steps"].append(
        run([str(binary), "snapshot", str(volume), "pre-overwrite"], repo, out / "logs", secure_env)
    )
    manifest["steps"].append(
        run(
            [str(binary), "put", str(volume), str(crash_new), "/data/crash.txt"],
            repo,
            out / "logs",
            secure_env,
        )
    )
    manifest["steps"].append(
        run(
            [str(binary), "get", str(volume), "/data/crash.txt", str(recovered / "crash.txt")],
            repo,
            out / "logs",
            secure_env,
        )
    )
    manifest["overwrite_sha256"] = sha256(recovered / "crash.txt")
    if manifest["overwrite_sha256"] != sha256(crash_new):
        raise RuntimeError("overwrite did not publish the new content")
    # A full audit must independently agree with the graph after encryption,
    # snapshotting and overwrite.
    manifest["steps"].append(run([str(binary), "fsck", str(volume)], repo, out / "logs", secure_env))
    manifest["steps"].append(run([str(binary), "scrub", str(volume)], repo, out / "logs", secure_env))
    manifest["steps"].append(run([str(binary), "autopilot", str(volume), "--once"], repo, out / "logs", secure_env))
    manifest["steps"].append(run([str(binary), "health", str(volume), "--json"], repo, out / "logs", secure_env))
    manifest["steps"].append(run([str(binary), "verify-journal", str(volume)], repo, out / "logs", secure_env))

    manifest["steps"].append(capture_prometheus(binary, volume, metrics, secure_env))

    final_health = subprocess.check_output(
        [str(binary), "health", str(volume), "--json"],
        cwd=repo,
        text=True,
        env={**os.environ, **secure_env},
    )
    (metrics / "final_health.json").write_text(final_health, encoding="utf-8")
    final_fsck = subprocess.check_output(
        [str(binary), "fsck", str(volume), "--repair", "--remove-orphans"],
        cwd=repo,
        text=True,
        env={**os.environ, **secure_env},
    )
    (metrics / "final_fsck.json").write_text(final_fsck, encoding="utf-8")
    final_fsck_report = json.loads(final_fsck)
    if final_fsck_report.get("unrecoverable_files", 0) or final_fsck_report.get("errors"):
        raise RuntimeError(f"final fsck failed: {final_fsck_report}")
    shutil.rmtree(volume / ".argosfs" / "cache", ignore_errors=True)

    manifest["finished_at"] = time.time()
    manifest["duration_sec"] = manifest["finished_at"] - manifest["started_at"]
    (out / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"output": str(out), "duration_sec": manifest["duration_sec"]}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
