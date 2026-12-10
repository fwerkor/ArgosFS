//! Shared, synchronous library handle over the certified pool. There is no
//! materialized metadata snapshot and no alternate metadata format.
use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use crate::storage::raw::{
    managed_pool::ManagedPool,
    paged_metadata::objects::{NamespaceInode, NamespaceKind},
};
use crate::types::{BackendKind, Compression, FileBlock, PosixAcl};
use parking_lot::Mutex;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf, sync::Arc};

const LIVE: &str = "live";

/// A clone shares the same exclusive pool lease and transaction lock.
#[derive(Clone)]
pub struct Volume {
    pool: Arc<Mutex<ManagedPool>>,
    readonly: bool,
}

impl Volume {
    pub fn from_pool(pool: ManagedPool) -> Self {
        Self {
            pool: Arc::new(Mutex::new(pool)),
            readonly: false,
        }
    }

    pub fn format(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
    ) -> Result<Self> {
        Ok(Self::from_pool(ManagedPool::format(
            kind, paths, k, m, label,
        )?))
    }

    pub fn format_with_block_size(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
    ) -> Result<Self> {
        Ok(Self::from_pool(ManagedPool::format_with_block_size(
            kind, paths, k, m, label, block_size,
        )?))
    }

    pub fn open(kind: BackendKind, paths: &[PathBuf], degraded: bool) -> Result<Self> {
        Ok(Self::from_pool(ManagedPool::open(kind, paths, degraded)?))
    }

