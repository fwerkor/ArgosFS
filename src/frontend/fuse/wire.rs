use super::{
    reply::{send, Encode, Reply, ReplyTarget},
    *,
};
use std::{fs::File, os::unix::ffi::OsStrExt, sync::Arc, time::UNIX_EPOCH};

pub(super) const MAX_WRITE: usize = 1024 * 1024;
pub(super) const BUFFER_SIZE: usize = MAX_WRITE + 4096;
const HEADER: usize = 40;
// Linux include/uapi/linux/fuse.h, ABI 7.23 through 7.42 (optional extended capabilities).
const LOOKUP: u32 = 1;
const GETATTR: u32 = 3;
const SETATTR: u32 = 4;
const READLINK: u32 = 5;
const SYMLINK: u32 = 6;
const MKNOD: u32 = 8;
const MKDIR: u32 = 9;
const UNLINK: u32 = 10;
const RMDIR: u32 = 11;
const RENAME: u32 = 12;
const LINK: u32 = 13;
const OPEN: u32 = 14;
const READ: u32 = 15;
const WRITE: u32 = 16;
const STATFS: u32 = 17;
const RELEASE: u32 = 18;
const FSYNC: u32 = 20;
const SETXATTR: u32 = 21;
const GETXATTR: u32 = 22;
const LISTXATTR: u32 = 23;
const REMOVEXATTR: u32 = 24;
const FLUSH: u32 = 25;
const OPENDIR: u32 = 27;
const READDIR: u32 = 28;
const RELEASEDIR: u32 = 29;
const FSYNCDIR: u32 = 30;
const ACCESS: u32 = 34;
const CREATE: u32 = 35;
const FALLOCATE: u32 = 43;
const READDIRPLUS: u32 = 44;
const RENAME2: u32 = 45;
const LSEEK: u32 = 46;
const COPY_FILE_RANGE: u32 = 47;
const SYNCFS: u32 = 50;
const INIT: u32 = 26;
const FORGET: u32 = 2;
const BATCH_FORGET: u32 = 42;
pub(super) const DESTROY: u32 = 38;
const INTERRUPT: u32 = 36;
const INIT_EXT: u64 = 1 << 30;
const MAX_PAGES: u64 = 1 << 22;

