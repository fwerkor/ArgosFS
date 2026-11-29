//! Offline non-destructive legacy-to-managed copy. A fresh staging view
//! is never published as live until namespace/data verification succeeds.
//! Source remains read-only; failure leaves a diagnosable staging view.
use super::*;
use crate::{
    storage::raw::paged_metadata::objects::NamespaceKind,
    types::{Inode, Metadata, NodeKind},
    ArgosFs,
};

const CHUNK: usize = 1024 * 1024;
const BLOCK: u64 = 65536;

#[derive(Debug, serde::Serialize)]
pub struct MigrationReport {
    pub source_uuid: String,
    pub destination_uuid: Uuid,
    pub inodes: usize,
    pub logical_bytes: u128,
    pub verified_bytes: u128,
    pub staging: String,
}

fn unsupported(message: impl Into<String>) -> ArgosError {
    ArgosError::Unsupported(message.into())
}

fn preflight(meta: &Metadata, encrypted_target: bool) -> Result<()> {
    if meta.encryption.enabled && !encrypted_target {
        return Err(unsupported(
            "encrypted source requires encrypted destination",
        ));
    }
    if meta.reshape.is_some()
        || meta
            .raw_pool
            .snapshot_state
            .as_ref()
            .is_some_and(|s| !s.names.is_empty() || !s.pins.is_empty())
    {
        return Err(unsupported(
            "active reshape or existing native snapshots require a snapshot-aware migration",
        ));
    }
    for (id, node) in meta.inodes.iter() {
        if node.nlink == 0
            || node.kind == NodeKind::Special
            || node.quota_bytes.is_some()
            || node.posix_acl_access.is_some()
            || node.posix_acl_default.is_some()
            || node.nfs4_acl.is_some()
        {
            return Err(unsupported(format!(
                "inode {id} has unsupported lifetime, special type, ACL or quota metadata"
            )));
        }
        if [node.atime, node.mtime, node.ctime]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0 || *v >= u64::MAX as f64 / 1e9)
        {
            return Err(unsupported(format!(
                "inode {id} has unrepresentable timestamps"
            )));
        }
        let mut bytes = 0usize;
        for (name, value) in &node.xattrs {
            let len = hex::decode(value)
                .map_err(|_| bad("invalid source xattr encoding"))?
                .len();
            if !name.starts_with("user.")
                || name.len() <= 5
                || name.len() > 255
                || name.contains(char::from(0))
                || len > 4096
            {
                return Err(unsupported(format!(
                    "inode {id} has unsupported xattr {name}"
                )));
            }
            bytes = bytes
                .checked_add(name.len() + len)
                .ok_or_else(|| bad("source xattr length overflow"))?;
        }
        if node.xattrs.len() > 32 || bytes > 16384 {
            return Err(unsupported(format!(
                "inode {id} exceeds destination xattr budget"
            )));
        }
    }
    Ok(())
}

fn inode(meta: &Metadata, id: u64) -> Result<&Inode> {
    meta.inodes
        .get(&id)
        .ok_or_else(|| bad("source directory references missing inode"))
}

fn windows(node: &Inode) -> Result<Vec<(u64, u64)>> {
    if node.size == 0 {
        return Ok(Vec::new());
    }
    if node.inline_data.is_some() {
        return Ok(vec![(0, node.size)]);
    }
    // Include complete managed blocks touched by a source data extent.
    // This verifies zero-filled gaps within those blocks without scanning
    // terabytes of wholly sparse ranges.
    let mut ranges = Vec::<(u64, u64)>::new();
    for block in node.blocks.iter() {
        let end = block
            .raw_offset
            .checked_add(block.raw_size as u64)
            .ok_or_else(|| bad("source block range overflow"))?
            .min(node.size);
        if block.raw_offset >= end {
            continue;
        }
        let start = block.raw_offset / BLOCK * BLOCK;
        let end = end.div_ceil(BLOCK).saturating_mul(BLOCK).min(node.size);
        ranges.push((start, end));
    }
    ranges.sort_unstable();
    let mut merged = Vec::<(u64, u64)>::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    Ok(merged)
}

