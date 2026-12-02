#!/usr/bin/env python3
"""Mounted regressions for automatic Linux FUSE writeback caching."""
import argparse
import mmap
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("target/release/argosfs"))
    args = parser.parse_args()
    binary = str(args.binary.resolve())
    with tempfile.TemporaryDirectory(prefix="argosfs-kernel-writeback-") as directory:
        root = Path(directory)
        root.chmod(0o755)
        volume, mount = root / "volume", root / "mount"
        volume.mkdir()
        mount.mkdir()
        subprocess.run([binary, "mkfs", str(volume), "--k", "1", "--m", "0",
                        "--disks", "1", "--compression", "none"],
                       check=True, stdout=subprocess.DEVNULL, timeout=90)

        def start(writeback, *, kernel_permissions=True, direct=False, asynchronous=True):
            command = [binary, "mount", str(volume), str(mount), "--foreground",
                       "-o", "allow_other"]
            if asynchronous:
                command += ["-o", "async"]
            if not kernel_permissions:
                command += ["-o", "nfs4_acl"]
            if direct:
                command += ["-o", "direct_io"]
            if not writeback and kernel_permissions and not direct:
                command += ["-o", "no_kernel_writeback"]
            log_path = root / "mount.log"
            with log_path.open("w") as log:
                server = subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT)
            for _ in range(150):
                if server.poll() is not None:
                    raise RuntimeError(log_path.read_text())
                if subprocess.run(["mountpoint", "-q", str(mount)]).returncode == 0:
                    log = log_path.read_text()
                    enabled = "kernel writeback enabled" in log
                    if asynchronous and "deferred metadata enabled" not in log:
                        stop(server)
                        raise RuntimeError("deferred metadata was not enabled: " + log)
                    if enabled != writeback:
                        stop(server)
                        raise RuntimeError("unexpected kernel writeback negotiation")
                    return server
                time.sleep(0.1)
            server.terminate()
            server.wait(timeout=20)
            raise RuntimeError(log_path.read_text())

        def stop(server):
            try:
                if subprocess.run(["mountpoint", "-q", str(mount)]).returncode == 0:
                    subprocess.run(["fusermount3", "-u", str(mount)], check=True, timeout=20)
                server.wait(timeout=20)
            finally:
                if server.poll() is None:
                    server.terminate()
                    server.wait(timeout=20)

        # pjdfstest chmod/12.t: a write-authorized nonowner must be able
        # to write a set-id file, but must not acquire chmod authority.
        if os.geteuid() == 0:
            for writeback in (False, True):
                server = start(writeback)
                try:
                    setid = mount / "setid-write"
                    setid.write_bytes(b"x")
                    for mode in (0o4777, 0o2777, 0o6777):
                        setid.chmod(mode)
                        subprocess.run([sys.executable, "-c", """
import os, stat, sys
path = sys.argv[1]
try:
    os.chmod(path, 0o777)
except PermissionError:
    pass
else:
    raise AssertionError("nonowner chmod unexpectedly succeeded")
with open(path, "r+b", buffering=0) as f:
    assert f.write(b"y") == 1
    assert stat.S_IMODE(os.fstat(f.fileno()).st_mode) == 0o777
    os.fsync(f.fileno())
""", str(setid)], user=65534, group=65534, extra_groups=[],
                            check=True, timeout=30)
                        assert setid.stat().st_mode & 0o7777 == 0o777
                    setid.unlink()
                finally:
                    stop(server)

        file = mount / "data"
        expected = bytearray(b"A" * 16384)
        server = start(True)
        try:
            file.write_bytes(expected)
            file.chmod(0o222)
        finally:
            stop(server)

        server = start(True)
        try:
            # Remount makes the partial-page fill cold. A nonowner has only
            # write permission and must not obtain a user-visible read or
            # permission to set arbitrary timestamps.
            worker = """
import ctypes, errno, os, sys
path = sys.argv[1]
fd = os.open(path, os.O_WRONLY)
try:
    assert os.pwrite(fd, b"B" * 17, 4091) == 17
    try:
        os.read(fd, 1)
    except OSError as exc:
        assert exc.errno == errno.EBADF
    else:
        raise AssertionError("write-only descriptor allowed user read")
    os.fsync(fd)
    # A writable nonowner can set both timestamps to now. The kernel may
    # encode mtime as a concrete value in writeback mode.
    os.utime(path, None)
    # Exercise precisely the mtime-only, handle-bearing request shape.
    class Timespec(ctypes.Structure):
        _fields_ = [("tv_sec", ctypes.c_long), ("tv_nsec", ctypes.c_long)]
    times = (Timespec * 2)(Timespec(0, (1 << 30) - 2), Timespec(1, 0))
    libc = ctypes.CDLL(None, use_errno=True)
    assert libc.futimens(fd, times) == -1
    assert ctypes.get_errno() in (errno.EPERM, errno.EACCES)
    for target in (path, fd):
        try:
            os.utime(target, ns=(1000000000, 1000000000))
        except PermissionError:
            pass
        else:
            raise AssertionError("nonowner allowed to set explicit timestamps")
finally:
    os.close(fd)
try:
    os.open(path, os.O_RDONLY)
except PermissionError:
    pass
else:
    raise AssertionError("write-only file allowed user read")
"""
            if os.geteuid() == 0:
                subprocess.run([sys.executable, "-c", worker, str(file)], user=65534,
                               group=65534, extra_groups=[], check=True, timeout=30)
            else:
                fd = os.open(file, os.O_WRONLY)
                try:
                    assert os.pwrite(fd, b"B" * 17, 4091) == 17
                    os.fsync(fd)
                finally:
                    os.close(fd)
            expected[4091:4108] = b"B" * 17
            # Do not fsync before seeking: dirty kernel pages may not yet
            # be represented by userspace extents.
            sparse = mount / "dirty-sparse"
            fd = os.open(sparse, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
            try:
                assert os.pwrite(fd, b"data", 4096) == 4
                assert os.lseek(fd, 4096, os.SEEK_DATA) == 4096
                os.posix_fallocate(fd, 0, 32768)
                data = os.lseek(fd, 0, os.SEEK_DATA)
                assert data <= 4096
                assert os.lseek(fd, data, os.SEEK_HOLE) >= 4100
                assert os.pread(fd, 4, 4096) == b"data"
            finally:
                os.close(fd)
                sparse.unlink()
            # Overlapping non-EOF dirty writes, truncate and sparse extension
            # must remain visible through a separate reader before the barrier.
            overlay = mount / "dirty-overlap"
            model = bytearray(b"A" * (128 * 1024))
            with overlay.open("w+b") as handle:
                handle.write(model)
                handle.flush()
                for offset, patch in [(65521, b"B" * 4099), (66000, b"C" * 173), (200000, b"D" * 11)]:
                    assert os.pwrite(handle.fileno(), patch, offset) == len(patch)
                    if offset + len(patch) > len(model):
                        model.extend(b"\0" * (offset + len(patch) - len(model)))
                    model[offset:offset + len(patch)] = patch
                    assert overlay.read_bytes() == model
                os.ftruncate(handle.fileno(), 70001)
                del model[70001:]
                os.ftruncate(handle.fileno(), 131072)
                model.extend(b"\0" * (131072 - len(model)))
                assert overlay.read_bytes() == model
                os.fsync(handle.fileno())
            assert overlay.read_bytes() == model
            file.chmod(0o600)
            assert file.read_bytes() == expected
            with file.open("r+b") as handle:
                with mmap.mmap(handle.fileno(), 0) as mapped:
                    mapped[8190:8201] = b"C" * 11
                    mapped.flush()
                os.fsync(handle.fileno())
            expected[8190:8201] = b"C" * 11
            os.truncate(file, 9000)
            expected = expected[:9000]
            with file.open("ab") as handle:
                handle.write(b"append")
                handle.flush()
                os.fsync(handle.fileno())
            expected += b"append"
            fd = os.open(file, os.O_WRONLY | os.O_SYNC)
            dup = os.dup(fd)
            try:
                assert os.pwrite(fd, b"SYNC", 32) == 4
                os.close(dup)
                dup = None
                assert os.pwrite(fd, b"ok", 36) == 2
            finally:
                if dup is not None:
                    os.close(dup)
                os.close(fd)
            expected[32:38] = b"SYNCok"
            assert file.read_bytes() == expected
            fd = os.open(file, os.O_RDWR)
            try:
                os.unlink(file)
                os.pwrite(fd, b"Z", 0)
                os.fsync(fd)
                assert os.pread(fd, 1, 0) == b"Z"
            finally:
                os.close(fd)
            file.write_bytes(expected)
            with file.open("rb") as handle:
                os.fsync(handle.fileno())
        finally:
            stop(server)
        # Durability boundary on an auto mount. A writable mount always defers
        # publication; what decides the boundary is whether the kernel forwards
        # filesystem-wide sync to the daemon. Only a server holding
        # CAP_SYS_ADMIN in the initial user namespace is offered FUSE_HAS_SYNCFS,
        # so a container or unit-test runner cannot reach it. In that case a
        # process `syncfs()` never arrives and the mount says so; the honoured
        # boundaries are per-file/directory fsync and clean unmount, and the
        # test must assert the boundary the mount actually documents rather than
        # assume one the kernel does not provide.
        # Directory fsync on an explicit asynchronous mount, then clean unmount.
        # A clean unmount or a second barrier would mask a missing boundary.
        for asynchronous, name in [(False, "fsyncdir-durable")]:
            server = start(False, asynchronous=asynchronous)
            try:
                durable = mount / name
                durable.write_bytes(b"pool-wide durability")
                fd = os.open(mount, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    os.fsync(fd)
                finally:
                    os.close(fd)
                server.kill()
                server.wait(timeout=20)
            finally:
                stop(server)
            server = start(False)
            try:
                assert (mount / name).read_bytes() == b"pool-wide durability"
            finally:
                stop(server)
        server = start(False)
        try:
            assert (mount / "dirty-overlap").read_bytes() == model
            assert file.read_bytes() == expected
        finally:
            stop(server)
        for options in ({"kernel_permissions": False}, {"direct": True}):
            server = start(False, **options)
            try:
                assert file.read_bytes() == expected
            finally:
                stop(server)
        print("kernel writeback mounted regression passed")


if __name__ == "__main__":
    main()
