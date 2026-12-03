#!/usr/bin/env python3
import ctypes
import concurrent.futures
import errno
import multiprocessing
import mmap
import os
import socket
import pwd
import stat
import sys
import threading
import time


def log(status, check, message=""):
    print(
        f'{{"suite":"mounted-fuse-ops","status":"{status}",'
        f'"check":"{check}","message":"{message}"}}',
        flush=True,
    )


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def require_cross_user():
    return os.environ.get("ARGOSFS_REQUIRE_CROSS_USER", "0") == "1"


def nobody_identity():
    try:
        entry = pwd.getpwnam("nobody")
    except KeyError as exc:
        if require_cross_user():
            raise AssertionError("nobody user unavailable for mandatory cross-user checks") from exc
        return None
    return entry.pw_uid, entry.pw_gid


def run_as_identity(uid, gid, action, supplementary_groups=None):
    read_fd, write_fd = os.pipe()
    child = os.fork()
    if child == 0:
        os.close(read_fd)
        try:
            os.setgroups(supplementary_groups or [])
            os.setgid(gid)
            os.setuid(uid)
            action()
        except BaseException as exc:
            os.write(write_fd, repr(exc).encode("utf-8", "backslashreplace")[:4096])
            os._exit(1)
        os._exit(0)
    os.close(write_fd)
    message = b""
    while True:
        chunk = os.read(read_fd, 4096)
        if not chunk:
            break
        message += chunk
    os.close(read_fd)
    _, status_code = os.waitpid(child, 0)
    return status_code, message.decode("utf-8", "replace")


def require_identity_action(uid, gid, action, description, supplementary_groups=None):
    status_code, message = run_as_identity(uid, gid, action, supplementary_groups)
    require(
        os.WIFEXITED(status_code) and os.WEXITSTATUS(status_code) == 0,
        f"{description} failed for uid={uid} gid={gid}: {message}",
    )


def expect_permission_denied(action):
    try:
        action()
    except OSError as exc:
        if exc.errno in (errno.EACCES, errno.EPERM):
            return
        raise AssertionError(f"unexpected denial errno={exc.errno}") from exc
    raise AssertionError("operation unexpectedly succeeded")


def path(root, *parts):
    return os.path.join(root, *parts)


def check_file_io(root):
    p = path(root, b"io.bin")
    fd = os.open(p, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o640)
    try:
        require(os.write(fd, b"hello") == 5, "short write")
        os.lseek(fd, 0, os.SEEK_SET)
        require(os.read(fd, 5) == b"hello", "read-after-write mismatch")
        os.ftruncate(fd, 2)
        os.lseek(fd, 0, os.SEEK_SET)
        require(os.read(fd, 8) == b"he", "truncate shrink mismatch")
        os.ftruncate(fd, 8)
        os.lseek(fd, 0, os.SEEK_SET)
        require(os.read(fd, 8) == b"he\x00\x00\x00\x00\x00\x00", "truncate grow mismatch")
        os.fsync(fd)
    finally:
        os.close(fd)
    os.sync()
    log("passed", "create-read-write-truncate-fsync")


def check_metadata(root):
    p = path(root, b"metadata.txt")
    with open(p, "wb") as f:
        f.write(b"metadata")
    os.chmod(p, 0o600)
    st = os.stat(p)
    require(stat.S_IMODE(st.st_mode) == 0o600, f"chmod mode is {oct(stat.S_IMODE(st.st_mode))}")

    atime_ns = 1_700_000_101_123_456_789
    mtime_ns = 1_700_000_102_987_654_321
    os.utime(p, ns=(atime_ns, mtime_ns))
    st = os.stat(p)
    require(abs(st.st_mtime_ns - mtime_ns) < 1_000_000, f"mtime mismatch {st.st_mtime_ns} != {mtime_ns}")
    require(abs(st.st_atime_ns - atime_ns) < 1_000_000, "atime was not updated close to requested value")

    try:
        os.chown(p, os.getuid(), os.getgid())
        st = os.stat(p)
        require(st.st_uid == os.getuid() and st.st_gid == os.getgid(), "chown to current uid/gid mismatch")
        log("passed", "chown")
    except PermissionError:
        log("skipped", "chown", "current user is not permitted to chown")

    log("passed", "chmod-utimens-stat")


