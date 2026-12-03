#!/usr/bin/env python3
"""Issue #390: real mounted rsync regression, using only fresh scratch devices."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time


def run(*args, capture=True, timeout=None):
    try:
        return subprocess.run(
            [str(arg) for arg in args], check=True, text=True,
            stdout=subprocess.PIPE if capture else None,
            stderr=subprocess.STDOUT if capture else None, timeout=timeout,
        ).stdout
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f"command failed ({error.returncode}): {args!r}\n{error.stdout or ''}") from error


class Fixture:
    """Sparse source files with deterministic nonzero endpoints.

    rsync deliberately does not use --sparse: the full logical payload is
    transferred. Compression keeps the physical scratch footprint bounded.
    """

    def __init__(self, root):
        self.root = root
        self.count = 0
        self.bytes = 0
        self.last = None
        self.links = []

    def grow(self, target):
        for index in range(self.count, target):
            directory = self.root / f"d{index // 8192:04d}" / f"s{index // 256:06d}"
            directory.mkdir(parents=True, exist_ok=True)
            path = directory / f"entry-{index:07d}"
            if self.last is not None and index % 101 == 0:
                os.link(self.last, path)
                self.links.append((self.last.relative_to(self.root), path.relative_to(self.root)))
            elif self.last is not None and index % 103 == 0:
                path.symlink_to(os.path.relpath(self.last, directory))
            else:
                size = (1024, 4097, 32768, 65536, 131072)[index % 5]
                seed = hashlib.sha256(str(index).encode()).digest()
                data = (seed * 128)[: min(size, 4096)]
                with path.open("wb") as file:
                    file.write(data)
                    if size > len(data):
                        file.seek(size - min(size - len(data), 4096))
                        file.write(data[: min(size - len(data), 4096)])
                assert path.stat().st_size == size
                os.chmod(path, 0o600 | (0o44 if index % 3 else 0))
                os.utime(path, ns=(1_700_000_000_000_000_000, 1_700_000_000_000_000_000 + index))
                if index % 97 == 0:
                    os.setxattr(path, "user.argosfs-390", seed)
                self.last = path
                self.bytes += size
        self.count = target


def mount_ready(path):
    result = subprocess.run(
        ["findmnt", "--noheadings", "--mountpoint", str(path), "--output", "FSTYPE"],
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
    )
    return result.returncode == 0 and result.stdout.strip().startswith("fuse")


class Pool:
    def __init__(self, args, work):
        self.args = args
        self.work = work
        self.binary = args.binary.resolve()
        self.devices = []
        self.mount = work / "mount"
        self.mount.mkdir()
        self.socket = work / "control.sock"
        self.daemon = None
        self.log = None
        self.monitor = None
        self.stop_monitor = threading.Event()
        self.peak_rss = 0

    @property
    def selector(self):
        return "--images" if self.args.images else "--devices"

    def command(self, *args, **kwargs):
        return run(self.binary, *args, **kwargs)

    def record(self, name, value):
        path = self.args.artifacts / f"{name}.json"
        path.write_text(json.dumps(value, indent=2) + "\n")

    def allocate(self):
        for index in range(9):
            image = self.work / f"member-{index}.img"
            with image.open("wb") as file:
                file.truncate(self.args.member_bytes)
            if self.args.images:
                device = str(image)
            else:
                # Keep diagnostic stderr out of the machine-readable path.
                device = subprocess.run(
                    ["losetup", "--find", "--show", str(image)], check=True,
                    text=True, stdout=subprocess.PIPE,
                ).stdout.strip()
                if not device.startswith("/dev/loop") or not device[9:].isdigit():
                    raise RuntimeError(f"invalid loop device path: {device!r}")
            self.devices.append(device)
        if not self.args.images:
            # udev/blkid may briefly take a shared device lease after LOOP_SET_FD.
            # Wait for probing before requiring exclusive ownership.
            run("udevadm", "settle", "--timeout=60", timeout=65)
        self.command(
            "mkfs", "--backend", "loop" if self.args.images else "raw",
            self.selector, ",".join(self.devices[:8]), "--k", 4, "--m", 4,
            "--compression", "zstd",
        )

    def start(self, count, name):
        self.log = (self.args.artifacts / f"{name}-mount.log").open("w")
        self.daemon = subprocess.Popen(
            [str(self.binary), "managed", "mount", self.selector,
             ",".join(self.devices[:count]), "--write", "--control-socket",
             str(self.socket), str(self.mount)],
            stdout=self.log, stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 120
        while not mount_ready(self.mount) or not self.socket.exists():
            if self.daemon.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("real FUSE mount did not become ready")
            time.sleep(0.1)
        self.stop_monitor.clear()
        self.monitor = threading.Thread(target=self.sample_rss)
        self.monitor.start()

    def sample_rss(self):
        while not self.stop_monitor.wait(0.2):
            try:
                for line in Path(f"/proc/{self.daemon.pid}/status").read_text().splitlines():
                    if line.startswith(("VmRSS:", "VmHWM:")):
                        self.peak_rss = max(self.peak_rss, int(line.split()[1]) * 1024)
            except FileNotFoundError:
                return

    def control(self, *args, timeout=1800):
        return json.loads(self.command(
            "managed", "control", "--socket", self.socket, *args, timeout=timeout
        ))

    def stop(self):
        self.stop_monitor.set()
        if self.monitor is not None:
            self.monitor.join()
            self.monitor = None
        if self.daemon is None:
            return
        try:
            if mount_ready(self.mount):
                try:
                    run("fusermount3", "-u", self.mount, timeout=120)
                except (RuntimeError, subprocess.TimeoutExpired):
                    run("fusermount3", "-uz", self.mount, timeout=30)
                    raise
            self.daemon.wait(timeout=120)
            if self.daemon.returncode:
                raise RuntimeError(f"mount daemon exited {self.daemon.returncode}")
        finally:
            if self.daemon.poll() is None:
                self.daemon.terminate()
                try:
                    self.daemon.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    self.daemon.kill()
                    self.daemon.wait()
            self.daemon = None
            self.log.close()
            self.log = None
            self.socket.unlink(missing_ok=True)

    def cleanup(self):
        try:
            self.stop()
        finally:
            if not self.args.images:
                for device in reversed(self.devices):
                    subprocess.run(["losetup", "--detach", device], check=True)

    def copy(self, source, name, verify=False):
        if not mount_ready(self.mount):
            raise RuntimeError("refusing rsync to a non-FUSE path")
        args = ["rsync", "-aHAX", "--numeric-ids", "--delete", "--whole-file"]
        if verify:
            args += ["--dry-run", "--checksum", "--itemize-changes"]
        else:
            args += ["--stats"]
        output = run(*args, f"{source}/", f"{self.mount}/")
        (self.args.artifacts / f"{name}-rsync.log").write_text(output)
        if verify and output.strip():
            raise AssertionError(f"rsync verification mismatch: {output[:2000]}")

    def check_links(self, fixture):
        for original, alias in fixture.links:
            left = (self.mount / original).stat()
            right = (self.mount / alias).stat()
            if left.st_ino != right.st_ino or left.st_nlink < 2:
                raise AssertionError(f"hardlink mismatch: {original} {alias}")

    def ensure_writable(self):
        path = self.mount / ".post-copy"
        path.write_bytes(b"post-copy")
        renamed = path.with_suffix(".renamed")
        path.rename(renamed)
        with renamed.open("ab") as file:
            file.write(b"-append")
            file.flush()
            os.fsync(file.fileno())
        assert renamed.read_bytes() == b"post-copy-append"
        renamed.unlink()


def qualification(args, work):
    source = work / "source"
    source.mkdir()
    fixture = Fixture(source)
    pool = Pool(args, work)
    try:
        pool.allocate()
        pool.start(8, "initial")
        initial = pool.control("info")
        pool.record("initial", initial)
        assert initial["deferred_metadata"], initial
        changed = pool.control("reconfigure", "--add", pool.devices[8], "--k", "4", "--m", "5")
        pool.record("ninth-member", changed)
        info = pool.control("info")
        assert len(info["available"]) == 9 and not info["fenced"], info
        assert info["deferred_metadata"], info
        pool.record("post-reconfigure-info", info)
        fixture.grow(args.control_entries)
        pool.copy(source, "control")
        pool.copy(source, "control-verify", verify=True)
        pool.ensure_writable()
        pool.record("control-info", pool.control("info"))
        fixture.grow(args.entries)
        assert fixture.bytes >= args.min_bytes, fixture.bytes
        pool.record("fixture", {"entries": fixture.count, "unique_payload_bytes": fixture.bytes})
        pool.copy(source, "large")
        pool.copy(source, "large-verify", verify=True)
        pool.check_links(fixture)
        pool.ensure_writable()
        pool.record("large-info", pool.control("info"))
        # Real mounted maintenance, followed by additional writes and
        # incremental rsync. No offline format or replacement.
        for cycle in range(2):
            pool.record(f"compact-{cycle}", pool.control("compact-metadata"))
            pool.record(f"reclaim-{cycle}", pool.control("reclaim-metadata"))
            pool.ensure_writable()
        assert fixture.last is not None
        with fixture.last.open("ab") as file:
            file.write(b"incremental-390")
        os.setxattr(fixture.last, "user.argosfs-390", b"incremental")
        pool.copy(source, "incremental")
        pool.copy(source, "incremental-verify", verify=True)
        pool.check_links(fixture)
        pool.record("mounted-health", pool.control("health"))
        pool.record("mounted-audit", pool.control("audit"))
        pool.stop()
        selector = [pool.selector, ",".join(pool.devices)]
        (args.artifacts / "offline-audit.log").write_text(
            pool.command("managed", "audit", *selector))
        scrub = json.loads(pool.command(
            "scrub", "--backend", "loop" if args.images else "raw", *selector
        ))
        pool.record("payload-scrub", scrub)
        assert scrub["complete"] and scrub["failed"] == 0 and scrub["damaged"] == 0, scrub
        pool.start(9, "reopen")
        pool.copy(source, "reopen-verify", verify=True)
        pool.check_links(fixture)
        pool.ensure_writable()
        pool.record("reopen-health", pool.control("health"))
        pool.stop()
        pool.record("result", {"status": "passed", "peak_mount_rss_bytes": pool.peak_rss})
    except BaseException as error:
        (args.artifacts / "failure.log").write_text(str(error) + "\n")
        if pool.daemon is not None and pool.daemon.poll() is None:
            for name in ("info", "health"):
                try:
                    pool.record(f"failure-{name}", pool.control(name, timeout=30))
                except Exception as error:
                    pool.record(f"failure-{name}", {"error": str(error)})
        pool.record("result", {"status": "failed", "peak_mount_rss_bytes": pool.peak_rss})
        raise
    finally:
        pool.cleanup()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--entries", type=int, default=333_000)
    parser.add_argument("--control-entries", type=int, default=18_206)
    parser.add_argument("--min-bytes", type=int, default=9_200_000_000)
    parser.add_argument("--member-bytes", type=int, default=31_300_000_256)
    parser.add_argument("--images", action="store_true",
                        help="Use regular loop images for local smoke testing")
    args = parser.parse_args()
    if (not 0 < args.control_entries < args.entries or args.min_bytes < 0
            or args.member_bytes <= 0 or args.member_bytes % 512):
        parser.error("invalid fixture size")
    args.artifacts = args.artifacts.resolve()
    args.artifacts.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="argosfs-390-") as work:
        qualification(args, Path(work))


if __name__ == "__main__":
    main()