impl ManagedPool {
    /// Copy a complete legacy source protected by local exclusive leases.
    /// Destination must have an empty live view and no outstanding orphans.
    /// The named staging view is retained on failure, so the operator can
    /// audit or delete it before retrying. No in-place overwrite is offered.
    pub fn migrate_from(
        &mut self,
        kind: BackendKind,
        paths: &[PathBuf],
        staging: &str,
    ) -> Result<MigrationReport> {
        if staging == "live"
            || !self.fs.readdir("live", 1, None, 1)?.0.is_empty()
            || !self.fs.pending_orphans("live", 1)?.is_empty()
        {
            return Err(ArgosError::Conflict(
                "migration requires empty live destination and separate staging view".into(),
            ));
        }
        if self.available.len() != self.layout.devices.len() {
            return Err(unsupported(
                "migration requires complete destination membership",
            ));
        }
        let source = ArgosFs::open_exclusive_migration_source(kind, paths)?;
        let meta = source.metadata_snapshot();
        preflight(&meta, self.fs.active_key_epoch()?.is_some())?;
        if meta.uuid == self.pool_uuid.to_string() {
            return Err(bad("source and destination identities match"));
        }
        self.fs.fork_view("live", staging, true)?;
        let mut map = BTreeMap::from([(1u64, 1u64)]);
        let mut stack = vec![1u64];
        let mut report = MigrationReport {
            source_uuid: meta.uuid.clone(),
            destination_uuid: self.pool_uuid,
            inodes: 0,
            logical_bytes: 0,
            verified_bytes: 0,
            staging: staging.into(),
        };
        while let Some(parent) = stack.pop() {
            for entry in source.readdir(parent)? {
                let name = &entry.name_bytes;
                if name == b"." || name == b".." {
                    continue;
                }
                let id = entry.attr.ino;
                let node = inode(&meta, id)?;
                let dest_parent = map[&parent];
                if let Some(&dest) = map.get(&id) {
                    if node.kind == NodeKind::Directory {
                        return Err(bad("source directory cycle or hard link"));
                    }
                    self.fs.link(staging, dest, dest_parent, name)?;
                    continue;
                }
                let dest = match node.kind {
                    NodeKind::Directory => {
                        let dest = self.fs.create(
                            staging,
                            dest_parent,
                            name,
                            NamespaceKind::Directory,
                            node.mode,
                            node.uid,
                            node.gid,
                        )?;
                        stack.push(id);
                        dest
                    }
                    NodeKind::File => {
                        let dest = self.fs.create(
                            staging,
                            dest_parent,
                            name,
                            NamespaceKind::File,
                            node.mode,
                            node.uid,
                            node.gid,
                        )?;
                        self.fs.truncate(staging, dest, node.size, &self.layout)?;
                        report.logical_bytes += u128::from(node.size);
                        let layout = ObjectLayout {
                            tier: node.storage_class,
                            ..self.layout.clone()
                        };
                        for (start, end) in windows(node)? {
                            let mut pos = start;
                            while pos < end {
                                let size = (end - pos).min(CHUNK as u64) as usize;
                                let bytes = source.read_inode(id, pos, size, false)?;
                                if bytes.len() != size {
                                    return Err(bad("short source data read"));
                                }
                                // All-zero blocks need not allocate physical space.
                                if bytes.iter().any(|b| *b != 0) {
                                    self.fs.write_at(staging, dest, pos, &bytes, &layout)?;
                                }
                                pos += size as u64;
                                self.fs.maintenance_step()?;
                            }
                        }
                        dest
                    }
                    NodeKind::Symlink => {
                        let target = source.readlink_inode_bytes(id)?;
                        self.fs
                            .symlink(staging, dest_parent, name, &target, node.uid, node.gid)?
                    }
                    NodeKind::Special => return Err(unsupported("source special inode")),
                };
                map.insert(id, dest);
                self.fs.maintenance_step()?;
            }
        }
        if map.len() != meta.inodes.len() {
            return Err(bad("source contains unreachable inodes"));
        }
        for (&id, &dest) in &map {
            let node = inode(&meta, id)?;
            for name in node.xattrs.keys() {
                self.fs
                    .setxattr(staging, dest, name, &source.getxattr_inode(id, name)?)?;
            }
            self.fs.restore_import_attributes(staging, dest, node)?;
            self.fs.maintenance_step()?;
        }
        self.fs.sync()?;
        self.fs.audit()?;
        // Second independently decoded read pass. Compare the logical
        // namespace, hard-link identities, attributes and data windows.
        for (&id, &dest) in &map {
            let node = inode(&meta, id)?;
            let target = self.fs.stat(staging, dest)?;
            let expected_kind = match node.kind {
                NodeKind::File => NamespaceKind::File,
                NodeKind::Directory => NamespaceKind::Directory,
                NodeKind::Symlink => NamespaceKind::Symlink,
                NodeKind::Special => return Err(unsupported("source special inode")),
            };
            if target.kind != expected_kind
                || target.mode != node.mode & 0o7777
                || target.uid != node.uid
                || target.gid != node.gid
                || target.nlink() != u64::from(node.nlink)
                || target.size
                    != if node.kind == NodeKind::Directory {
                        0
                    } else {
                        node.size
                    }
                || target.xattrs.len() != node.xattrs.len()
                || target.boot_critical != node.boot_critical
                || target.storage_class != node.storage_class
                || target.atime_ns != (node.atime * 1e9).round() as u64
                || target.mtime_ns != (node.mtime * 1e9).round() as u64
                || target.ctime_ns != (node.ctime * 1e9).round() as u64
            {
                return Err(bad("migrated inode attributes mismatch"));
            }
            for name in node.xattrs.keys() {
                if target.xattrs.get(name) != Some(&source.getxattr_inode(id, name)?) {
                    return Err(bad("migrated xattr mismatch"));
                }
            }
            match node.kind {
                NodeKind::Directory => {
                    let entries = source
                        .readdir(id)?
                        .into_iter()
                        .filter(|e| e.name_bytes != b"." && e.name_bytes != b"..")
                        .map(|e| (e.name_bytes, e.attr.ino))
                        .collect::<BTreeMap<_, _>>();
                    let mut cursor = None;
                    let mut count = 0;
                    loop {
                        let (page, more) =
                            self.fs.readdir(staging, dest, cursor.as_deref(), 128)?;
                        for (name, child) in &page {
                            let source_child = entries
                                .get(name)
                                .ok_or_else(|| bad("unexpected migrated directory entry"))?;
                            if map.get(source_child) != Some(child) {
                                return Err(bad("migrated directory identity mismatch"));
                            }
                            count += 1;
                        }
                        cursor = page.last().map(|e| e.0.clone());
                        if !more {
                            break;
                        }
                    }
                    if count != entries.len() {
                        return Err(bad("migrated directory count mismatch"));
                    }
                }
                NodeKind::File => {
                    for (start, end) in windows(node)? {
                        let mut pos = start;
                        while pos < end {
                            let size = (end - pos).min(CHUNK as u64) as usize;
                            let a = source.read_inode(id, pos, size, false)?;
                            let b = self.fs.read_at(staging, dest, pos, size)?;
                            if a.len() != size || a != b {
                                return Err(ArgosError::Checksum(format!(
                                    "migration readback mismatch inode {id} offset {pos}"
                                )));
                            }
                            report.verified_bytes += size as u128;
                            pos += size as u64;
                        }
                    }
                }
                NodeKind::Symlink => {
                    if self.fs.readlink(staging, dest)? != source.readlink_inode_bytes(id)? {
                        return Err(bad("migrated symlink mismatch"));
                    }
                }
                NodeKind::Special => return Err(unsupported("source special inode")),
            }
        }
        report.inodes = map.len();
        self.fs.rollback("live", staging)?;
        self.fs.sync()?;
        // Keep the verified staging view as an explicit recovery anchor.
        // The operator can delete it after confirming the new mount.
        Ok(report)
    }
}
