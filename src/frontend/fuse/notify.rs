//! Native kernel cache invalidation. Use outside filesystem state locks and
//! request handlers: data invalidation can synchronously trigger writeback.
use super::{
    reply::{send_status, Encode},
    INodeNo,
};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::unix::ffi::OsStrExt,
    sync::{Arc, Weak},
};

#[derive(Clone)]
pub struct Notifier(Weak<File>);

impl Notifier {
    pub(super) fn new(fd: &Arc<File>) -> Self {
        Self(Arc::downgrade(fd))
    }

    fn send(&self, code: i32, bytes: &[u8]) -> io::Result<()> {
        let fd = self
            .0
            .upgrade()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENODEV))?;
        send_status(&fd, 0, code, bytes)
    }

    /// Invalidate attributes only; does not flush or discard file contents.
    pub fn invalidate_attributes(&self, ino: INodeNo) -> io::Result<()> {
        self.invalidate_inode(ino, -1, 0)
    }

    /// Invalidate attributes and the requested page-cache range. A zero
    /// length means through EOF. Call with no engine locks held.
    pub fn invalidate_inode(&self, ino: INodeNo, offset: i64, length: i64) -> io::Result<()> {
        if offset < -1 || length < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut bytes = Vec::with_capacity(24);
        bytes.u64(ino.0);
        bytes.u64(offset as u64);
        bytes.u64(length as u64);
        self.send(2, &bytes)
    }

    /// Invalidate one cached directory entry. Linux versions that cannot
    /// remove negative dentries may return ENOENT even for a cached miss.
    /// Keep negative TTL zero for namespaces with out-of-band creators.
    pub fn invalidate_entry(&self, parent: INodeNo, name: &OsStr) -> io::Result<()> {
        let name = name.as_bytes();
        if name.is_empty() || name.len() > 255 || name.contains(&0) || name.contains(&b'/') {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut bytes = Vec::with_capacity(17 + name.len());
        bytes.u64(parent.0);
        bytes.u32(name.len() as u32);
        bytes.u32(0);
        bytes.extend_from_slice(name);
        bytes.push(0);
        self.send(3, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::fuse::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, UNIX_EPOCH},
    };

    struct CacheFixture {
        size: Arc<AtomicU64>,
        misses: Arc<AtomicU64>,
    }
    impl CacheFixture {
        fn attr(&self, ino: INodeNo) -> FileAttr {
            FileAttr {
                ino,
                size: if ino.0 <= 2 {
                    0
                } else {
                    self.size.load(Ordering::SeqCst)
                },
                blocks: 0,
                atime: UNIX_EPOCH,
                mtime: UNIX_EPOCH,
                ctime: UNIX_EPOCH,
                crtime: UNIX_EPOCH,
                kind: if ino.0 <= 2 {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                },
                perm: 0o755,
                nlink: 1,
                uid: unsafe { libc::geteuid() },
                gid: unsafe { libc::getegid() },
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }
    const TTL: Duration = Duration::from_secs(120);
    impl Filesystem for CacheFixture {
        fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
            reply.attr(&TTL, &self.attr(ino));
        }
        fn lookup(&self, _: &Request, _: INodeNo, name: &OsStr, reply: ReplyEntry) {
            if name == "dir" {
                reply.entry(&TTL, &self.attr(INodeNo(2)), Generation(0));
            } else if name == "item" && self.size.load(Ordering::SeqCst) != 0 {
                reply.entry(&TTL, &self.attr(INodeNo(3)), Generation(0));
            } else {
                self.misses.fetch_add(1, Ordering::SeqCst);
                reply.negative(&TTL);
            }
        }
    }

    #[test]
    #[ignore = "requires a permitted Linux FUSE mount"]
    fn native_fuse_precise_cache_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let size = Arc::new(AtomicU64::new(10));
        let misses = Arc::new(AtomicU64::new(0));
        let session = spawn_mount(
            CacheFixture {
                size: size.clone(),
                misses: misses.clone(),
            },
            dir.path(),
            &Config::default(),
        )
        .unwrap();
        let notifier = session.notifier();
        let path = dir.path().join("dir/item");
        assert!(dir.path().join("dir").is_dir());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10);
        size.store(20, Ordering::SeqCst);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 10);
        notifier.invalidate_attributes(INodeNo(3)).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 20);
        size.store(0, Ordering::SeqCst);
        notifier
            .invalidate_entry(INodeNo(2), OsStr::new("item"))
            .unwrap();
        for _ in 0..1000 {
            assert_eq!(
                std::fs::metadata(&path).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert_eq!(
            misses.load(Ordering::SeqCst),
            1,
            "kernel did not cache the authorized negative lookup"
        );
        session.umount_and_join().unwrap();
    }
}