    /// Open and recover the certified pool, then expose a read-only handle.
    /// Recovery may finish previously published certificates; no subsequent
    /// user mutation or ownership transfer is permitted through this handle.
    pub fn open_readonly(kind: BackendKind, paths: &[PathBuf], degraded: bool) -> Result<Self> {
        let mut volume = Self::open(kind, paths, degraded)?;
        volume.readonly = true;
        Ok(volume)
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    fn require_writable(&self) -> Result<()> {
        if self.readonly {
            return Err(ArgosError::ReadonlyRequired(
                "read-only volume handle".into(),
            ));
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn open_with_backend(
        kind: BackendKind,
        paths: &[PathBuf],
        degraded: bool,
        decorate: impl FnOnce(Arc<dyn StorageBackend>) -> Arc<dyn StorageBackend> + 'static,
    ) -> Result<Self> {
        Ok(Self::from_pool(ManagedPool::open_with_backend(
            kind, paths, degraded, decorate,
        )?))
    }

    pub fn inspect<T>(&self, f: impl FnOnce(&ManagedPool) -> Result<T>) -> Result<T> {
        f(&self.pool.lock())
    }

    pub fn transact<T>(&self, f: impl FnOnce(&mut ManagedPool) -> Result<T>) -> Result<T> {
        self.require_writable()?;
        f(&mut self.pool.lock())
    }

    pub fn into_pool(self) -> Result<ManagedPool> {
        self.require_writable()?;
        Arc::try_unwrap(self.pool)
            .map(Mutex::into_inner)
            .map_err(|_| ArgosError::Conflict("other volume handles still hold the lease".into()))
    }

    #[cfg(feature = "ztest-clock")]
    #[doc(hidden)]
    pub fn set_ztest_deferred_metadata(&self, enabled: bool) -> Result<()> {
        self.transact(|pool| pool.fs.set_deferred_metadata(enabled))
    }

    pub fn sync(&self) -> Result<()> {
        self.transact(|pool| pool.fs.sync())
    }

    pub fn txid(&self) -> u64 {
        self.pool.lock().fs.txid()
    }

    pub fn set_compression(&self, compression: Compression, level: i32) -> Result<()> {
        self.transact(|pool| {
            pool.ensure_metadata_headroom(512)?;
            pool.fs.set_compression_policy(compression, level)?;
            pool.layout.compression = compression;
            pool.layout.compression_level = level;
            Ok(())
        })
    }

    pub fn resolve_path(&self, path: impl AsRef<OsStr>, follow_final: bool) -> Result<u64> {
        self.inspect(|p| {
            p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), follow_final)
        })
    }

    pub fn attr_inode(&self, ino: u64) -> Result<NamespaceInode> {
        self.inspect(|p| p.fs.stat(LIVE, ino))
    }

    pub fn attr_path(&self, path: impl AsRef<OsStr>, follow_final: bool) -> Result<NamespaceInode> {
        self.inspect(|p| {
            let id =
                p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), follow_final)?;
            p.fs.stat(LIVE, id)
        })
    }

    /// Return native directory names (no lossy UTF-8 conversion).
    pub fn readdir(&self, ino: u64) -> Result<Vec<(Vec<u8>, u64)>> {
        self.inspect(|p| {
            let mut entries = Vec::new();
            loop {
                let after = entries
                    .last()
                    .map(|(name, _): &(Vec<u8>, u64)| name.as_slice());
                let (page, more) = p.fs.readdir(LIVE, ino, after, 128)?;
                if page.is_empty() && more {
                    return Err(ArgosError::CorruptedMetadata(
                        "empty directory continuation".into(),
                    ));
                }
                entries.extend(page);
                if !more {
                    return Ok(entries);
                }
            }
        })
    }

    pub fn read_inode(&self, ino: u64) -> Result<Vec<u8>> {
        self.inspect(|p| {
            let size = p.fs.stat(LIVE, ino)?.size;
            let size = usize::try_from(size)
                .map_err(|_| ArgosError::Invalid("file too large for address space".into()))?;
            p.fs.read_at(LIVE, ino, 0, size)
        })
    }

    pub fn read_file(&self, path: impl AsRef<OsStr>, follow_final: bool) -> Result<Vec<u8>> {
        self.inspect(|p| {
            let ino =
                p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), follow_final)?;
            let size = usize::try_from(p.fs.stat(LIVE, ino)?.size)
                .map_err(|_| ArgosError::Invalid("file too large for address space".into()))?;
            p.fs.read_at(LIVE, ino, 0, size)
        })
    }

    /// Bounded whole-file atomic write. For large files use write_inode_range.
    pub fn write_file(&self, path: impl AsRef<OsStr>, data: &[u8], mode: u32) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (parent, name) = p.fs.resolve_parent(LIVE, path.as_ref().as_bytes())?;
            p.fs.replace_file(LIVE, parent, name, mode, owner(), data, &p.layout)?;
            Ok(())
        })
    }

    pub fn write_inode_range(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            p.fs.write_at(LIVE, ino, offset, data, &p.layout)
        })
    }

    pub fn truncate_inode(&self, ino: u64, size: u64) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            p.fs.truncate(LIVE, ino, size, &p.layout)
        })
    }

    pub fn truncate_path(&self, path: impl AsRef<OsStr>, size: u64) -> Result<()> {
        self.transact(|p| {
            let ino = p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), true)?;
            p.ensure_metadata_headroom(512)?;
            p.fs.truncate(LIVE, ino, size, &p.layout)
        })
    }

    pub fn mkdir(&self, path: impl AsRef<OsStr>, mode: u32) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (parent, name) = p.fs.resolve_parent(LIVE, path.as_ref().as_bytes())?;
            let (uid, gid) = owner();
            p.fs.create(LIVE, parent, name, NamespaceKind::Directory, mode, uid, gid)?;
            Ok(())
        })
    }

    pub fn symlink_path(&self, target: impl AsRef<OsStr>, path: impl AsRef<OsStr>) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (parent, name) = p.fs.resolve_parent(LIVE, path.as_ref().as_bytes())?;
            let (uid, gid) = owner();
            p.fs.symlink(LIVE, parent, name, target.as_ref().as_bytes(), uid, gid)?;
            Ok(())
        })
    }

    pub fn link_at(&self, ino: u64, parent: u64, name: &OsStr) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            p.fs.link(LIVE, ino, parent, name.as_bytes())
        })
    }

    pub fn rename_path(&self, from: impl AsRef<OsStr>, to: impl AsRef<OsStr>) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (a, old) = p.fs.resolve_parent(LIVE, from.as_ref().as_bytes())?;
            let (b, new) = p.fs.resolve_parent(LIVE, to.as_ref().as_bytes())?;
            p.fs.rename(LIVE, a, old, b, new)
        })
    }

    pub fn exchange_paths(&self, from: impl AsRef<OsStr>, to: impl AsRef<OsStr>) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (a, old) = p.fs.resolve_parent(LIVE, from.as_ref().as_bytes())?;
            let (b, new) = p.fs.resolve_parent(LIVE, to.as_ref().as_bytes())?;
            p.fs.exchange(LIVE, a, old, b, new)
        })
    }

    fn remove(&self, path: &OsStr, directory: bool) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            let (parent, name) = p.fs.resolve_parent(LIVE, path.as_bytes())?;
            let id =
                p.fs.lookup(LIVE, parent, name)?
                    .ok_or_else(|| ArgosError::NotFound(path.to_string_lossy().into_owned()))?;
            let is_dir = p.fs.stat(LIVE, id)?.kind == NamespaceKind::Directory;
            if is_dir != directory {
                return Err(if directory {
                    ArgosError::NotDirectory(path.to_string_lossy().into_owned())
                } else {
                    ArgosError::IsDirectory(path.to_string_lossy().into_owned())
                });
            }
            p.fs.unlink(LIVE, parent, name)
        })
    }

    pub fn unlink_path(&self, path: impl AsRef<OsStr>) -> Result<()> {
        self.remove(path.as_ref(), false)
    }
    pub fn rmdir_path(&self, path: impl AsRef<OsStr>) -> Result<()> {
        self.remove(path.as_ref(), true)
    }

    pub fn set_directory_quota(&self, path: impl AsRef<OsStr>, limit: u64) -> Result<()> {
        self.quota(path.as_ref(), Some(limit))
    }
    pub fn clear_directory_quota(&self, path: impl AsRef<OsStr>) -> Result<()> {
        self.quota(path.as_ref(), None)
    }
    fn quota(&self, path: &OsStr, limit: Option<u64>) -> Result<()> {
        self.transact(|p| {
            let ino = p.fs.resolve_path(LIVE, path.as_bytes(), true)?;
            p.ensure_metadata_headroom(512)?;
            p.fs.set_directory_quota(LIVE, ino, limit)
        })
    }
    pub fn directory_quota(&self, path: impl AsRef<OsStr>) -> Result<(Option<u64>, u64)> {
        self.inspect(|p| {
            let ino = p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), true)?;
            p.fs.directory_quota(LIVE, ino)
        })
    }

    pub fn setxattr_inode(&self, ino: u64, name: &str, value: &[u8]) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            p.fs.setxattr(LIVE, ino, name, value)
        })
    }
    pub fn getxattr_inode(&self, ino: u64, name: &str) -> Result<Vec<u8>> {
        self.inspect(|p| p.fs.getxattr(LIVE, ino, name))
    }
    pub fn set_posix_acl_path(
        &self,
        path: impl AsRef<OsStr>,
        default_acl: bool,
        acl: PosixAcl,
    ) -> Result<()> {
        self.transact(|p| {
            let id = p.fs.resolve_path(LIVE, path.as_ref().as_bytes(), true)?;
            p.ensure_metadata_headroom(512)?;
            let name = if default_acl {
                "system.posix_acl_default"
            } else {
                "system.posix_acl_access"
            };
            p.fs.setxattr(LIVE, id, name, &crate::acl::posix_acl_to_xattr(&acl))
        })
    }
    pub fn get_posix_acl_path(
        &self,
        path: impl AsRef<OsStr>,
        default_acl: bool,
    ) -> Result<Option<PosixAcl>> {
        let inode = self.attr_path(path, true)?;
        Ok(if default_acl {
            inode.posix_acl_default
        } else {
            inode.posix_acl_access
        })
    }
    pub fn check_access_inode(&self, ino: u64, uid: u32, gid: u32, mask: i32) -> Result<()> {
        let inode = self.attr_inode(ino)?;
        crate::frontend::managed_permissions::Identity {
            uid,
            gid,
            groups: Some(vec![gid]),
        }
        .check(
            &inode,
            crate::frontend::managed_permissions::access_mask(mask),
        )
    }
    pub fn write_inode_range_as(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
        uid: u32,
        gid: u32,
    ) -> Result<usize> {
        self.transact(|p| {
            let inode = p.fs.stat(LIVE, ino)?;
            crate::frontend::managed_permissions::Identity {
                uid,
                gid,
                groups: Some(vec![gid]),
            }
            .check(&inode, crate::acl::nfs4::WRITE_DATA)?;
            p.ensure_metadata_headroom(512)?;
            p.fs.write_at(LIVE, ino, offset, data, &p.layout)
        })
    }

    pub fn enable_encryption(&self, passphrase: &str) -> Result<()> {
        self.transact(|p| {
            p.ensure_metadata_headroom(512)?;
            p.fs.enable_encryption(passphrase)?;
            Ok(())
        })
    }
    pub fn unlock(&self, passphrase: &str) -> Result<()> {
        let mut pool = self.pool.lock();
        for epoch in pool.fs.locked_key_epochs()? {
            pool.fs.unlock_epoch(epoch, passphrase)?;
        }
        Ok(())
    }
    pub fn file_object(
        &self,
        ino: u64,
        offset: u64,
    ) -> Result<Option<crate::storage::raw::paged_metadata::objects::Object>> {
        self.inspect(|p| p.fs.file_object(LIVE, ino, offset))
    }
    pub fn file_block(&self, ino: u64, offset: u64) -> Result<Option<FileBlock>> {
        self.inspect(|p| p.fs.file_block(LIVE, ino, offset))
    }
}
fn owner() -> (u32, u32) {
    (unsafe { libc::geteuid() }, unsafe { libc::getegid() })
}
