//! Test setup and independent observations of the certified pool, without
//! reconstructing the retired whole-volume metadata model.
use anyhow::{ensure, Result};
use argosfs::backend::StorageBackend;
use argosfs::storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind};
use argosfs::types::{BackendKind, Compression, FileBlock, VolumeConfig};
use argosfs::{ArgosError, Volume};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Storage format is orthogonal to workload profiles and fault schedules.
/// Keep format selection at pool creation; reopens discover it from disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataFormat {
    #[default]
    Replicated,
    Ec,
    BlockTree,
}

impl MetadataFormat {
    pub fn is_default(&self) -> bool {
        *self == Self::Replicated
    }

    pub fn verify(self, fs: &Volume) -> Result<()> {
        let actual = fs.inspect(|pool| {
            Ok(if pool.uses_block_tree() {
                Self::BlockTree
            } else if pool.uses_ec_metadata() {
                Self::Ec
            } else {
                Self::Replicated
            })
        })?;
        ensure!(actual == self, "fixture metadata format mismatch");
        Ok(())
    }

    pub fn format(
        self,
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
    ) -> Result<Volume> {
        // Use the same block size as the existing replicated fixture, so changing
        // format alone does not also change the workload's physical geometry.
        let fs = match self {
            MetadataFormat::Replicated => {
                Volume::format_with_block_size(kind, paths, k, m, label, block_size)?
            }
            MetadataFormat::Ec => Volume::from_pool(ManagedPool::format_ec_with_block_size(
                kind, paths, k, m, label, block_size,
            )?),
            MetadataFormat::BlockTree => Volume::from_pool(ManagedPool::format_block_tree(
                kind, paths, k, m, label, block_size,
            )?),
        };
        self.verify(&fs)?;
        ensure!(
            fs.inspect(|pool| Ok(pool.fs.block_size()))? == block_size,
            "fixture block size mismatch"
        );
        Ok(fs)
    }
}

pub fn create(
    images: &[PathBuf],
    config: VolumeConfig,
    size: u64,
    label: &str,
    format: MetadataFormat,
) -> Result<Volume> {
    let sizes = vec![size; images.len()];
    create_sized(images, config, &sizes, label, format)
}

pub fn create_sized(
    images: &[PathBuf],
    config: VolumeConfig,
    sizes: &[u64],
    label: &str,
    format: MetadataFormat,
) -> Result<Volume> {
    ensure!(
        images.len() == config.k + config.m && images.len() == sizes.len(),
        "certified layout must use every member"
    );
    for (path, &size) in images.iter().zip(sizes) {
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?
            .set_len(size)?;
    }
    let fs = format.format(
        BackendKind::LoopBlock,
        images,
        config.k as u32,
        config.m as u32,
        label,
        config.chunk_size as u64,
    )?;
    fs.set_compression(config.compression, config.compression_level)?;
    Ok(fs)
}

/// Per-handle options are deliberately reapplied after opening a fixture.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Runtime {
    pub cache_bytes: u64,
    pub deferred_metadata: bool,
}

impl Runtime {
    pub fn from_config(config: &VolumeConfig) -> Self {
        Self {
            cache_bytes: config.l2_cache_bytes,
            deferred_metadata: config.defer_metadata_commit,
        }
    }

    pub fn apply(self, fs: &Volume, dir: &Path) -> Result<()> {
        if self.cache_bytes > 0 {
            fs.transact(|pool| {
                // Match the production frontend: do not cache decrypted payload.
                if pool.fs.active_key_epoch()?.is_none() {
                    pool.fs
                        .set_block_cache(Arc::new(argosfs::cache::BlockCache::new(
                            dir.join("block-cache"),
                            0,
                            self.cache_bytes,
                        )));
                }
                Ok(())
            })?;
        }
        fs.set_atest_deferred_metadata(self.deferred_metadata)?;
        Ok(())
    }
}

