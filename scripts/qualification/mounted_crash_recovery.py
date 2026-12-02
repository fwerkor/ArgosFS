#!/usr/bin/env python3
"""SIGKILL the production FUSE daemon during atomic file replacement.

The oracle allows an unacknowledged rename to be present or absent, but
never allows rollback of an acknowledged rename or partial file contents.
"""
import argparse
import hashlib
import os
from pathlib import Path
import random
import re
import select
import subprocess
import sys
import tempfile
import time


def payload(generation):
    return hashlib.shake_256(str(generation).encode()).digest(128 * 1024 + generation % 4096)


def worker(mount, first):
    for generation in range(first, first + 10000):
        print(f"begin {generation}", flush=True)
        candidate = mount / ".candidate"
        with candidate.open("wb") as stream:
            stream.write(payload(generation))
            stream.flush()
            os.fsync(stream.fileno())
        candidate.replace(mount / "record")
        # POSIX makes a rename durable only when its directory is synced: an
        # fsync of the file covers the data, not the name. Without this the
        # oracle would ask the filesystem to preserve a directory entry it was
        # never told to persist, and losing it is legal. The mount's deferred
        # publication honours this call as a durability barrier.
        directory = os.open(mount, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
        print(f"ack {generation}", flush=True)


def run(binary, *args):
    result = subprocess.run([binary, *map(str, args)],
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=120)
    if result.returncode:
        print(f"failed command: {args!r}, exit={result.returncode}",
              file=sys.stderr, flush=True)
        print(result.stdout.decode(errors="replace"), file=sys.stderr, flush=True)
        print(result.stderr.decode(errors="replace"), file=sys.stderr, flush=True)
        result.check_returncode()
    return result.stdout


def mounted(path):
    return any(line.split()[4] == str(path) for line in Path("/proc/self/mountinfo").read_text().splitlines())


def start(binary, mount, args, log):
    with log.open("wb") as output:
        server = subprocess.Popen([binary, *map(str, args)], stdout=output, stderr=subprocess.STDOUT)
    deadline = time.monotonic() + 30
    while not mounted(mount):
        if server.poll() is not None or time.monotonic() >= deadline:
            if server.poll() is None:
                server.kill()
                server.wait()
            raise RuntimeError(log.read_text())
        time.sleep(0.05)
    return server


def unmount(mount, lazy=False):
    if mounted(mount):
        subprocess.run(["fusermount3", "-uz" if lazy else "-u", mount],
                       check=True, timeout=30)


def audit_recovered_volume(binary, volume, mount, work, cycle, recovered):
    # An interrupted quorum publication can leave a healthy physical member
    # behind the selected certified root. Offline fsck intentionally reports
    # that replica as stale rather than silently repairing it. Exercise the
    # ordinary writable reopen + fsync recovery path, then require a clean
    # exhaustive offline audit and an unchanged recovered payload.
    try:
        run(binary, "fsck", volume)
    except subprocess.CalledProcessError as exc:
        diagnostic = exc.stderr.decode(errors="replace").strip()
        if not re.fullmatch(
            r"Error: corrupted metadata: member-local physical allocator audit failed on disk-[0-9]+: "
            r"corrupted metadata: (member has no current certified root|"
            r"certified allocator/alternate root pairing needs recovery)",
            diagnostic,
        ):
            raise
        print(f"cycle={cycle} recovering interrupted replica publication: {diagnostic}", flush=True)
        server = start(binary, mount, ["mount", volume, mount, "--foreground",
                                      "-o", "no_kernel_writeback"],
                       work / f"recovery-{cycle}.log")
        try:
            with (mount / "record").open("rb") as stream:
                assert stream.read() == recovered
                os.fsync(stream.fileno())
        finally:
            unmount(mount)
            assert server.wait(timeout=30) == 0
        run(binary, "fsck", volume)
        assert run(binary, "cat", volume, "/record") == recovered


def qualify(binary, work, cycles, seed):
    volume, mount = work / "volume", work / "mount"
    volume.mkdir()
    mount.mkdir()
    run(binary, "mkfs", volume, "--k", 2, "--m", 1, "--disks", 3)
    initial = work / "initial"
    initial.write_bytes(payload(0))
    run(binary, "put", volume, initial, "/record")
    run(binary, "snapshot", volume, "saved")
    generation = 0
    rng = random.Random(seed)
    for cycle in range(cycles):
        server = start(binary, mount, ["mount", volume, mount, "--foreground",
                                      "-o", "no_kernel_writeback"], work / f"mount-{cycle}.log")
        child = None
        events = []
        try:
            child = subprocess.Popen([sys.executable, __file__, "--worker", str(mount),
                                      "--first", str(generation + 1)],
                                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     bufsize=0)
            deadline = time.monotonic() + 60
            target_acks = rng.randrange(1, 4)
            # Cut the next in-flight transaction after a nonempty durable prefix.
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([child.stdout], [], [], remaining)[0]:
                    raise TimeoutError("worker failed to reach crash boundary")
                line = child.stdout.readline()
                if not line:
                    raise RuntimeError("worker exited before crash")
                kind, value = line.decode().split()
                events.append((kind, int(value)))
                acks = sum(kind == "ack" for kind, _ in events)
                if acks >= target_acks and kind == "begin":
                    break
            time.sleep(rng.uniform(0.0, 0.008))
            assert server.poll() is None, "daemon exited before SIGKILL"
            server.kill()
            assert server.wait(timeout=30) == -9
            try:
                output, _ = child.communicate(timeout=30)
            except subprocess.TimeoutExpired:
                child.kill()
                output, _ = child.communicate(timeout=30)
            for line in output.decode().splitlines():
                kind, value = line.split()
                events.append((kind, int(value)))
        finally:
            if child is not None and child.poll() is None:
                child.kill()
                child.wait()
            if server.poll() is None:
                server.kill()
                server.wait()
            unmount(mount, lazy=True)
        acknowledged = max(value for kind, value in events if kind == "ack")
        attempted = max(value for kind, value in events if kind == "begin")
        recovered = run(binary, "cat", volume, "/record")
        allowed = {acknowledged, attempted}
        matches = [value for value in allowed if recovered == payload(value)]
        assert len(matches) == 1, (cycle, acknowledged, attempted, hashlib.sha256(recovered).hexdigest())
        generation = matches[0]
        audit_recovered_volume(binary, volume, mount, work, cycle, recovered)
        print(f"cycle={cycle} acknowledged={acknowledged} attempted={attempted} recovered={generation}", flush=True)
    # A pre-crash historical view is still readable after all recovery cycles.
    images = ",".join(str(p) for p in sorted((volume / ".argosfs/host").glob("disk-*.img")))
    server = start(binary, mount, ["managed", "mount", "--images", images, "--view", "saved", mount],
                   work / "snapshot.log")
    try:
        assert (mount / "record").read_bytes() == payload(0)
    finally:
        unmount(mount)
        assert server.wait(timeout=30) == 0
    run(binary, "scrub", volume)
    print("mounted process-crash recovery and historical view passed", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--cycles", type=int, default=12)
    parser.add_argument("--seed", type=int, default=390)
    parser.add_argument("--worker", type=Path)
    parser.add_argument("--first", type=int)
    args = parser.parse_args()
    if args.worker is not None:
        worker(args.worker, args.first)
        return
    if args.binary is None or args.cycles < 1:
        parser.error("--binary and positive --cycles required")
    with tempfile.TemporaryDirectory(prefix="argosfs-mounted-crash-") as tmp:
        qualify(args.binary.resolve(), Path(tmp), args.cycles, args.seed)


if __name__ == "__main__":
    main()