#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);
impl<'a> Bytes<'a> {
    fn at(self, o: usize, n: usize) -> io::Result<&'a [u8]> {
        self.0
            .get(o..o.checked_add(n).ok_or_else(bad)?)
            .ok_or_else(bad)
    }
    fn u32(self, o: usize) -> io::Result<u32> {
        Ok(u32::from_ne_bytes(self.at(o, 4)?.try_into().unwrap()))
    }
    fn u64(self, o: usize) -> io::Result<u64> {
        Ok(u64::from_ne_bytes(self.at(o, 8)?.try_into().unwrap()))
    }
    fn tail(self, o: usize) -> io::Result<Self> {
        Ok(Self(self.0.get(o..).ok_or_else(bad)?))
    }
    fn name(self, o: usize) -> io::Result<(&'a OsStr, usize)> {
        let b = self.tail(o)?.0;
        let n = b.iter().position(|&c| c == 0).ok_or_else(bad)?;
        Ok((OsStr::from_bytes(&b[..n]), o + n + 1))
    }
    fn time(self, s: usize, n: usize) -> io::Result<SystemTime> {
        let ns = self.u32(n)?;
        if ns >= 1_000_000_000 {
            return Err(bad());
        }
        UNIX_EPOCH
            .checked_add(Duration::new(self.u64(s)?, ns))
            .ok_or_else(bad)
    }
}
fn bad() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}
struct Header {
    opcode: u32,
    unique: u64,
    ino: INodeNo,
    req: Request,
}
fn parse(bytes: &[u8]) -> io::Result<(Header, Bytes<'_>)> {
    let b = Bytes(bytes);
    if bytes.len() < HEADER || b.u32(0)? as usize != bytes.len() || b.at(36, 2)? != [0, 0] {
        return Err(bad());
    }
    let h = Header {
        opcode: b.u32(4)?,
        unique: b.u64(8)?,
        ino: INodeNo(b.u64(16)?),
        req: Request {
            uid: b.u32(24)?,
            gid: b.u32(28)?,
            pid: b.u32(32)?,
        },
    };
    Ok((h, b.tail(HEADER)?))
}
/// INIT is processed before spawning request readers. We accept modern Linux
/// layouts (7.23+), and advertise only capabilities whose semantics we implement.
pub(super) fn init(
    fs: &mut impl Filesystem,
    fd: &Arc<File>,
    bytes: &[u8],
    ring_ready: bool,
) -> io::Result<Option<bool>> {
    let (h, b) = parse(bytes)?;
    if h.opcode != INIT {
        return Err(bad());
    }
    let major = b.u32(0)?;
    let minor = b.u32(4)?;
    if major > 7 {
        let mut out = Vec::new();
        out.u32(7);
        out.u32(42);
        send(fd, h.unique, 0, &out)?;
        return Ok(None);
    }
    if major != 7 || minor < 23 {
        send(fd, h.unique, libc::EPROTO, &[])?;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Linux FUSE ABI 7.23 or newer required",
        ));
    }
    let minor = minor.min(42);
    let readahead = b.u32(8)?;
    let mut supported = u64::from(b.u32(12)?);
    if supported & INIT_EXT != 0 {
        supported |= u64::from(b.u32(16)?) << 32;
    }
    // ASYNC_READ, BIG_WRITES, AUTO_INVAL_DATA, PARALLEL_DIROPS, MAX_PAGES,
    // INIT_EXT. Do not negotiate remote locks, atomic truncation, extended
    // xattr inputs, security extensions or passthrough.
    let enabled = supported & ((1 << 0) | (1 << 5) | (1 << 12) | (1 << 18) | MAX_PAGES | INIT_EXT);
    let ring_enabled = ring_ready && minor >= 42 && supported & (1 << 41) != 0;
    let enabled = enabled | if ring_enabled { 1 << 41 } else { 0 };
    let mut cfg = KernelConfig {
        notifier: Notifier::new(fd),
        supported,
        enabled,
        max_write: 128 * 1024,
        max_readahead: readahead,
        kernel_readahead: readahead,
        max_background: 16,
        congestion_threshold: 12,
    };
    if let Err(e) = fs.init(&h.req, &mut cfg) {
        let _ = send(fd, h.unique, e.raw_os_error().unwrap_or(libc::EIO), &[]);
        return Err(e);
    }
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u32;
    if cfg.enabled & MAX_PAGES == 0 {
        cfg.max_write = cfg.max_write.min(32 * page);
    }
    let mut out = Vec::with_capacity(64);
    out.u32(7);
    out.u32(minor);
    out.u32(cfg.max_readahead);
    out.u32(cfg.enabled as u32);
    out.u16(cfg.max_background);
    out.u16(cfg.congestion_threshold);
    out.u32(cfg.max_write);
    out.u32(1);
    out.u16(cfg.max_write.div_ceil(page) as u16);
    out.u16(0);
    out.u32((cfg.enabled >> 32) as u32);
    out.resize(64, 0);
    send(fd, h.unique, 0, &out)?;
    Ok(Some(ring_enabled))
}
/// Fixed first argument in the ring ABI (name/data payload follows).
/// Unknown and no-reply operations are not decoded through the ring.
pub(super) fn ring_prefix(opcode: u32) -> Option<usize> {
    Some(match opcode {
        LOOKUP | READLINK | SYMLINK | UNLINK | RMDIR | STATFS | REMOVEXATTR | DESTROY => 0,
        MKNOD | CREATE | RENAME2 | GETATTR => 16,
        MKDIR | RENAME | LINK | OPEN | OPENDIR | ACCESS | SETXATTR | GETXATTR | LISTXATTR
        | SYNCFS => 8,
        SETATTR => 88,
        READ | WRITE | READDIR | READDIRPLUS => 40,
        RELEASE | RELEASEDIR | FLUSH | LSEEK => 24,
        FSYNC | FSYNCDIR => 16,
        FALLOCATE => 32,
        COPY_FILE_RANGE => 56,
        _ => return None,
    })
}
pub(super) fn destroy_request(bytes: &[u8]) -> io::Result<Option<u64>> {
    if Bytes(bytes).u32(4)? != DESTROY {
        return Ok(None);
    }
    let (h, _) = parse(bytes)?;
    Ok(Some(h.unique))
}
fn permitted(h: &Header, acl: SessionACL, owner: u32) -> bool {
    acl==SessionACL::All || h.req.uid==owner || (acl==SessionACL::RootAndOwner&&h.req.uid==0)
    // Kernel-generated writeback and lifecycle requests can have no credentials.
    || matches!(h.opcode,FORGET|BATCH_FORGET|DESTROY|READ|WRITE|RELEASE|FSYNC|READDIR|RELEASEDIR|FSYNCDIR|READDIRPLUS|SYNCFS|INTERRUPT)
}
pub(super) fn dispatch(
    fs: &impl Filesystem,
    target: &ReplyTarget,
    buffer: &mut Vec<u8>,
    length: usize,
    pool: Option<&Arc<super::buffer::BufferPool>>,
    acl: SessionACL,
    owner: u32,
) -> io::Result<()> {
    let (h, b) = parse(buffer.get(..length).ok_or_else(bad)?)?;
    if h.opcode == WRITE {
        if !permitted(&h, acl, owner) {
            return target.send(h.unique, libc::EACCES, &[]);
        }
        let args = (|| -> io::Result<_> {
            let flags = b.u32(20)?;
            let lock = if flags & 2 != 0 {
                Some(LockOwner(b.u64(24)?))
            } else {
                None
            };
            let size = b.u32(16)? as usize;
            b.at(40, size)?;
            if size > MAX_WRITE {
                return Err(bad());
            }
            Ok((
                FileHandle(b.u64(0)?),
                b.u64(8)?,
                size,
                WriteFlags(flags),
                OpenFlags(b.u32(32)? as i32),
                lock,
            ))
        })();
        let (fh, offset, size, flags, open_flags, lock) = match args {
            Ok(args) => args,
            Err(_) => return target.send(h.unique, libc::EINVAL, &[]),
        };
        let data = WritePayload::receive(buffer, HEADER + 40..HEADER + 40 + size, pool);
        fs.write(
            &h.req,
            h.ino,
            fh,
            offset,
            data,
            flags,
            open_flags,
            lock,
            ReplyWrite::new(Reply::new(target.clone(), h.unique)),
        );
        return Ok(());
    }
    // FORGET has no response. In-flight durable transactions cannot be
    // interrupted; the kernel must wait for their original outcome.
    if h.opcode == FORGET {
        fs.forget(&h.req, h.ino, b.u64(0)?);
        return Ok(());
    }
    if h.opcode == BATCH_FORGET {
        let count = b.u32(0)? as usize;
        let list = b.tail(8)?;
        if count.checked_mul(16) != Some(list.0.len()) {
            return Err(bad());
        }
        // Bound the amount of orphan reaping in one engine write-lock
        // acquisition, but do not enqueue one job per lookup reference.
        let mut batch = [(INodeNo(0), 0); 128];
        for chunk in list.0.chunks(128 * 16) {
            let n = chunk.len() / 16;
            let bytes = Bytes(chunk);
            for (i, item) in batch[..n].iter_mut().enumerate() {
                *item = (INodeNo(bytes.u64(i * 16)?), bytes.u64(i * 16 + 8)?);
            }
            fs.batch_forget(&h.req, &batch[..n]);
        }
        return Ok(());
    }
    if h.opcode == INTERRUPT {
        return target.send(h.unique, libc::ENOSYS, &[]);
    }
    if !permitted(&h, acl, owner) {
        return target.send(h.unique, libc::EACCES, &[]);
    }
    // Validate the complete payload before transferring the reply to a
    // callback. On malformed requests, respond exactly once with EINVAL.
    let r = &h.req;
    let ino = h.ino;
    let reply = || Reply::new(target.clone(), h.unique);
    let fh = || b.u64(0).map(FileHandle);
    let name = |o| b.name(o).map(|(n, _)| n);
    let result = (|| -> io::Result<()> {
        match h.opcode {
            LOOKUP => fs.lookup(r, ino, name(0)?, ReplyEntry::new(reply())),
            GETATTR => {
                let handle = if b.u32(0)? & 1 != 0 {
                    Some(FileHandle(b.u64(8)?))
                } else {
                    None
                };
                fs.getattr(r, ino, handle, ReplyAttr::new(reply()));
            }
            SETATTR => {
                let v = b.u32(0)?;
                let val32 = |bit, o| {
                    if v & bit != 0 {
                        b.u32(o).map(Some)
                    } else {
                        Ok(None)
                    }
                };
                let val64 = |bit, o| {
                    if v & bit != 0 {
                        b.u64(o).map(Some)
                    } else {
                        Ok(None)
                    }
                };
                let time = |bit, now, s, n| {
                    if v & now != 0 {
                        Ok(Some(TimeOrNow::Now))
                    } else if v & bit != 0 {
                        b.time(s, n).map(|t| Some(TimeOrNow::SpecificTime(t)))
                    } else {
                        Ok(None)
                    }
                };
                fs.setattr(
                    r,
                    ino,
                    val32(1, 68)?,
                    val32(2, 76)?,
                    val32(4, 80)?,
                    val64(8, 16)?,
                    time(16, 128, 32, 56)?,
                    time(32, 256, 40, 60)?,
                    if v & 1024 != 0 {
                        Some(b.time(48, 64)?)
                    } else {
                        None
                    },
                    val64(64, 8)?.map(FileHandle),
                    None,
                    None,
                    None,
                    None,
                    ReplyAttr::new(reply()),
                );
            }
            READLINK => fs.readlink(r, ino, ReplyData::new(reply())),
            SYMLINK => {
                let (n, o) = b.name(0)?;
                fs.symlink(r, ino, n, Path::new(name(o)?), ReplyEntry::new(reply()));
            }
            MKNOD => fs.mknod(
                r,
                ino,
                name(16)?,
                b.u32(0)?,
                b.u32(8)?,
                b.u32(4)?,
                ReplyEntry::new(reply()),
            ),
            MKDIR => fs.mkdir(
                r,
                ino,
                name(8)?,
                b.u32(0)?,
                b.u32(4)?,
                ReplyEntry::new(reply()),
            ),
            UNLINK => fs.unlink(r, ino, name(0)?, ReplyEmpty::new(reply())),
            RMDIR => fs.rmdir(r, ino, name(0)?, ReplyEmpty::new(reply())),
            RENAME | RENAME2 => {
                let (n, o) = b.name(if h.opcode == RENAME { 8 } else { 16 })?;
                let flags = if h.opcode == RENAME { 0 } else { b.u32(8)? };
                fs.rename(
                    r,
                    ino,
                    n,
                    INodeNo(b.u64(0)?),
                    name(o)?,
                    RenameFlags(flags),
                    ReplyEmpty::new(reply()),
                );
            }
            LINK => fs.link(
                r,
                INodeNo(b.u64(0)?),
                ino,
                name(8)?,
                ReplyEntry::new(reply()),
            ),
            OPEN => fs.open(r, ino, OpenFlags(b.u32(0)? as i32), ReplyOpen::new(reply())),
            READ => {
                let lock = if b.u32(20)? & 2 != 0 {
                    Some(LockOwner(b.u64(24)?))
                } else {
                    None
                };
                fs.read(
                    r,
                    ino,
                    fh()?,
                    b.u64(8)?,
                    b.u32(16)?,
                    OpenFlags(b.u32(32)? as i32),
                    lock,
                    ReplyData::new(reply()),
                );
            }
            STATFS => fs.statfs(r, ino, ReplyStatfs::new(reply())),
            RELEASE => {
                let flags = b.u32(12)?;
                fs.release(
                    r,
                    ino,
                    fh()?,
                    OpenFlags(b.u32(8)? as i32),
                    if flags & 1 != 0 {
                        Some(LockOwner(b.u64(16)?))
                    } else {
                        None
                    },
                    flags & 1 != 0,
                    ReplyEmpty::new(reply()),
                );
            }
            FSYNC => fs.fsync(r, ino, fh()?, b.u32(8)? & 1 != 0, ReplyEmpty::new(reply())),
            SETXATTR => {
                let (n, o) = b.name(8)?;
                fs.setxattr(
                    r,
                    ino,
                    n,
                    b.at(o, b.u32(0)? as usize)?,
                    b.u32(4)? as i32,
                    0,
                    ReplyEmpty::new(reply()),
                );
            }
            GETXATTR => fs.getxattr(r, ino, name(8)?, b.u32(0)?, ReplyXattr::new(reply())),
            LISTXATTR => fs.listxattr(r, ino, b.u32(0)?, ReplyXattr::new(reply())),
            REMOVEXATTR => fs.removexattr(r, ino, name(0)?, ReplyEmpty::new(reply())),
            FLUSH => fs.flush(
                r,
                ino,
                fh()?,
                LockOwner(b.u64(16)?),
                ReplyEmpty::new(reply()),
            ),
            OPENDIR => fs.opendir(r, ino, OpenFlags(b.u32(0)? as i32), ReplyOpen::new(reply())),
            READDIR => {
                let size = b.u32(16)?;
                fs.readdir(r, ino, fh()?, b.u64(8)?, ReplyDirectory::new(reply(), size));
            }
            RELEASEDIR => fs.releasedir(
                r,
                ino,
                fh()?,
                OpenFlags(b.u32(8)? as i32),
                ReplyEmpty::new(reply()),
            ),
            FSYNCDIR => fs.fsyncdir(r, ino, fh()?, b.u32(8)? & 1 != 0, ReplyEmpty::new(reply())),
            ACCESS => fs.access(
                r,
                ino,
                AccessFlags(b.u32(0)? as i32),
                ReplyEmpty::new(reply()),
            ),
            CREATE => fs.create(
                r,
                ino,
                name(16)?,
                b.u32(4)?,
                b.u32(8)?,
                b.u32(0)? as i32,
                ReplyCreate::new(reply()),
            ),
            FALLOCATE => fs.fallocate(
                r,
                ino,
                fh()?,
                b.u64(8)?,
                b.u64(16)?,
                b.u32(24)? as i32,
                ReplyEmpty::new(reply()),
            ),
            READDIRPLUS => {
                let size = b.u32(16)?;
                fs.readdirplus(
                    r,
                    ino,
                    fh()?,
                    b.u64(8)?,
                    ReplyDirectoryPlus::new(reply(), size),
                );
            }
            LSEEK => fs.lseek(
                r,
                ino,
                fh()?,
                b.u64(8)? as i64,
                b.u32(16)? as i32,
                ReplyLseek::new(reply()),
            ),
            COPY_FILE_RANGE => fs.copy_file_range(
                r,
                ino,
                fh()?,
                b.u64(8)?,
                INodeNo(b.u64(16)?),
                FileHandle(b.u64(24)?),
                b.u64(32)?,
                b.u64(40)?,
                CopyFileRangeFlags(b.u64(48)?),
                ReplyWrite::new(reply()),
            ),
            SYNCFS => fs.syncfs(r, ino, ReplyEmpty::new(reply())),
            _ => target.send(h.unique, libc::ENOSYS, &[])?,
        }
        Ok(())
    })();
    if let Err(e) = result {
        if e.raw_os_error() == Some(libc::EINVAL) {
            target.send(h.unique, libc::EINVAL, &[])?;
        } else {
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::OwnedFd, unix::net::UnixDatagram};

    fn dispatch(
        fs: &impl Filesystem,
        fd: &Arc<File>,
        bytes: &[u8],
        acl: SessionACL,
        owner: u32,
    ) -> io::Result<()> {
        super::dispatch(
            fs,
            &ReplyTarget::Device(fd.clone()),
            &mut bytes.to_vec(),
            bytes.len(),
            None,
            acl,
            owner,
        )
    }
    fn channel() -> (Arc<File>, UnixDatagram) {
        let (a, b) = UnixDatagram::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        (Arc::new(File::from(OwnedFd::from(a))), b)
    }
    fn frame(op: u32, ino: u64, uid: u32, body: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.u32((HEADER + body.len()) as u32);
        b.u32(op);
        b.u64(123);
        b.u64(ino);
        b.u32(uid);
        b.u32(7);
        b.u32(8);
        b.u32(0);
        b.extend_from_slice(body);
        b
    }
    fn response(socket: &UnixDatagram) -> Vec<u8> {
        let mut buf = vec![0; 4096];
        let n = socket.recv(&mut buf).unwrap();
        buf.truncate(n);
        assert_eq!(Bytes(&buf).u32(0).unwrap() as usize, n);
        assert_eq!(Bytes(&buf).u64(8).unwrap(), 123);
        buf
    }
    struct Mock {
        forgotten: parking_lot::Mutex<Vec<(u64, u64)>>,
    }
    impl Filesystem for Mock {
        fn init(&mut self, _: &Request, cfg: &mut KernelConfig) -> io::Result<()> {
            assert!(cfg.add_capabilities(InitFlags::FUSE_POSIX_ACL).is_ok());
            assert!(cfg.add_capabilities(InitFlags::FUSE_HAS_SYNCFS).is_ok());
            assert!(cfg
                .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
                .is_err());
            cfg.set_max_write(MAX_WRITE as u32).unwrap();
            Ok(())
        }
        fn forget(&self, _: &Request, ino: INodeNo, count: u64) {
            self.forgotten.lock().push((ino.0, count));
        }
        fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            assert_eq!((req.uid(), req.gid(), req.pid()), (6, 7, 8));
            assert_eq!(parent.0, 1);
            assert_eq!(name.as_bytes(), b"test");
            let a = FileAttr {
                ino: INodeNo(99),
                size: 512,
                blocks: 1,
                atime: UNIX_EPOCH + Duration::new(11, 12),
                mtime: UNIX_EPOCH,
                ctime: UNIX_EPOCH,
                crtime: UNIX_EPOCH,
                kind: FileType::RegularFile,
                perm: 0o640,
                nlink: 1,
                uid: 6,
                gid: 7,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            };
            reply.entry_with_ttls(
                &Duration::new(2, 3),
                &Duration::new(4, 5),
                &a,
                Generation(17),
            );
        }
        fn write(
            &self,
            _: &Request,
            ino: INodeNo,
            fh: FileHandle,
            off: u64,
            data: WritePayload,
            _: WriteFlags,
            _: OpenFlags,
            lock: Option<LockOwner>,
            reply: ReplyWrite,
        ) {
            assert_eq!((ino.0, fh.0, off), (99, 41, 9));
            assert_eq!(lock, Some(LockOwner(88)));
            assert_eq!(data.as_slice(), b"abc");
            reply.written(3);
        }
        fn syncfs(&self, _: &Request, _: INodeNo, reply: ReplyEmpty) {
            reply.ok();
        }
        fn readdir(
            &self,
            _: &Request,
            _: INodeNo,
            _: FileHandle,
            _: u64,
            mut reply: ReplyDirectory,
        ) {
            assert!(!reply.add(INodeNo(99), 10, FileType::RegularFile, "abc"));
            assert!(reply.add(INodeNo(100), 11, FileType::RegularFile, "def"));
            reply.ok();
        }
    }
    #[test]
    fn extended_init_negotiates_only_supported_capabilities() {
        let (fd, sock) = channel();
        let mut fs = Mock {
            forgotten: Default::default(),
        };
        let flags =
            INIT_EXT | MAX_PAGES | InitFlags::FUSE_POSIX_ACL.0 | InitFlags::FUSE_HAS_SYNCFS.0;
        let mut b = Vec::new();
        for n in [7, 40, 1024 * 1024, flags as u32, (flags >> 32) as u32] {
            b.u32(n);
        }
        b.resize(64, 0);
        assert_eq!(
            init(&mut fs, &fd, &frame(INIT, 0, 0, &b), false).unwrap(),
            Some(false)
        );
        let data = response(&sock);
        assert_eq!(data.len(), 80);
        let b = Bytes(&data[16..]);
        assert_eq!(b.u32(12).unwrap(), flags as u32);
        assert_eq!(b.u32(32).unwrap(), (flags >> 32) as u32);
        assert_eq!(b.u32(20).unwrap(), MAX_WRITE as u32);
    }
    #[test]
    fn ring_negotiation_requires_preflight_and_supported_minor() {
        for (minor, requested, expected) in
            [(40, true, false), (42, false, false), (42, true, true)]
        {
            let (fd, sock) = channel();
            let mut fs = Mock {
                forgotten: Default::default(),
            };
            let flags = INIT_EXT
                | MAX_PAGES
                | InitFlags::FUSE_POSIX_ACL.0
                | InitFlags::FUSE_HAS_SYNCFS.0
                | (1 << 41);
            let mut b = Vec::new();
            for n in [7, minor, 1024 * 1024, flags as u32, (flags >> 32) as u32] {
                b.u32(n);
            }
            b.resize(64, 0);
            assert_eq!(
                init(&mut fs, &fd, &frame(INIT, 0, 0, &b), requested).unwrap(),
                Some(expected)
            );
            let data = response(&sock);
            let high = Bytes(&data[16..]).u32(32).unwrap();
            assert_eq!(high & (1 << 9) != 0, expected);
        }
    }
    #[test]
    fn lookup_reply_abi_and_session_access() {
        let (fd, sock) = channel();
        let fs = Mock {
            forgotten: Default::default(),
        };
        dispatch(
            &fs,
            &fd,
            &frame(LOOKUP, 1, 6, b"test\0"),
            SessionACL::Owner,
            6,
        )
        .unwrap();
        let data = response(&sock);
        assert_eq!(data.len(), 144);
        let b = Bytes(&data[16..]);
        assert_eq!(b.u64(0).unwrap(), 99);
        assert_eq!(b.u64(8).unwrap(), 17);
        assert_eq!(b.u64(16).unwrap(), 4);
        assert_eq!(b.u64(24).unwrap(), 2);
        assert_eq!(b.u32(32).unwrap(), 5);
        assert_eq!(b.u32(36).unwrap(), 3);
        assert_eq!(b.u64(48).unwrap(), 512);
        assert_eq!(b.u32(100).unwrap(), libc::S_IFREG | 0o640);
        dispatch(
            &fs,
            &fd,
            &frame(LOOKUP, 1, 6, b"test\0"),
            SessionACL::RootAndOwner,
            9,
        )
        .unwrap();
        let data = response(&sock);
        assert_eq!(Bytes(&data).u32(4).unwrap() as i32, -libc::EACCES);
    }
    #[test]
    fn write_and_malformed_payload_reply_once() {
        let (fd, sock) = channel();
        let fs = Mock {
            forgotten: Default::default(),
        };
        let mut b = Vec::new();
        b.u64(41);
        b.u64(9);
        b.u32(3);
        b.u32(2);
        b.u64(88);
        b.u32(0);
        b.u32(0);
        b.extend_from_slice(b"abc");
        dispatch(&fs, &fd, &frame(WRITE, 99, 0, &b), SessionACL::Owner, 6).unwrap();
        assert_eq!(Bytes(&response(&sock)).u32(16).unwrap(), 3);
        b.pop();
        dispatch(&fs, &fd, &frame(WRITE, 99, 0, &b), SessionACL::Owner, 6).unwrap();
        assert_eq!(
            Bytes(&response(&sock)).u32(4).unwrap() as i32,
            -libc::EINVAL
        );
        sock.set_nonblocking(true).unwrap();
        assert_eq!(
            sock.recv(&mut [0; 64]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    #[test]
    fn directory_alignment_and_bound() {
        let (fd, sock) = channel();
        let fs = Mock {
            forgotten: Default::default(),
        };
        let mut b = Vec::new();
        b.u64(1);
        b.u64(0);
        b.u32(32);
        b.resize(40, 0);
        dispatch(&fs, &fd, &frame(READDIR, 1, 6, &b), SessionACL::All, 0).unwrap();
        let r = response(&sock);
        assert_eq!(r.len(), 48);
        let d = Bytes(&r[16..]);
        assert_eq!(d.u64(0).unwrap(), 99);
        assert_eq!(d.u64(8).unwrap(), 10);
        assert_eq!(d.u32(16).unwrap(), 3);
        assert_eq!(d.u32(20).unwrap(), libc::DT_REG as u32);
        assert_eq!(&r[40..], b"abc\0\0\0\0\0");
    }
    #[test]
    fn batch_forget_and_syncfs() {
        let (fd, sock) = channel();
        let fs = Mock {
            forgotten: Default::default(),
        };
        let mut b = Vec::new();
        b.u32(2);
        b.u32(0);
        for n in [3, 4, 5, 6] {
            b.u64(n);
        }
        dispatch(
            &fs,
            &fd,
            &frame(BATCH_FORGET, 0, 0, &b),
            SessionACL::Owner,
            6,
        )
        .unwrap();
        assert_eq!(*fs.forgotten.lock(), vec![(3, 4), (5, 6)]);
        dispatch(
            &fs,
            &fd,
            &frame(SYNCFS, 1, 0, &[0; 8]),
            SessionACL::Owner,
            6,
        )
        .unwrap();
        assert_eq!(response(&sock).len(), 16);
        assert!(parse(&frame(LOOKUP, 1, 0, b"x")[..39]).is_err());
    }
}