/// Exercise the supported replacement API without duplicating the topology
/// oracle. Replicated pools retain coverage of the mounted replacement path.
pub fn replace_missing(fs: Volume, disk: &str, path: PathBuf) -> Result<Volume> {
    if fs.inspect(|pool| Ok(pool.uses_ec_metadata() || pool.uses_block_tree()))? {
        let (pool, _) = fs.into_pool()?.replace_missing(disk, path)?;
        let fs = Volume::from_pool(pool);
        fs.unlock(crate::combinations::TEST_KEY)?;
        Ok(fs)
    } else {
        fs.transact(|pool| pool.replace_missing_mounted(disk, path).map(|_| ()))?;
        Ok(fs)
    }
}

pub fn open(images: &[PathBuf]) -> argosfs::Result<Volume> {
    let fs = Volume::open(BackendKind::LoopBlock, images, true)?;
    fs.unlock(crate::combinations::TEST_KEY)?;
    fs.transact(|pool| {
        for (disk, result) in pool.fs.repair_metadata_members()? {
            result.map_err(|e| {
                ArgosError::CorruptedMetadata(format!("metadata recovery on {disk}: {e}"))
            })?;
        }
        Ok(())
    })?;
    Ok(fs)
}

pub fn open_with_backend(
    images: &[PathBuf],
    decorate: impl FnOnce(Arc<dyn StorageBackend>) -> Arc<dyn StorageBackend> + 'static,
) -> argosfs::Result<Volume> {
    let fs = Volume::open_with_backend(BackendKind::LoopBlock, images, true, decorate)?;
    fs.unlock(crate::combinations::TEST_KEY)?;
    Ok(fs)
}

pub fn blocks(fs: &Volume, ino: u64) -> argosfs::Result<Vec<FileBlock>> {
    let node = fs.attr_inode(ino)?;
    let mut blocks = Vec::new();
    let block_size = fs.inspect(|p| Ok(p.fs.block_size()))?;
    for offset in (0..node.size).step_by(block_size as usize) {
        if let Some(block) = fs.file_block(ino, offset)? {
            blocks.push(block);
        }
    }
    Ok(blocks)
}

pub fn names(fs: &Volume, ino: u64) -> Result<BTreeSet<String>> {
    fs.readdir(ino)?
        .into_iter()
        .map(|(name, _)| Ok(String::from_utf8(name)?))
        .collect()
}

pub fn verify_structure(fs: &Volume) -> Result<()> {
    let root = fs.resolve_path("/", true)?;
    let mut visited = BTreeSet::new();
    let mut refs = BTreeMap::<u64, u64>::new();
    let mut todo = vec![root];
    while let Some(id) = todo.pop() {
        let inode = fs.attr_inode(id)?;
        ensure!(inode.id == id, "inode identity mismatch");
        if !visited.insert(id) {
            ensure!(
                inode.kind != NamespaceKind::Directory,
                "directory cycle or multiple parents"
            );
            continue;
        }
        if inode.kind == NamespaceKind::Directory {
            let entries = fs.readdir(id)?;
            let mut subdirs = 0;
            let mut names = BTreeSet::new();
            for (name, child) in entries {
                ensure!(names.insert(name), "duplicate directory name");
                let child_node = fs.attr_inode(child)?;
                if child_node.kind == NamespaceKind::Directory {
                    ensure!(child_node.parent == id, "directory parent mismatch");
                    subdirs += 1;
                }
                *refs.entry(child).or_default() += 1;
                todo.push(child);
            }
            ensure!(inode.nlink() == 2 + subdirs, "directory nlink mismatch");
        }
    }
    for (id, count) in refs {
        let node = fs.attr_inode(id)?;
        if node.kind != NamespaceKind::Directory {
            ensure!(node.nlink() == count, "hard-link count mismatch: {id}");
        }
    }
    Ok(())
}

#[derive(Default, Debug)]
pub struct ScrubReport {
    pub errors: Vec<String>,
    pub failures: Vec<argosfs::storage::raw::paged_metadata::objects::ScrubFailure>,
    pub unrecoverable_files: usize,
    pub damaged: usize,
    pub repaired: usize,
}

