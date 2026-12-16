//! Read-only mount of a certified disk-resident namespace view.
use super::managed_cache::NamespaceCache;
use super::managed_permissions::{access_mask, open_mask, xattr_mask, Identity};
use crate::acl::nfs4::*;
use crate::error::{ArgosError, Result};
use crate::frontend::fuse::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry,
    ReplyLseek, ReplyOpen, ReplyXattr, Request,
};
use crate::storage::raw::paged_metadata::objects::{
    ManagedFilesystem, NamespaceInode, NamespaceKind,
};
use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    time::{Duration, UNIX_EPOCH},
};

const TTL: Duration = Duration::ZERO;
const POSIX_TTL: Duration = Duration::from_secs(5);

pub struct ManagedReadonly {
    fs: std::sync::Arc<ManagedFilesystem>,
    view: String,
    kernel_posix_acl: bool,
    namespace_cache: NamespaceCache,
    readahead: super::managed_readahead::Readahead,
}

impl ManagedReadonly {
    pub fn new(fs: ManagedFilesystem, view: String) -> Result<Self> {
        let root = fs.stat(&view, 1)?;
        if root.kind != NamespaceKind::Directory {
            return Err(ArgosError::CorruptedMetadata(
                "invalid managed FUSE root".into(),
            ));
        }
        Ok(Self {
            fs: std::sync::Arc::new(fs),
            view,
            kernel_posix_acl: true,
            namespace_cache: NamespaceCache::default(),
            readahead: super::managed_readahead::Readahead::new(),
        })
    }
    fn stat(&self, ino: u64) -> Result<NamespaceInode> {
        self.namespace_cache.stat(&self.fs, &self.view, ino)
    }
    fn ttl(&self, node: &NamespaceInode) -> Duration {
        if self.kernel_posix_acl && node.nfs4_acl.is_none() {
            POSIX_TTL
        } else {
            TTL
        }
    }
}

pub(super) fn kind(node: &NamespaceInode) -> FileType {
    match node.kind {
        NamespaceKind::Directory => FileType::Directory,
        NamespaceKind::File => FileType::RegularFile,
        NamespaceKind::Symlink => FileType::Symlink,
        NamespaceKind::Fifo => FileType::NamedPipe,
        NamespaceKind::CharDevice => FileType::CharDevice,
        NamespaceKind::BlockDevice => FileType::BlockDevice,
        NamespaceKind::Socket => FileType::Socket,
    }
}

pub(super) fn attr(node: &NamespaceInode) -> FileAttr {
    FileAttr {
        ino: INodeNo(node.id),
        size: node.size,
        blocks: node.allocated_sectors,
        atime: UNIX_EPOCH + Duration::from_nanos(node.atime_ns),
        mtime: UNIX_EPOCH + Duration::from_nanos(node.mtime_ns),
        ctime: UNIX_EPOCH + Duration::from_nanos(node.ctime_ns),
        crtime: UNIX_EPOCH,
        kind: kind(node),
        perm: (node.mode & 0o7777) as u16,
        nlink: node.nlink().min(u32::MAX as u64) as u32,
        uid: node.uid,
        gid: node.gid,
        rdev: node.rdev,
        blksize: 65536,
        flags: 0,
    }
}

pub(super) fn errno(err: &ArgosError) -> Errno {
    Errno::from_i32(err.errno())
}

