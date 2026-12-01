use super::*;
use std::{fs::File, os::fd::AsRawFd, os::unix::ffi::OsStrExt, sync::Arc, time::UNIX_EPOCH};

pub(super) trait Encode {
    fn u16(&mut self, n: u16);
    fn u32(&mut self, n: u32);
    fn u64(&mut self, n: u64);
}
impl Encode for Vec<u8> {
    fn u16(&mut self, n: u16) {
        self.extend_from_slice(&n.to_ne_bytes());
    }
    fn u32(&mut self, n: u32) {
        self.extend_from_slice(&n.to_ne_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.extend_from_slice(&n.to_ne_bytes());
    }
}
// Fixed-size wire responses never need a heap allocation.
struct Fixed<const N: usize> {
    bytes: [u8; N],
    len: usize,
}
impl<const N: usize> Fixed<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }
    fn append(&mut self, bytes: &[u8]) {
        self.bytes[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }
}
impl<const N: usize> std::ops::Deref for Fixed<N> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}
impl<const N: usize> Encode for Fixed<N> {
    fn u16(&mut self, n: u16) {
        self.append(&n.to_ne_bytes());
    }
    fn u32(&mut self, n: u32) {
        self.append(&n.to_ne_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.append(&n.to_ne_bytes());
    }
}
pub(super) fn send(fd: &File, unique: u64, error: i32, data: &[u8]) -> io::Result<()> {
    send_status(fd, unique, -error, data)
}

/// Positive status with unique=0 is a kernel notification, not an errno.
pub(super) fn send_status(fd: &File, unique: u64, status: i32, data: &[u8]) -> io::Result<()> {
    let len = u32::try_from(16usize + data.len())
        .map_err(|_| io::Error::from_raw_os_error(libc::EOVERFLOW))?;
    let mut header = [0; 16];
    header[..4].copy_from_slice(&len.to_ne_bytes());
    header[4..8].copy_from_slice(&status.to_ne_bytes());
    header[8..].copy_from_slice(&unique.to_ne_bytes());
    let iov = [
        libc::iovec {
            iov_base: header.as_ptr().cast_mut().cast(),
            iov_len: header.len(),
        },
        libc::iovec {
            iov_base: data.as_ptr().cast_mut().cast(),
            iov_len: data.len(),
        },
    ];
    loop {
        // A FUSE reply is one atomic writev, never a sequence of stream writes.
        let n = unsafe {
            libc::writev(
                fd.as_raw_fd(),
                iov.as_ptr(),
                if data.is_empty() { 1 } else { 2 },
            )
        };
        if n == len as isize {
            return Ok(());
        }
        if n >= 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short FUSE reply"));
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(e);
    }
}
/// Both transports use the same reply guard and filesystem operations.
#[derive(Clone)]
pub(super) enum ReplyTarget {
    Device(Arc<File>),
    Ring(Arc<super::uring::ReplyChannel>),
}
impl ReplyTarget {
    pub(super) fn send(&self, unique: u64, error: i32, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Device(fd) => send(fd, unique, error, bytes),
            Self::Ring(channel) => channel.complete(unique, error, bytes),
        }
    }
}
pub(super) struct Reply {
    target: ReplyTarget,
    unique: u64,
    answered: bool,
}
impl Reply {
    pub(super) fn new(target: ReplyTarget, unique: u64) -> Self {
        Self {
            target,
            unique,
            answered: false,
        }
    }
    fn finish(mut self, error: i32, bytes: &[u8]) {
        self.answered = true;
        if let Err(e) = self.target.send(self.unique, error, bytes) {
            if !matches!(
                e.raw_os_error(),
                Some(libc::ENOENT | libc::ENODEV | libc::ENOTCONN)
            ) {
                eprintln!("argosfs: FUSE reply {}: {e}", self.unique);
            }
        }
    }
}
impl Drop for Reply {
    fn drop(&mut self) {
        if !self.answered {
            let _ = self.target.send(self.unique, libc::EIO, &[]);
        }
    }
}
macro_rules! reply {
    ($name:ident) => {
        pub struct $name(Reply);
        impl $name {
            pub(super) fn new(reply: Reply) -> Self {
                Self(reply)
            }
            pub fn error(self, error: Errno) {
                self.0.finish(error.0, &[]);
            }
        }
    };
}
reply!(ReplyEmpty);
reply!(ReplyData);
reply!(ReplyXattr);
reply!(ReplyEntry);
reply!(ReplyAttr);
reply!(ReplyOpen);
reply!(ReplyCreate);
reply!(ReplyWrite);
reply!(ReplyLseek);
reply!(ReplyStatfs);
impl ReplyEmpty {
    pub fn ok(self) {
        self.0.finish(0, &[]);
    }
}
impl ReplyData {
    pub fn data(self, bytes: &[u8]) {
        self.0.finish(0, bytes);
    }
}
impl ReplyXattr {
    pub fn data(self, bytes: &[u8]) {
        self.0.finish(0, bytes);
    }
    pub fn size(self, size: u32) {
        let mut b = Fixed::<8>::new();
        b.u32(size);
        b.u32(0);
        self.0.finish(0, &b);
    }
}
fn time(t: SystemTime) -> Duration {
    t.duration_since(UNIX_EPOCH).unwrap_or_default()
}
fn attr(b: &mut impl Encode, a: &FileAttr) {
    let times = [time(a.atime), time(a.mtime), time(a.ctime)];
    for n in [a.ino.0, a.size, a.blocks] {
        b.u64(n);
    }
    for t in times {
        b.u64(t.as_secs());
    }
    for t in times {
        b.u32(t.subsec_nanos());
    }
    for n in [
        a.kind.mode() | u32::from(a.perm),
        a.nlink,
        a.uid,
        a.gid,
        a.rdev,
        a.blksize,
        0,
    ] {
        b.u32(n);
    }
}
fn entry(b: &mut impl Encode, at: &Duration, et: &Duration, a: &FileAttr, g: Generation) {
    for n in [a.ino.0, g.0, et.as_secs(), at.as_secs()] {
        b.u64(n);
    }
    b.u32(et.subsec_nanos());
    b.u32(at.subsec_nanos());
    attr(b, a);
}
fn opened(b: &mut impl Encode, h: FileHandle, f: FopenFlags) {
    b.u64(h.0);
    b.u32(f.0);
    b.u32(0);
}
impl ReplyEntry {
    /// An authoritative negative lookup, with a bounded kernel dentry TTL.
    /// A zero node ID is the Linux FUSE negative-entry response.
    pub fn negative(self, ttl: &Duration) {
        let mut b = [0u8; 128];
        b[16..24].copy_from_slice(&ttl.as_secs().to_ne_bytes());
        b[32..36].copy_from_slice(&ttl.subsec_nanos().to_ne_bytes());
        self.0.finish(0, &b);
    }
    pub fn entry(self, ttl: &Duration, a: &FileAttr, g: Generation) {
        self.entry_with_ttls(ttl, ttl, a, g);
    }
    pub fn entry_with_ttls(self, at: &Duration, et: &Duration, a: &FileAttr, g: Generation) {
        let mut b = Fixed::<128>::new();
        entry(&mut b, at, et, a, g);
        self.0.finish(0, &b);
    }
}
impl ReplyAttr {
    pub fn attr(self, ttl: &Duration, a: &FileAttr) {
        let mut b = Fixed::<104>::new();
        b.u64(ttl.as_secs());
        b.u32(ttl.subsec_nanos());
        b.u32(0);
        attr(&mut b, a);
        self.0.finish(0, &b);
    }
}
impl ReplyOpen {
    pub fn opened(self, h: FileHandle, f: FopenFlags) {
        let mut b = Fixed::<16>::new();
        opened(&mut b, h, f);
        self.0.finish(0, &b);
    }
}
impl ReplyCreate {
    pub fn created(
        self,
        ttl: &Duration,
        a: &FileAttr,
        g: Generation,
        h: FileHandle,
        f: FopenFlags,
    ) {
        let mut b = Fixed::<144>::new();
        entry(&mut b, ttl, ttl, a, g);
        opened(&mut b, h, f);
        self.0.finish(0, &b);
    }
}
impl ReplyWrite {
    pub fn written(self, n: u32) {
        let mut b = Fixed::<8>::new();
        b.u32(n);
        b.u32(0);
        self.0.finish(0, &b);
    }
}
impl ReplyLseek {
    pub fn offset(self, n: i64) {
        self.0.finish(0, &n.to_ne_bytes());
    }
}
impl ReplyStatfs {
    #[allow(clippy::too_many_arguments)]
    pub fn statfs(
        self,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        bsize: u32,
        namelen: u32,
        frsize: u32,
    ) {
        let mut b = Fixed::<80>::new();
        for n in [blocks, bfree, bavail, files, ffree] {
            b.u64(n);
        }
        for n in [bsize, namelen, frsize, 0, 0, 0, 0, 0, 0, 0] {
            b.u32(n);
        }
        self.0.finish(0, &b);
    }
}
struct Directory {
    reply: Reply,
    bytes: Vec<u8>,
    limit: usize,
}
impl Directory {
    fn new(reply: Reply, size: u32) -> Self {
        Self {
            reply,
            bytes: Vec::new(),
            limit: size as usize,
        }
    }
    fn add(
        &mut self,
        ino: INodeNo,
        offset: u64,
        kind: FileType,
        name: &OsStr,
        extra: Option<(&Duration, &FileAttr, Generation)>,
    ) -> bool {
        let name = name.as_bytes();
        let prefix = if extra.is_some() { 128 } else { 0 };
        let size = (prefix + 24 + name.len() + 7) & !7;
        if self.bytes.len().saturating_add(size) > self.limit {
            return true;
        }
        let start = self.bytes.len();
        if let Some((ttl, a, g)) = extra {
            entry(&mut self.bytes, ttl, ttl, a, g);
        }
        self.bytes.u64(ino.0);
        self.bytes.u64(offset);
        self.bytes.u32(name.len() as u32);
        self.bytes.u32(kind.mode() >> 12);
        self.bytes.extend_from_slice(name);
        self.bytes.resize(start + size, 0);
        false
    }
}
pub struct ReplyDirectory(Directory);
impl ReplyDirectory {
    pub(super) fn new(r: Reply, n: u32) -> Self {
        Self(Directory::new(r, n))
    }
    pub fn add(&mut self, i: INodeNo, o: u64, k: FileType, n: impl AsRef<OsStr>) -> bool {
        self.0.add(i, o, k, n.as_ref(), None)
    }
    pub fn ok(self) {
        self.0.reply.finish(0, &self.0.bytes);
    }
    pub fn error(self, e: Errno) {
        self.0.reply.finish(e.0, &[]);
    }
}
pub struct ReplyDirectoryPlus(Directory);
impl ReplyDirectoryPlus {
    pub(super) fn new(r: Reply, n: u32) -> Self {
        Self(Directory::new(r, n))
    }
    pub fn add(
        &mut self,
        i: INodeNo,
        o: u64,
        n: impl AsRef<OsStr>,
        t: &Duration,
        a: &FileAttr,
        g: Generation,
    ) -> bool {
        self.0.add(i, o, a.kind, n.as_ref(), Some((t, a, g)))
    }
    pub fn ok(self) {
        self.0.reply.finish(0, &self.0.bytes);
    }
    pub fn error(self, e: Errno) {
        self.0.reply.finish(e.0, &[]);
    }
}