def check_xattrs(root):
    p = path(root, b"xattr.txt")
    with open(p, "wb") as f:
        f.write(b"xattrs")
    os.setxattr(p, b"user.argosfs.compat", b"value-\x00-bytes")
    require(os.getxattr(p, b"user.argosfs.compat") == b"value-\x00-bytes", "xattr value mismatch")
    require(b"user.argosfs.compat" in [os.fsencode(x) for x in os.listxattr(p)], "xattr missing from listxattr")
    log("passed", "xattrs")



def check_xattr_lifecycle(root):
    p = path(root, b"xattr-lifecycle.txt")
    with open(p, "wb") as f:
        f.write(b"xattr lifecycle")
    name = b"user.argosfs.lifecycle"
    os.setxattr(p, name, b"first", flags=os.XATTR_CREATE)
    require(os.getxattr(p, name) == b"first", "XATTR_CREATE value mismatch")
    try:
        os.setxattr(p, name, b"duplicate", flags=os.XATTR_CREATE)
    except OSError as exc:
        require(exc.errno == errno.EEXIST, f"duplicate XATTR_CREATE errno={exc.errno}")
    else:
        raise AssertionError("duplicate XATTR_CREATE unexpectedly succeeded")
    os.setxattr(p, name, b"second", flags=os.XATTR_REPLACE)
    require(os.getxattr(p, name) == b"second", "XATTR_REPLACE value mismatch")
    missing = b"user.argosfs.missing"
    try:
        os.setxattr(p, missing, b"value", flags=os.XATTR_REPLACE)
    except OSError as exc:
        require(exc.errno in (errno.ENODATA, getattr(errno, "ENOATTR", errno.ENODATA)), f"missing XATTR_REPLACE errno={exc.errno}")
    else:
        raise AssertionError("missing XATTR_REPLACE unexpectedly succeeded")
    os.removexattr(p, name)
    require(name not in [os.fsencode(item) for item in os.listxattr(p)], "removed xattr remained listed")
    try:
        os.getxattr(p, name)
    except OSError as exc:
        require(exc.errno in (errno.ENODATA, getattr(errno, "ENOATTR", errno.ENODATA)), f"removed xattr errno={exc.errno}")
    else:
        raise AssertionError("removed xattr remained readable")
    log("passed", "xattr-create-replace-remove-errors")


def check_directory_and_special_nodes(root):
    nested = path(root, b"directory-lifecycle")
    os.mkdir(nested, 0o750)
    child = path(nested, b"child")
    with open(child, "wb") as f:
        f.write(b"child")
    try:
        os.rmdir(nested)
    except OSError as exc:
        require(exc.errno in (errno.ENOTEMPTY, errno.EEXIST), f"non-empty rmdir errno={exc.errno}")
    else:
        raise AssertionError("non-empty directory was removed")
    os.unlink(child)
    os.rmdir(nested)
    require(not os.path.exists(nested), "empty directory was not removed")

    fifo = path(root, b"compat.fifo")
    os.mkfifo(fifo, 0o620)
    require(stat.S_ISFIFO(os.lstat(fifo).st_mode), "mkfifo did not create a FIFO")
    os.unlink(fifo)

    sock_path = path(root, b"compat.sock")
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        server.bind(sock_path)
        require(stat.S_ISSOCK(os.lstat(sock_path).st_mode), "AF_UNIX bind did not create a socket node")
    finally:
        server.close()
        if os.path.lexists(sock_path):
            os.unlink(sock_path)
    log("passed", "mkdir-rmdir-unlink-fifo-unix-socket")


