#!/usr/bin/env python3
"""Run complete, independently seeded atest workloads to a monotonic deadline."""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import time

MASK = (1 << 64) - 1
GOLDEN = 0x9E3779B97F4A7C15
PROFILES = ("baseline", "lz4-cache", "zstd-deferred", "uncompressed", "encrypted")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument("--seed", type=lambda s: int(s, 0), required=True)
    parser.add_argument("--variant", type=int, choices=(0, 1), required=True)
    parser.add_argument("--suite", choices=("model", "mixed", "run"), required=True)
    parser.add_argument("--profile", choices=PROFILES, required=True)
    parser.add_argument("--seconds", type=int, default=1800)
    args = parser.parse_args()
    if args.seconds < 1 or not 0 <= args.seed <= MASK:
        parser.error("seconds must be positive and seed must fit in u64")
    if args.suite == "run" and args.profile == "baseline":
        parser.error("run requires a feature profile")
    if args.suite == "mixed" and args.profile != "baseline":
        parser.error("mixed does not accept a feature profile")

    root = args.work_dir
    root.mkdir(parents=True, exist_ok=False)
    seed = args.seed ^ (GOLDEN if args.variant else 0)
    start = time.monotonic()
    iteration = 0
    with (root / "campaign.jsonl").open("w", buffering=1) as journal:
        while iteration == 0 or time.monotonic() - start < args.seconds:
            iteration_seed = (seed + iteration * GOLDEN) & MASK or 1
            path = root / f"{args.suite}-{iteration:04d}"
            cmd = [
                str(args.bin.resolve()), args.suite,
                "--work-dir", str(path), "--seed", str(iteration_seed),
                "--geometry", "compact" if args.variant == 0 else "wide",
            ]
            if args.suite == "model":
                cmd += ["--topology", "--operations",
                        "16" if args.profile == "encrypted" else "256"]
                if args.profile != "baseline":
                    cmd += ["--profile", args.profile]
                    if args.profile != "encrypted":
                        cmd += ["--directory-entries", "128"]
            elif args.suite == "mixed":
                cmd += ["--rounds", "16" if args.variant == 0 else "12"]
                if iteration == 0:
                    cmd += ["--namespace-entries", "8192" if args.variant == 0 else "4096"]
            else:
                cmd += [
                    "--profile", args.profile, "--duration-secs", str(args.seconds),
                    "--cycles", "16", "--threads", "8", "--min-faults", "100",
                    "--kill-after-ms-min", "500", "--kill-after-ms-max", "15000",
                    "--reorder-pending", "--recovery-cuts", "3", "--recovery-eios", "1",
                ]
            record = {"iteration": iteration, "seed": iteration_seed, "command": cmd}
            journal.write(json.dumps({**record, "status": "started"}) + "\n")
            print(f"atest campaign: {cmd}", flush=True)
            # Complete every recovery/oracle check; a failed child fails the shard.
            if args.suite == "run":
                result = subprocess.run(cmd, check=False, stdout=subprocess.PIPE, text=True)
                (root / "crash-summary.json").write_text(result.stdout)
                print(result.stdout, end="", flush=True)
            else:
                result = subprocess.run(cmd, check=False)
            journal.write(json.dumps({
                **record, "status": "passed" if result.returncode == 0 else "failed",
                "returncode": result.returncode, "elapsed_seconds": time.monotonic() - start,
            }) + "\n")
            result.check_returncode()
            # Successful mixed workloads retain entire pool images; keep the replay
            # manifest, but not those images. Failures retain all diagnostic files.
            if args.suite == "mixed":
                shutil.copyfile(path / "geometry.json", root / f"{path.name}-geometry.json")
                shutil.rmtree(path)
            iteration += 1
            if args.suite == "run":
                # The supervisor itself has already stressed the same pool for
                # at least the requested duration without resetting its state.
                break
    print(f"atest campaign: {iteration} verified iterations in "
          f"{time.monotonic() - start:.1f} seconds", flush=True)


if __name__ == "__main__":
    main()
