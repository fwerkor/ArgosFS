#!/usr/bin/env python3
"""Exercise ordered ACL grants and denials through the Linux VFS, not just the daemon."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

ACL = "system.argosfs.nfs4_acl"
OTHER = 65534


def ace(kind, principal, permissions):
    return {"ace_type": kind, "principal": principal,
            "permissions": permissions, "flags": []}


def set_acl(path, entries):
    os.setxattr(path, ACL, json.dumps({"entries": entries}).encode())


def as_other(code, *paths):
    subprocess.run([sys.executable, "-c", code, *map(str, paths)],
                   user=OTHER, group=OTHER, extra_groups=[], check=True, timeout=30)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("target/release/argosfs"))
    args = parser.parse_args()
    binary = args.binary.resolve()
    if os.geteuid() != 0:
        raise RuntimeError("ordered ACL qualification requires root and cross-user access")
    with tempfile.TemporaryDirectory(prefix="argosfs-ordered-acl-") as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        volume, mount = root / "volume", root / "mount"
        volume.mkdir()
        mount.mkdir()
        subprocess.run([binary, "mkfs", volume, "--k", "1", "--m", "0", "--disks", "1"],
                       check=True, timeout=90, stdout=subprocess.DEVNULL)

        def start(readonly=False):
            options = "allow_other,nfs4_acl" + (",ro" if readonly else "")
            log = (root / "mount.log").open("w")
            server = subprocess.Popen([binary, "mount", volume, mount, "--foreground",
                                       "-o", options], stdout=log, stderr=subprocess.STDOUT)
            log.close()
            for _ in range(150):
                if server.poll() is not None:
                    raise RuntimeError((root / "mount.log").read_text())
                if subprocess.run(["mountpoint", "-q", mount]).returncode == 0:
                    return server
                time.sleep(0.1)
            server.terminate()
            server.wait(timeout=20)
            raise RuntimeError("mount did not become ready")

        def stop(server):
            try:
                subprocess.run(["fusermount3", "-u", mount], check=True, timeout=20)
                assert server.wait(timeout=20) == 0
            finally:
                if server.poll() is None:
                    server.terminate()
                    server.wait(timeout=20)

        principal = f"uid:{OTHER}"
        grant = mount / "grant"
        deny = mount / "deny"
        server = start()
        try:
            grant.write_bytes(b"granted")
            grant.chmod(0)
            set_acl(grant, [ace("allow", principal,
                                ["read-data", "read-attributes", "synchronize"])])
            deny.write_bytes(b"denied")
            deny.chmod(0o777)
            set_acl(deny, [ace("deny", principal, ["read-data"]),
                           ace("allow", "EVERYONE@", ["all"])])

            # The daemon enforces mode bits for nodes without an ordered ACL.
            plain = mount / "plain"
            plain.write_bytes(b"ordinary")
            plain.chmod(0o600)
            as_other("""
import os, sys
grant, deny, plain = sys.argv[1:]
assert os.stat(grant).st_mode & 0o777 == 0
assert open(grant, "rb").read() == b"granted"
for path in (deny, plain):
    try:
        open(path, "rb")
    except PermissionError:
        pass
    else:
        raise AssertionError(f"unauthorized read: {path}")
try:
    open(grant, "wb")
except PermissionError:
    pass
else:
    raise AssertionError("read-only ACE allowed truncation")
""", grant, deny, plain)

            # Delegation of WRITE_ACL must not require inode ownership.
            delegate = mount / "delegate"
            delegate.write_bytes(b"delegate")
            delegate.chmod(0)
            set_acl(delegate, [ace("allow", principal,
                                  ["read-acl", "write-acl", "read-attributes"])])
            as_other("""
import json, os, sys
path, = sys.argv[1:]
name = "system.argosfs.nfs4_acl"
acl = json.loads(os.getxattr(path, name))
acl["entries"][0]["permissions"] += ["read-data", "synchronize"]
os.setxattr(path, name, json.dumps(acl).encode())
assert open(path, "rb").read() == b"delegate"
""", delegate)

            # An explicit DENY must not be silently bypassed by root on delete.
            protected = mount / "protected"
            protected.write_bytes(b"protected")
            set_acl(protected, [ace("deny", "EVERYONE@", ["delete"]),
                                ace("allow", "EVERYONE@", ["all"])])
            try:
                protected.unlink()
            except PermissionError:
                pass
            else:
                raise AssertionError("root bypassed explicit delete deny")
        finally:
            stop(server)

        server = start(readonly=True)
        try:
            as_other("""
import sys
assert open(sys.argv[1], "rb").read() == b"granted"
try:
    open(sys.argv[2], "rb")
except PermissionError:
    pass
else:
    raise AssertionError("read-only mount bypassed ordered deny")
""", grant, deny)
        finally:
            stop(server)

        # Never enable a timestamp-trusting writeback mode without kernel DAC.
        for option in ("kernel_writeback", "default_permissions"):
            result = subprocess.run([binary, "mount", volume, mount, "--foreground",
                                     "-o", f"nfs4_acl,{option}"],
                                    capture_output=True, timeout=20)
            assert result.returncode != 0, result.stdout
        print("ordered ACL mounted regression passed")


if __name__ == "__main__":
    main()
