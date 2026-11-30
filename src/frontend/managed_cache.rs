//! Bounded decoded caches of one authenticated namespace generation.
//! Authorization is never cached: callers still evaluate each request's identity.
use crate::{
    error::{ArgosError, Result},
    storage::raw::paged_metadata::objects::{ManagedFilesystem, NamespaceInode},
};
use parking_lot::Mutex;
use std::{collections::BTreeMap, sync::Arc};

const INODE_LIMIT: usize = 4096;
const PAGE_LIMIT: usize = 32;
pub(super) const DIRECTORY_PAGE: u64 = 128;
type Page = (Vec<(Vec<u8>, u64)>, bool);

#[derive(Default)]
struct GenerationCache {
    root: Option<[u8; 32]>,
    inodes: BTreeMap<u64, NamespaceInode>,
    pages: BTreeMap<(u64, u64), Arc<Page>>,
}

impl GenerationCache {
    fn select(&mut self, root: [u8; 32]) {
        if self.root != Some(root) {
            self.root = Some(root);
            self.inodes.clear();
            self.pages.clear();
        }
    }
}

/// One cache per mounted view. Root replacement invalidates both positive
/// attributes and directory cookies, including configuration changes. Never
/// serve cached records through a fenced writer.
#[derive(Default)]
pub(super) struct NamespaceCache(Mutex<GenerationCache>);

impl NamespaceCache {
    fn root(fs: &ManagedFilesystem) -> Result<[u8; 32]> {
        if fs.configuration_fenced() {
            return Err(ArgosError::IndeterminateCommit(
                "mounted namespace requires reopen".into(),
            ));
        }
        Ok(fs.root_hash())
    }

    pub(super) fn stat(
        &self,
        fs: &ManagedFilesystem,
        view: &str,
        ino: u64,
    ) -> Result<NamespaceInode> {
        let root = Self::root(fs)?;
        {
            let mut cache = self.0.lock();
            cache.select(root);
            if let Some(node) = cache.inodes.get(&ino) {
                return Ok(node.clone());
            }
        }
        let node = fs.stat(view, ino)?;
        // Plain inodes are fixed-size. Do not admit attacker-sized xattrs,
        // ACLs or symlink payloads into this decoded cache.
        if node.xattrs.is_empty()
            && node.posix_acl_access.is_none()
            && node.posix_acl_default.is_none()
            && node.nfs4_acl.is_none()
            && node.symlink.is_none()
        {
            let mut cache = self.0.lock();
            cache.select(root);
            if cache.inodes.len() >= INODE_LIMIT {
                cache.inodes.clear();
            }
            cache.inodes.insert(ino, node.clone());
        }
        Ok(node)
    }

    pub(super) fn directory_page(
        &self,
        fs: &ManagedFilesystem,
        view: &str,
        ino: u64,
        index: u64,
    ) -> Result<(u64, Arc<Page>)> {
        let root = Self::root(fs)?;
        let start = index / DIRECTORY_PAGE * DIRECTORY_PAGE;
        let key = (ino, start);
        {
            let mut cache = self.0.lock();
            cache.select(root);
            if let Some(page) = cache.pages.get(&key) {
                return Ok((start, Arc::clone(page)));
            }
        }
        let page = Arc::new(fs.readdir_at(view, ino, start, DIRECTORY_PAGE as usize)?);
        let mut cache = self.0.lock();
        cache.select(root);
        if cache.pages.len() >= PAGE_LIMIT {
            cache.pages.clear();
        }
        cache.pages.insert(key, Arc::clone(&page));
        Ok((start, page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind},
        types::BackendKind,
    };

    #[test]
    fn decoded_cache_tracks_certified_generation_and_fences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool = ManagedPool::format(BackendKind::LoopBlock, &[path], 1, 0, "cache").unwrap();
        let fs = &mut pool.fs;
        let ino = fs
            .create("live", 1, b"old", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let cache = NamespaceCache::default();
        assert_eq!(cache.stat(fs, "live", ino).unwrap().size, 0);
        let (_, first) = cache.directory_page(fs, "live", 1, 0).unwrap();
        let (_, second) = cache.directory_page(fs, "live", 1, 0).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        fs.rename("live", 1, b"old", 1, b"new").unwrap();
        fs.write_at("live", ino, 0, b"abc", &pool.layout).unwrap();
        assert_eq!(cache.stat(fs, "live", ino).unwrap().size, 3);
        let (_, updated) = cache.directory_page(fs, "live", 1, 0).unwrap();
        assert_eq!(updated.0, vec![(b"new".to_vec(), ino)]);
        assert!(!Arc::ptr_eq(&first, &updated));
        fs.fence_configuration();
        assert!(cache.stat(fs, "live", ino).is_err());
        assert!(cache.directory_page(fs, "live", 1, 0).is_err());
    }
}