impl Filesystem for ManagedReadonly {
    fn init(
        &mut self,
        _: &Request,
        cfg: &mut crate::frontend::fuse::KernelConfig,
    ) -> std::io::Result<()> {
        super::credentials::pin_procfs()?;
        if !self.kernel_posix_acl {
            return Ok(());
        }
        cfg.add_capabilities(crate::frontend::fuse::InitFlags::FUSE_POSIX_ACL)
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "managed metadata requires kernel POSIX ACL support",
                )
            })?;
        Ok(())
    }
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let result = (|| {
            let directory = self.stat(parent.0)?;
            Identity::check_request(req, &directory, EXECUTE)?;
            let entry_ttl = self.ttl(&directory);
            let id = match name.as_bytes() {
                b"." => return Ok((Some(directory), entry_ttl)),
                b".." => Some(directory.parent),
                name => self
                    .namespace_cache
                    .lookup(&self.fs, &self.view, parent.0, name)?,
            };
            Ok((id.map(|id| self.stat(id)).transpose()?, entry_ttl))
        })();
        match result {
            Ok((Some(node), entry_ttl)) => reply.entry_with_ttls(
                &self.ttl(&node),
                &entry_ttl.min(self.ttl(&node)),
                &attr(&node),
                Generation(0),
            ),
            Ok((None, entry_ttl)) if !entry_ttl.is_zero() => reply.negative(&entry_ttl),
            Ok((None, _)) => reply.error(Errno::from_i32(libc::ENOENT)),
            Err(err) => reply.error(errno(&err)),
        }
    }

    fn getattr(&self, req: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.stat(ino.0).and_then(|n| {
            Identity::check_request(req, &n, READ_ATTRIBUTES)?;
            Ok(n)
        }) {
            Ok(node) => reply.attr(&self.ttl(&node), &attr(&node)),
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn access(
        &self,
        req: &Request,
        ino: INodeNo,
        mask: crate::frontend::fuse::AccessFlags,
        reply: crate::frontend::fuse::ReplyEmpty,
    ) {
        if mask.bits() & libc::W_OK != 0 {
            reply.error(Errno::EROFS);
            return;
        }
        match self
            .fs
            .stat(&self.view, ino.0)
            .and_then(|n| Identity::check_request(req, &n, access_mask(mask.bits())))
        {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        match self
            .fs
            .stat(&self.view, ino.0)
            .and_then(|n| Identity::check_request(req, &n, READ_DATA))
            .and_then(|_| self.fs.readlink(&self.view, ino.0))
        {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: crate::frontend::fuse::ReplyStatfs) {
        match self.fs.capacity_usage() {
            Ok(usage) => {
                let total = usage.iter().fold(0u64, |n, u| n.saturating_add(u.capacity));
                // Historical view has no writable space. Physical capacity
                // is reported because it has no selected write layout.
                reply.statfs(total / 4096, 0, 0, 0, 0, 4096, 255, 4096);
            }
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn getxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let result = name
            .to_str()
            .ok_or_else(|| ArgosError::NoData("invalid xattr name".into()))
            .and_then(|name| {
                if !matches!(
                    name,
                    crate::acl::POSIX_ACL_ACCESS_XATTR | crate::acl::POSIX_ACL_DEFAULT_XATTR
                ) {
                    Identity::request(req).check(&self.stat(ino.0)?, xattr_mask(name, false))?;
                }
                self.fs.getxattr(&self.view, ino.0, name)
            });
        match result {
            Ok(data) if size == 0 => reply.size(data.len() as u32),
            Ok(data) if data.len() <= size as usize => reply.data(&data),
            Ok(_) => reply.error(Errno::ERANGE),
            Err(ArgosError::NoData(_)) => reply.error(Errno::NO_XATTR),
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        match self
            .fs
            .stat(&self.view, ino.0)
            .and_then(|n| Identity::check_request(req, &n, READ_NAMED_ATTRS))
            .and_then(|_| self.fs.listxattr(&self.view, ino.0))
        {
            Ok(names) => {
                let data = names
                    .into_iter()
                    .flat_map(|name| name.into_bytes().into_iter().chain([0]))
                    .collect::<Vec<_>>();
                if size == 0 {
                    reply.size(data.len() as u32);
                } else if data.len() <= size as usize {
                    reply.data(&data);
                } else {
                    reply.error(Errno::ERANGE);
                }
            }
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY || flags.0 & libc::O_TRUNC != 0 {
            reply.error(Errno::EROFS);
            return;
        }
        match self.stat(ino.0).and_then(|n| {
            Identity::check_request(req, &n, open_mask(flags.0))?;
            Ok(n)
        }) {
            Ok(node) if node.kind == NamespaceKind::File => {
                reply.opened(FileHandle(ino.0), FopenFlags::FOPEN_KEEP_CACHE)
            }
            Ok(_) => reply.error(Errno::EISDIR),
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn lseek(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        if fh.0 != ino.0 {
            reply.error(Errno::EBADF);
            return;
        }
        if offset < 0 {
            reply.error(Errno::EINVAL);
            return;
        }
        match self
            .fs
            .seek_data_or_hole(&self.view, ino.0, offset as u64, whence)
        {
            Ok(n) => match i64::try_from(n) {
                Ok(n) => reply.offset(n),
                Err(_) => reply.error(Errno::EOVERFLOW),
            },
            Err(e) => reply.error(errno(&e)),
        }
    }
    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        if fh.0 != ino.0 {
            reply.error(Errno::EBADF);
            return;
        }
        match self
            .fs
            .read_at_demand(&self.view, ino.0, offset, size as usize)
        {
            Ok(data) => {
                let len = data.len();
                reply.data(&data);
                let fs = self.fs.clone();
                let view = self.view.clone();
                self.readahead.schedule(
                    ino.0,
                    offset,
                    len,
                    fs.block_size(),
                    move |start, length| {
                        let _ = fs.prefetch_at(&view, ino.0, start, length);
                    },
                );
            }
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn opendir(&self, req: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        match self.stat(ino.0).and_then(|n| {
            Identity::check_request(req, &n, READ_DATA)?;
            Ok(n)
        }) {
            Ok(node) if node.kind == NamespaceKind::Directory => {
                reply.opened(FileHandle(ino.0), FopenFlags::empty())
            }
            Ok(_) => reply.error(Errno::ENOTDIR),
            Err(err) => reply.error(errno(&err)),
        }
    }
    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if fh.0 != ino.0 {
            reply.error(Errno::EBADF);
            return;
        }
        let result = (|| -> Result<()> {
            let node = self.stat(ino.0)?;
            if node.kind != NamespaceKind::Directory {
                return Err(ArgosError::NotDirectory(ino.0.to_string()));
            }
            if offset == 0 && reply.add(ino, 1, FileType::Directory, ".") {
                return Ok(());
            }
            if offset <= 1 && reply.add(INodeNo(node.parent), 2, FileType::Directory, "..") {
                return Ok(());
            }
            let mut index = offset.saturating_sub(2);
            loop {
                let (start, page) = self
                    .namespace_cache
                    .directory_page(&self.fs, &self.view, ino.0, index)?;
                let (entries, more) = page.as_ref();
                let skip = (index - start) as usize;
                if skip >= entries.len() {
                    return Ok(());
                }
                for (name, id) in &entries[skip..] {
                    let child = self.stat(*id)?;
                    index = index
                        .checked_add(1)
                        .ok_or_else(|| ArgosError::Invalid("directory cookie overflow".into()))?;
                    let cookie = index
                        .checked_add(2)
                        .ok_or_else(|| ArgosError::Invalid("directory cookie overflow".into()))?;
                    if reply.add(INodeNo(*id), cookie, kind(&child), OsStr::from_bytes(name)) {
                        return Ok(());
                    }
                }
                if !*more {
                    return Ok(());
                }
            }
        })();
        match result {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(errno(&err)),
        }
    }
}

/// The caller supplies an exclusively owned, already-open experimental
/// graph. Enforce read-only/default kernel permissions; no allow_other or
/// arbitrary user mount options.
pub fn mount(
    fs: ManagedFilesystem,
    view: String,
    mountpoint: impl AsRef<Path>,
    kernel_posix_acl: bool,
    metrics: Option<&str>,
) -> Result<()> {
    let config = Config {
        mount_options: vec![
            MountOption::RO,
            MountOption::NoSuid,
            MountOption::NoDev,
            MountOption::FSName("argosfs".into()),
        ],
        ..Default::default()
    };
    mount_with_monitor(
        fs,
        view,
        mountpoint,
        config,
        None,
        metrics,
        kernel_posix_acl,
    )
}
pub(crate) fn mount_with_monitor(
    fs: ManagedFilesystem,
    view: String,
    mountpoint: impl AsRef<Path>,
    config: Config,
    socket: Option<&Path>,
    metrics: Option<&str>,
    kernel_posix_acl: bool,
) -> Result<()> {
    let mut filesystem = ManagedReadonly::new(fs, view)?;
    filesystem.kernel_posix_acl = kernel_posix_acl;
    let _metrics = metrics
        .map(|listen| {
            let fs = filesystem.fs.clone();
            super::metrics::MountedMetricsServer::start_managed(listen, move |scope| {
                // The exhaustive tier audit is explicit; default scrapes stay
                // bounded and do not walk the namespace.
                let full = scope == super::metrics::MetricsScope::Full;
                super::metrics::render_managed(&fs, full)
            })
        })
        .transpose()?;
    let _control = socket
        .map(|path| {
            let fs = filesystem.fs.clone();
            let view = filesystem.view.clone();
            super::managed_writable::control::Server::start_handler(path, move |request| {
                super::managed_writable::control::monitor(&fs, &view, request)
            })
        })
        .transpose()?;
    crate::frontend::fuse::mount(filesystem, mountpoint, &config).map_err(ArgosError::Io)
}