pub fn scrub(fs: &Volume, repair: bool) -> argosfs::Result<ScrubReport> {
    fs.transact(|pool| {
        let mut cursor = None;
        let mut result = ScrubReport::default();
        let layout = pool.layout.clone();
        loop {
            if repair {
                pool.ensure_metadata_headroom(512)?;
            }
            let page = pool.fs.scrub_page(cursor, 16, repair.then_some(&layout))?;
            result.damaged += page.damaged;
            result.repaired += page.repaired;
            result.unrecoverable_files += page.failures.len();
            result.errors.extend(
                page.failures
                    .iter()
                    .map(|f| format!("object {}: {}", f.object, f.error)),
            );
            result.failures.extend(page.failures);
            cursor = page.next;
            if !page.more {
                break;
            }
            if cursor.is_none() {
                return Err(ArgosError::CorruptedMetadata(
                    "scrub made no progress".into(),
                ));
            }
        }
        if pool.uses_block_tree() {
            let meta = pool.fs.scrub_metadata(None, repair)?;
            result.damaged += meta.damaged as usize;
            result.repaired += meta.repaired as usize;
            result.unrecoverable_files += meta.failed as usize;
            result.errors.extend(
                meta.failures
                    .iter()
                    .map(|(id, err)| format!("metadata block {id}: {err}")),
            );
        }
        if repair {
            pool.fs.sync()?;
        }
        Ok(result)
    })
}

pub fn collect(fs: &Volume) -> argosfs::Result<()> {
    fs.transact(|pool| {
        pool.fs.sync()?;
        for _ in 0..16384 {
            let audit = pool.fs.audit()?;
            if audit.retired_edges == 0 && audit.retired_placements == 0 {
                return pool.fs.sync();
            }
            pool.ensure_metadata_headroom(512)?;
            pool.fs.maintenance_step()?;
        }
        Err(ArgosError::Conflict(
            "retired object collection did not converge".into(),
        ))
    })
}

pub fn verify_clean(fs: &Volume) -> Result<()> {
    verify_structure(fs)?;
    fs.inspect(|pool| pool.fs.audit().map(|_| ()))?;
    let report = scrub(fs, false)?;
    ensure!(
        report.errors.is_empty() && report.damaged == 0,
        "payload verification failed: {report:?}"
    );
    Ok(())
}

pub fn reshape(fs: &Volume, k: usize, m: usize) -> argosfs::Result<()> {
    fs.transact(|pool| pool.reconfigure_mounted(&[], &[], k as u32, m as u32, None))
}

pub fn rebalance(fs: &Volume, member: Option<&str>, budget: usize) -> argosfs::Result<usize> {
    fs.transact(|pool| {
        let mut cursor = None;
        let mut moved = 0;
        while moved < budget {
            let (objects, more) = pool.fs.objects_page(cursor, 16)?;
            for object in objects {
                cursor = Some(object.id);
                let placement = &object.placement.encoding;
                let current = placement.shards.len() == pool.layout.devices.len()
                    && placement
                        .shards
                        .iter()
                        .all(|s| pool.layout.devices.contains(&s.disk_id))
                    && placement.shards.len()
                        == pool.layout.data_shards + pool.layout.parity_shards
                    && placement.layout_id
                        == format!(
                            "managed-rs-v1:{}:{}",
                            pool.layout.data_shards, pool.layout.parity_shards
                        );
                if member.is_some_and(|id| placement.shards.iter().any(|s| s.disk_id == id))
                    || (member.is_none() && current)
                {
                    continue;
                }
                pool.ensure_metadata_headroom(512)?;
                pool.fs.reencode_object(object.id, &pool.layout)?;
                moved += 1;
                if moved == budget {
                    break;
                }
            }
            if !more {
                break;
            }
        }
        pool.fs.maintenance_step()?;
        Ok(moved)
    })
}

pub fn compression(fs: &Volume) -> argosfs::Result<Compression> {
    fs.inspect(|pool| Ok(pool.layout.compression))
}