def check_advanced_file_io(root):
    source = path(root, b"advanced-source.bin")
    destination = path(root, b"advanced-destination.bin")
    payload = b"0123456789abcdef" * 512
    fd = os.open(source, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o640)
    try:
        require(os.pwrite(fd, payload, 4096) == len(payload), "short positioned write")
        require(os.pread(fd, len(payload), 4096) == payload, "positioned read mismatch")
        os.posix_fallocate(fd, 0, 32 * 1024)
        require(os.fstat(fd).st_size == 32 * 1024, "posix_fallocate size mismatch")
        data_offset = os.lseek(fd, 0, os.SEEK_DATA)
        hole_offset = os.lseek(fd, data_offset, os.SEEK_HOLE)
        require(data_offset <= 4096, f"unexpected SEEK_DATA offset {data_offset}")
        require(hole_offset >= 4096 + len(payload), f"unexpected SEEK_HOLE offset {hole_offset}")
        with mmap.mmap(fd, 4096, access=mmap.ACCESS_WRITE, offset=4096) as mapping:
            require(mapping[:16] == payload[:16], "mmap read mismatch")
            mapping[0:4] = b"MMAP"
            mapping.flush()
        require(os.pread(fd, 4, 4096) == b"MMAP", "mmap write mismatch")
        os.fdatasync(fd)
    finally:
        os.close(fd)

    src_fd = os.open(source, os.O_RDONLY)
    dst_fd = os.open(destination, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    try:
        copied = os.copy_file_range(src_fd, dst_fd, 4096, 4096, 2048)
        require(copied == 4096, f"copy_file_range copied {copied} bytes")
        require(os.pread(dst_fd, 4, 2048) == b"MMAP", "copy_file_range content mismatch")
        os.fsync(dst_fd)
    finally:
        os.close(src_fd)
        os.close(dst_fd)

    statfs = os.statvfs(root)
    require(statfs.f_blocks > 0 and statfs.f_bsize > 0, "statvfs returned an empty filesystem")
    require(os.access(source, os.R_OK), "os.access denied a readable file")
    os.chmod(source, 0)
    if os.geteuid() != 0:
        require(not os.access(source, os.R_OK), "os.access allowed mode-000 file")
    os.chmod(source, 0o640)
    log("passed", "pread-pwrite-fallocate-seek-mmap-copy-file-range-statvfs-access")


def check_open_file_rename_and_unlink(root):
    rename_source = path(root, b"open-rename-source")
    rename_destination = path(root, b"open-rename-destination")
    fd = os.open(rename_source, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    try:
        os.write(fd, b"open rename")
        os.rename(rename_source, rename_destination)
        os.lseek(fd, 0, os.SEEK_SET)
        require(os.read(fd, 64) == b"open rename", "renamed open file became unreadable")
        os.pwrite(fd, b"!", len(b"open rename"))
        os.fsync(fd)
    finally:
        os.close(fd)
    with open(rename_destination, "rb") as f:
        require(f.read() == b"open rename!", "open-file rename update mismatch")

    unlink_path = path(root, b"open-unlink")
    fd = os.open(unlink_path, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600)
    try:
        os.write(fd, b"open unlink")
        os.unlink(unlink_path)
        require(not os.path.exists(unlink_path), "unlinked name still exists")
        os.lseek(fd, 0, os.SEEK_SET)
        require(os.read(fd, 64) == b"open unlink", "unlinked open file became unreadable")
        os.pwrite(fd, b"!", len(b"open unlink"))
        os.fsync(fd)
    finally:
        os.close(fd)
    require(not os.path.exists(unlink_path), "unlinked inode was recreated after close")
    log("passed", "open-file-rename-unlink-writeback")


def check_links(root):
    target = path(root, b"target.txt")
    with open(target, "wb") as f:
        f.write(b"link target")

    symlink = path(root, b"symlink")
    os.symlink(b"target.txt", symlink)
    require(os.readlink(symlink) == b"target.txt", "readlink mismatch")

    hardlink = path(root, b"hardlink.txt")
    os.link(target, hardlink)
    a = os.stat(target)
    b = os.stat(hardlink)
    require(a.st_ino == b.st_ino, f"hardlink inode mismatch {a.st_ino} != {b.st_ino}")
    require(a.st_nlink >= 2 and b.st_nlink >= 2, "hardlink count was not updated")
    log("passed", "symlink-readlink-hardlink-inode")


def check_non_utf8(root):
    name = b"name-\xff-\xfe.bin"
    p = path(root, name)
    with open(p, "wb") as f:
        f.write(b"bytes path")
    require(name in os.listdir(root), "non-UTF-8 filename missing from readdir")
    with open(p, "rb") as f:
        require(f.read() == b"bytes path", "non-UTF-8 filename read mismatch")
    log("passed", "non-utf8-filenames")


def renameat2(src, dst, flags):
    libc = ctypes.CDLL(None, use_errno=True)
    rename = getattr(libc, "renameat2", None)
    if rename is None:
        raise AssertionError("renameat2 libc wrapper required for Linux qualification")
    rename.restype = ctypes.c_int
    rename.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
    return 0 if rename(-100, src, -100, dst, flags) == 0 else ctypes.get_errno()


def check_rename(root):
    src = path(root, b"rename-src")
    dst = path(root, b"rename-dst")
    with open(src, "wb") as f:
        f.write(b"src")
    with open(dst, "wb") as f:
        f.write(b"dst")
    os.rename(src, dst)
    with open(dst, "rb") as f:
        require(f.read() == b"src", "rename overwrite did not replace destination")

    nr_src = path(root, b"rename-noreplace-src")
    nr_dst = path(root, b"rename-noreplace-dst")
    with open(nr_src, "wb") as f:
        f.write(b"src")
    with open(nr_dst, "wb") as f:
        f.write(b"dst")
    err = renameat2(nr_src, nr_dst, 1)
    require(err == errno.EEXIST, f"RENAME_NOREPLACE returned {err}")
    require(os.path.exists(nr_src), "RENAME_NOREPLACE removed source on EEXIST")
    with open(nr_dst, "rb") as f:
        require(f.read() == b"dst", "RENAME_NOREPLACE overwrote destination")
    log("passed", "rename-noreplace")
    left_ino = os.stat(nr_src).st_ino
    right_ino = os.stat(nr_dst).st_ino
    err = renameat2(nr_src, nr_dst, 2)
    require(err == 0, f"RENAME_EXCHANGE returned {err}")
    require(os.stat(nr_src).st_ino == right_ino and os.stat(nr_dst).st_ino == left_ino,
            "RENAME_EXCHANGE did not preserve inode identities")
    with open(nr_src, "rb") as f:
        require(f.read() == b"dst", "RENAME_EXCHANGE lost right payload")
    with open(nr_dst, "rb") as f:
        require(f.read() == b"src", "RENAME_EXCHANGE lost left payload")
    log("passed", "rename-exchange")

    log("passed", "rename-overwrite")


def check_readdirplus_permission(root, identity=None, check_metadata=True):
    if os.geteuid() != 0:
        if require_cross_user():
            raise AssertionError("mandatory readdirplus permission check must run as root")
        log("skipped", "readdirplus-search-permission", "requires root to switch uid and gid")
        return
    if not require_cross_user():
        log("skipped", "readdirplus-search-permission", "requires an allow_other test mount")
        return
    identity = identity or nobody_identity()
    if identity is None:
        log("skipped", "readdirplus-search-permission", "nobody user unavailable")
        return
    nobody_uid, nobody_gid = identity

    readable = path(root, b"readable-no-search")
    os.mkdir(readable, 0o700)
    readable_child = path(readable, b"visible-name")
    with open(readable_child, "wb") as f:
        f.write(b"name")
    os.chown(readable, nobody_uid, nobody_gid)
    os.chmod(readable, 0o400)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: require(os.listdir(readable) == [b"visible-name"], "directory listing mismatch"),
        "readable directory listing without search permission",
    )
    if not check_metadata:
        return

    time.sleep(5.1)

    def expect_scandir_metadata_denied():
        try:
            entries = list(os.scandir(readable))
        except PermissionError:
            return
        require(len(entries) == 1, "scandir entry count mismatch")
        expect_permission_denied(lambda: entries[0].stat(follow_symlinks=False))

    require_identity_action(
        nobody_uid,
        nobody_gid,
        expect_scandir_metadata_denied,
        "directory metadata denial without search permission",
    )
    log("passed", "readdirplus-search-permission")


def check_permission_enforcement(root):
    if os.geteuid() != 0:
        if require_cross_user():
            raise AssertionError("mandatory permission checks must run as root")
        log("skipped", "cross-user-permissions", "requires root to switch uid and gid")
        return
    if not require_cross_user():
        log("skipped", "cross-user-permissions", "requires an allow_other test mount")
        return
    identity = nobody_identity()
    if identity is None:
        log("skipped", "cross-user-permissions", "nobody user unavailable")
        return
    nobody_uid, nobody_gid = identity

    private = path(root, b"private-root.txt")
    with open(private, "wb") as f:
        f.write(b"private")
    os.chown(private, 0, 0)
    os.chmod(private, 0o600)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: expect_permission_denied(lambda: open(private, "rb").close()),
        "other-user read denial on mode 0600",
    )
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: expect_permission_denied(lambda: open(private, "ab").close()),
        "other-user write denial on mode 0600",
    )

    os.chmod(private, 0o644)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: require(open(private, "rb").read() == b"private", "public read content mismatch"),
        "other-user read on mode 0644",
    )
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: expect_permission_denied(lambda: open(private, "ab").close()),
        "other-user write denial on mode 0644",
    )

    os.chmod(private, 0o666)
    def append_public():
        with open(private, "ab") as f:
            f.write(b"-other")
    require_identity_action(nobody_uid, nobody_gid, append_public, "other-user write on mode 0666")
    require(open(private, "rb").read() == b"private-other", "cross-user append was not persisted")

    locked = path(root, b"locked-dir")
    os.mkdir(locked, 0o700)
    locked_file = path(locked, b"inside.txt")
    with open(locked_file, "wb") as f:
        f.write(b"inside")
    os.chmod(locked_file, 0o644)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: expect_permission_denied(lambda: open(locked_file, "rb").close()),
        "directory search denial",
    )
    os.chmod(locked, 0o711)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: require(open(locked_file, "rb").read() == b"inside", "search-enabled read mismatch"),
        "directory search permission",
    )

    inherited_gid = nobody_gid + 1 if nobody_gid < 2**32 - 1 else nobody_gid - 1
    inherited = path(root, b"setgid-dir")
    os.mkdir(inherited, 0o755)
    os.chown(inherited, 0, inherited_gid)
    os.chmod(inherited, 0o2777)
    inherited_file = path(inherited, b"child.txt")
    def create_in_setgid_dir():
        fd = os.open(inherited_file, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o664)
        os.write(fd, b"setgid")
        os.close(fd)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        create_in_setgid_dir,
        "setgid directory create",
        [inherited_gid],
    )
    inherited_stat = os.stat(inherited_file)
    require(inherited_stat.st_uid == nobody_uid, "created file owner did not match request uid")
    require(inherited_stat.st_gid == inherited_gid, "setgid directory group was not inherited")
    os.chown(inherited_file, 0, inherited_gid)
    os.chmod(inherited_file, 0o620)
    def append_through_supplementary_group():
        with open(inherited_file, "ab") as f:
            f.write(b"-group")
    require_identity_action(
        nobody_uid,
        nobody_gid,
        append_through_supplementary_group,
        "supplementary-group writeback",
        [inherited_gid],
    )
    require(open(inherited_file, "rb").read() == b"setgid-group", "group writeback was not persisted")

    check_readdirplus_permission(root, identity, check_metadata=False)

    owned = path(root, b"owned-by-nobody.txt")
    with open(owned, "wb") as f:
        f.write(b"owned")
    os.chown(owned, nobody_uid, nobody_gid)
    os.chmod(owned, 0o600)
    def owner_update():
        with open(owned, "r+b") as f:
            require(f.read() == b"owned", "chowned file read mismatch")
            f.seek(0, os.SEEK_END)
            f.write(b"-updated")
    require_identity_action(nobody_uid, nobody_gid, owner_update, "chowned owner access")
    require(open(owned, "rb").read() == b"owned-updated", "chowned owner update was not persisted")

    truncate_open = path(root, b"truncate-open-handle.txt")
    with open(truncate_open, "wb") as f:
        f.write(b"truncate-me")
    os.chown(truncate_open, nobody_uid, nobody_gid)
    os.chmod(truncate_open, 0o600)
    def truncate_after_mode_change():
        fd = os.open(truncate_open, os.O_WRONLY)
        try:
            os.chmod(truncate_open, 0)
            os.ftruncate(fd, 3)
        finally:
            os.close(fd)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        truncate_after_mode_change,
        "truncate through an already-open writable handle",
    )
    require(os.stat(truncate_open).st_size == 3, "open-handle truncate size mismatch")
    log("passed", "cross-user-permissions")


