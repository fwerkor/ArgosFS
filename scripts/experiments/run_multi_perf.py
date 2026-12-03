"""Mount only fresh, private benchmark images; never discover or format host disks."""
from contextlib import ExitStack
import os
from pathlib import Path
import subprocess
import time

from perf_topologies import Case


def measure(r, case: Case, out, mode, work, file_mib, small_files):
    fs = case.fs
    md = fs.endswith("-md")
    tools = {
        "argosfs": ("fusermount3",),
        "zfs": ("zpool", "zfs", "modprobe"),
        "btrfs": ("mkfs.btrfs", "losetup"),
        "bcachefs": ("bcachefs", "losetup", "modprobe"),
        "ext4-md": ("mdadm", "mkfs.ext4", "losetup", "modprobe"),
        "xfs-md": ("mdadm", "mkfs.xfs", "losetup", "modprobe"),
    }[fs]
    missing = [tool for tool in (*tools, "mountpoint", "mount", "umount") if not r.command(tool)]
    if missing:
        r.skip(out, mode, case.name, "missing commands: " + ", ".join(missing))
        return
    if fs == "argosfs" and not Path("/dev/fuse").exists():
        r.skip(out, mode, case.name, "/dev/fuse unavailable")
        return
    if fs in ("zfs", "bcachefs") or md:
        module = case.layout if md else fs
        if module in ("raid5", "raid6"):
            module = "raid456"
        probe = r.run(r.privileged(["modprobe", module]), check=False)
        available = (fs in ("zfs", "bcachefs") and
                     fs in Path("/proc/filesystems").read_text().split())
        if probe.returncode and not available:
            r.skip(out, mode, case.name, f"{module} kernel module unavailable: {probe.stderr.strip()}")
            return

    def checked(args, privileged=True):
        cmd = r.privileged(args) if privileged else args
        result = r.run(cmd, check=False)
        if result.returncode:
            raise RuntimeError(f"{' '.join(args)}: {result.stderr.strip() or result.stdout.strip()}")
        return result.stdout.strip()

    def unmount(root):
        r.unmount(root)
        if r.run(["mountpoint", "-q", str(root)], check=False).returncode == 0:
            raise RuntimeError(f"mount still active: {root}")

    directory = (work / case.name).resolve()
    directory.mkdir()
    root = directory / "mnt"
    root.mkdir()
    images = [directory / f"member-{i}.img" for i in range(case.disks)]
    # Sparse, equal-sized members; enough room for filesystem metadata and RAID.
    size = 1024 * 1024**2
    clean = False
    try:
        with ExitStack() as stack:
            for image in images:
                with image.open("xb") as stream:
                    stream.truncate(size)
            if fs == "argosfs":
                selector = ["--backend", "loop", "--images", ",".join(map(str, images))]
                exe = str(r.binary())
                checked([exe, "mkfs", *selector, "--pool-name", "perf",
                         "--k", str(case.k), "--m", str(case.m), "--compression", "none",
                         "--force"], privileged=False)
                seed = directory / "seed"
                for name in ("dev", "proc", "run", "sys"):
                    (seed / name).mkdir(parents=True)
                checked([exe, "import-tree", *selector, str(seed), "/"], privileged=False)
                log = stack.enter_context((directory / "mount.log").open("w+"))
                proc = subprocess.Popen([exe, "mount-root", *selector, "--target", str(root),
                                         "--foreground"], cwd=r.REPO, stdout=log, stderr=log)
                def stop():
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait()
                stack.callback(stop)
                stack.callback(unmount, root)
                r.wait_for_mount(root, proc)
            elif fs == "zfs":
                pool = f"argosperf_{os.getpid()}_{r.CURRENT_ITERATION}_{case.topology.replace('-', '_')}"
                paths = list(map(str, images))
                if case.layout == "mirror pairs":
                    paths = ["mirror", *paths[:2], "mirror", *paths[2:]]
                elif case.layout != "stripe":
                    paths = [case.layout, *paths]
                checked(["zpool", "create", "-f", "-o", "cachefile=none", "-o", "ashift=12",
                         "-O", "compression=off", "-m", str(root), pool, *paths])
                stack.callback(checked, ["zpool", "destroy", "-f", pool])
            else:
                devices = []
                for image in images:
                    device = checked(["losetup", "--find", "--show", str(image)])
                    if not device.startswith("/dev/loop"):
                        raise RuntimeError(f"unexpected loop device: {device}")
                    devices.append(device)
                    stack.callback(checked, ["losetup", "-d", device])
                if md:
                    array = f"/dev/md/argosperf_{os.getpid()}_{r.CURRENT_ITERATION}"
                    # --assume-clean: fresh zero-filled members, no competing initial resync.
                    checked(["mdadm", "--create", array, "--run", "--metadata=1.2",
                             "--assume-clean", "--level=" + case.layout,
                             "--raid-devices=" + str(case.disks), *devices])
                    stack.callback(checked, ["mdadm", "--stop", array])
                    kind = fs.split("-")[0]
                    checked(["mkfs." + kind, "-F" if kind == "ext4" else "-f", array])
                    source = array
                elif fs == "btrfs":
                    metadata = "raid0" if case.layout == "raid0" else (
                        "raid1c3" if case.layout == "raid6" else "raid1" if case.layout == "raid5" else case.layout)
                    checked(["mkfs.btrfs", "-f", "-q", "-d", case.layout, "-m", metadata, *devices])
                    source, kind = devices[0], fs
                else:
                    replicas = case.layout.split("=")[1]
                    checked(["bcachefs", "format", "--force", "--compression=none",
                             "--data_replicas=" + replicas, "--metadata_replicas=" + replicas,
                             "--data_replicas_required=" + replicas, "--metadata_replicas_required=" + replicas,
                             *devices])
                    source, kind = ":".join(devices), fs
                checked(["mount", "-t", kind, source, str(root)])
                stack.callback(unmount, root)
            checked(["mountpoint", "-q", str(root)], privileged=False)
            if fs != "argosfs":
                checked(["chown", f"{os.getuid()}:{os.getgid()}", str(root)])
            started = time.perf_counter()
            metrics = r.workload(root, file_mib=file_mib, small_files=small_files)
            metrics.update(mode=mode, scenario=case.name, status="passed",
                           elapsed_sec=time.perf_counter()-started, topology=case.topology,
                           devices=case.disks, layout=case.layout, member_bytes=size)
        clean = True
        r.emit(out, metrics)
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as err:
        r.failed(out, mode, case.name, str(err))
    finally:
        # Do not remove images behind a mounted filesystem.
        if clean:
            for image in images:
                image.unlink(missing_ok=True)
