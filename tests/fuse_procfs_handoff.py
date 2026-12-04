#!/usr/bin/env python3
"""Exercise non-root FUSE credentials across an initramfs-style procfs move.

Run as root in a private mount namespace, never in the host mount namespace.
"""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def run(*args, **kwargs):
    return subprocess.run(args, check=True, timeout=30, **kwargs)


def verify(mount, write):
    # Start a new process after the move: neither a cached group list nor an
    # already-open file descriptor can make the test pass.
    code = """
from pathlib import Path
import socket
import sys

root = Path(sys.argv[1])
assert (root / "etc/public").read_text() == "public"
assert (root / "etc/group").read_text() == "group"
try:
    (root / "etc/private").read_text()
except PermissionError:
    pass
else:
    raise AssertionError("private file readable by unrelated user")
if sys.argv[2] == "rw":
    with socket.socket(socket.AF_UNIX) as server:
        path = root / "tmp/run/ubus/ubus.sock"
        server.bind(str(path))
        assert path.is_socket()
        path.unlink()
"""
    run(sys.executable, "-c", code, str(mount), write,
        user=81, group=81, extra_groups=[82])
    run(sys.executable, "-c", """
import sys
try:
    open(sys.argv[1]).read()
except PermissionError:
    pass
else:
    raise AssertionError("supplementary group permission leaked")
""", str(mount / "etc/group"), user=81, group=81, extra_groups=[])


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    # Enter the namespace ourselves so the caller cannot accidentally move
    # the host's procfs. exec preserves the namespace for every child.
    original_ns = os.environ.get("ARGOSFS_TEST_PARENT_MOUNT_NS")
    current_ns = os.readlink("/proc/self/ns/mnt")
    if original_ns is None:
        env = dict(os.environ, ARGOSFS_TEST_PARENT_MOUNT_NS=current_ns)
        os.execvpe("unshare", ["unshare", "--mount", "--propagation", "private",
                             sys.executable, str(Path(__file__).resolve()),
                             "--binary", str(args.binary.resolve())], env)

    if current_ns == original_ns or os.geteuid() != 0:
        raise RuntimeError("test requires root in a separate mount namespace")
    # Never move a shared/slave procfs mount, even if called with a stale marker.
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        fields = line.split(" - ", 1)[0].split()
        if fields[4] == "/proc" and any(x.startswith(("shared:", "master:")) for x in fields[6:]):
            raise RuntimeError("procfs mount must have private propagation")

    binary = args.binary.resolve()
    with tempfile.TemporaryDirectory(prefix="argos-proc-") as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        source = root / "source"
        mount = root / "mnt"
        proc_target = root / "proc"
        image = root / "disk.img"
        for path in ("sbin", "etc", "tmp/run/ubus", "proc", "sys", "dev", "run"):
            (source / path).mkdir(parents=True, exist_ok=True)
        mount.mkdir()
        proc_target.mkdir()
        (source / "sbin/init").write_text("#!/bin/sh\nexit 0\n")
        (source / "sbin/init").chmod(0o755)
        for name, mode, gid in (("public", 0o644, 0), ("group", 0o640, 82),
                                ("private", 0o600, 0)):
            path = source / "etc" / name
            path.write_text(name)
            os.chown(path, 0, gid)
            path.chmod(mode)
        os.chown(source / "tmp/run/ubus", 81, 81)
        run(binary, "mkfs", "--backend", "loop", "--images", image, "--k", "1",
            "--m", "0", "--image-size", "67108864", "--pool-name", "proc-handoff",
            stdout=subprocess.DEVNULL)
        run(binary, "import-tree", "--backend", "loop", "--images", image,
            source, "/", stdout=subprocess.DEVNULL)

        for mode in ("rw", "ro"):
            log = root / f"mount-{mode}.log"
            with log.open("w") as stream:
                server = subprocess.Popen([binary, "mount-root", "--backend", "loop",
                                           "--images", image, "--target", mount,
                                           "--mode", mode, "--foreground", "-o",
                                           "allow_other"], stdout=stream,
                                          stderr=subprocess.STDOUT)
            try:
                for _ in range(100):
                    if server.poll() is not None:
                        raise RuntimeError(log.read_text())
                    if subprocess.run(["mountpoint", "-q", mount]).returncode == 0:
                        break
                    time.sleep(0.1)
                else:
                    raise RuntimeError("FUSE mount did not become ready")
                verify(mount, mode)
                run("mount", "--move", "/proc", proc_target)
                try:
                    assert not Path("/proc/self/status").exists()
                    verify(mount, mode)
                    print(f"{mode}: non-root access, group checks and denials survive procfs move", flush=True)
                finally:
                    run("mount", "--move", proc_target, "/proc")
            finally:
                if subprocess.run(["mountpoint", "-q", mount]).returncode == 0:
                    run("fusermount3", "-u", mount)
                if server.poll() is None:
                    try:
                        server.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        server.terminate()
                        server.wait(timeout=10)
                if server.returncode != 0:
                    raise RuntimeError(log.read_text())


if __name__ == "__main__":
    main()