def check_sticky(root):
    sticky = path(root, b"sticky")
    os.mkdir(sticky, 0o777)
    os.chmod(sticky, 0o1777)
    require(stat.S_IMODE(os.stat(sticky).st_mode) == 0o1777, "sticky directory mode mismatch")

    if os.geteuid() != 0:
        if require_cross_user():
            raise AssertionError("mandatory sticky-directory check must run as root")
        log("skipped", "sticky-cross-user", "requires root to switch uid safely")
        return
    identity = nobody_identity()
    if identity is None:
        log("skipped", "sticky-cross-user", "nobody user unavailable")
        return
    nobody_uid, nobody_gid = identity

    victim = path(sticky, b"victim")
    with open(victim, "wb") as f:
        f.write(b"victim")
    os.chown(victim, 0, 0)
    require_identity_action(
        nobody_uid,
        nobody_gid,
        lambda: expect_permission_denied(lambda: os.unlink(victim)),
        "sticky cross-user unlink denial",
    )
    require(os.path.exists(victim), "sticky-directory victim disappeared after denied unlink")
    log("passed", "sticky-cross-user")


def writer(args):
    filename, byte, count = args
    with open(filename, "wb", buffering=0) as f:
        for _ in range(count):
            f.write(bytes([byte]) * 128)
        os.fsync(f.fileno())


def reader(args):
    filename, deadline = args
    while time.monotonic() < deadline:
        if os.path.exists(filename):
            with open(filename, "rb") as f:
                f.read()
        time.sleep(0.01)


def check_concurrency(root):
    seed = path(root, b"concurrent-seed.log")
    with open(seed, "wb") as f:
        f.write(b"seed" * 1024)
    deadline = time.monotonic() + 1
    with multiprocessing.Pool(processes=6) as pool:
        results = []
        for byte in range(4):
            results.append(pool.apply_async(writer, ((path(root, f"concurrent-{byte}.log".encode()), 65 + byte, 8),)))
        for _ in range(2):
            results.append(pool.apply_async(reader, ((seed, deadline),)))
        for result in results:
            result.get(timeout=20)
    for byte in range(4):
        p = path(root, f"concurrent-{byte}.log".encode())
        require(os.stat(p).st_size == 8 * 128, f"concurrent writer size mismatch for {p!r}")
    log("passed", "concurrent-readers-writers")


def check_statfs_during_concurrent_sync_writes(root):
    daemon_pid = os.environ.get("ARGOSFS_COMPAT_DAEMON_PID")
    if sys.platform.startswith("linux") and daemon_pid:
        task_dir = f"/proc/{int(daemon_pid)}/task"
        workers = set()
        for tid in os.listdir(task_dir):
            with open(f"{task_dir}/{tid}/comm", encoding="utf-8") as comm:
                name = comm.read().strip()
            if name.startswith("argosfs-fuse-") and name.removeprefix("argosfs-fuse-").isdigit():
                workers.add(name)
        require(
            len(workers) >= 4,
            f"FUSE dispatched only {len(workers)} event loops: {sorted(workers)}",
        )

    payload = b"fuse-concurrency" * (256 * 1024 // len(b"fuse-concurrency"))
    start_gate = threading.Barrier(3)
    deadline = time.monotonic() + 3

    def sync_writer(index):
        filename = path(root, f"statfs-concurrent-{index}.bin".encode())
        fd = os.open(filename, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_SYNC, 0o600)
        try:
            start_gate.wait(timeout=5)
            while time.monotonic() < deadline:
                require(os.pwrite(fd, payload, 0) == len(payload), "short concurrent sync write")
            os.fsync(fd)
        finally:
            os.close(fd)
        return filename

    latencies = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
        writes = [executor.submit(sync_writer, i) for i in range(2)]
        start_gate.wait(timeout=5)
        require(not all(write.done() for write in writes), "writers stopped before statfs test")
        while time.monotonic() < deadline:
            stat_started = time.monotonic()
            stat_result = os.statvfs(root)
            latency = time.monotonic() - stat_started
            latencies.append(latency)
            require(stat_result.f_blocks > 0, "statvfs returned no blocks during writes")
            require(latency < 5, f"statvfs stalled {latency:.2f}s behind concurrent writes")
            time.sleep(0.02)
        for write in writes:
            filename = write.result(timeout=45)
            require(os.stat(filename).st_size == len(payload), "concurrent file size mismatch")
            with open(filename, "rb") as f:
                require(f.read() == payload, "concurrent file content mismatch")
    require(len(latencies) >= 5, f"too few overlapping statfs requests: {len(latencies)}")
    log("passed", "statfs-under-parallel-sync-write", f"max_latency_sec={max(latencies):.3f}")


def check_negative_dentry_coherence(root):
    # Populate negative dentries, then exercise the kernel's invalidation
    # on every namespace operation that can replace them.
    first = path(root, b"negative-cache-first")
    second = path(root, b"negative-cache-second")
    linked = path(root, b"negative-cache-link")
    directory = path(root, b"negative-cache-dir")
    for name in (first, second, linked, directory):
        require(not os.path.lexists(name), "unexpected existing negative-cache fixture")
        require(not os.path.lexists(name), "inconsistent cached miss")
    with open(first, "wb") as f:
        f.write(b"negative cache coherence")
    require(os.path.isfile(first), "cached miss survived create")
    os.rename(first, second)
    require(not os.path.lexists(first) and os.path.isfile(second), "rename left stale dentry")
    os.link(second, linked)
    require(os.stat(second).st_ino == os.stat(linked).st_ino, "cached miss survived link")
    os.mkdir(directory)
    require(os.path.isdir(directory), "cached miss survived mkdir")
    os.unlink(linked)
    require(not os.path.lexists(linked), "unlink left stale positive dentry")
    os.symlink(b"negative-cache-second", linked)
    require(os.path.islink(linked), "cached miss survived symlink")
    os.unlink(linked)
    os.unlink(second)
    os.rmdir(directory)
    require(not os.path.lexists(directory), "rmdir left stale positive dentry")


def main():
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} MOUNTPOINT")
    root = os.fsencode(sys.argv[1])
    if not os.path.isdir(root):
        raise SystemExit("mountpoint is not a directory")

    checks = [
        check_file_io,
        check_negative_dentry_coherence,
        check_metadata,
        check_xattrs,
        check_xattr_lifecycle,
        check_directory_and_special_nodes,
        check_advanced_file_io,
        check_open_file_rename_and_unlink,
        check_links,
        check_non_utf8,
        check_rename,
        check_permission_enforcement,
        check_sticky,
        check_concurrency,
        check_statfs_during_concurrent_sync_writes,
    ]
    requested_check = os.environ.get("ARGOSFS_COMPAT_CHECK")
    if requested_check:
        available_checks = {
            "readdirplus-permissions": check_readdirplus_permission,
        }
        if requested_check not in available_checks:
            raise SystemExit(f"unknown ARGOSFS_COMPAT_CHECK: {requested_check}")
        checks = [available_checks[requested_check]]
    for check in checks:
        check(root)
    log("passed", "all")


if __name__ == "__main__":
    main()
