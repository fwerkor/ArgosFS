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
    pub snapshots: Vec<String>,
    pub snapshot_staging: Vec<String>,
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
    if meta.reshape.is_some() {
        return Err(unsupported("active reshape must finish before migration"));
    }
    for (id, node) in meta.inodes.iter() {
        if node.nlink == 0 || node.nfs4_acl.is_some() {
            return Err(unsupported(format!(
                "inode {id} has unsupported lifetime or NFS4 ACL metadata"
            )));
        }
        if node.kind == NodeKind::Special {
            let kind = NamespaceKind::from_special_mode(node.mode)?;
            if node.rdev > u32::MAX as u64 || !kind.is_device() && node.rdev != 0 {
                return Err(unsupported("unrepresentable special inode rdev"));
            }
        }
        for acl in [
            node.posix_acl_access.as_ref(),
            node.posix_acl_default.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            crate::acl::validate_posix_acl(acl)?;
            if acl.entries.len() > 128 {
                return Err(unsupported("source ACL exceeds destination budget"));
            }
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
        self.fs.validate_migration_view_name(staging)?;
        let names = meta
            .raw_pool
            .snapshot_state
            .as_ref()
            .map(|state| state.names.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut stages = Vec::new();
        for (index, name) in names.iter().enumerate() {
            if name == "live" || name == staging {
                return Err(unsupported(
                    "snapshot name conflicts with destination staging/live",
                ));
            }
            self.fs.validate_migration_view_name(name)?;
            let stage = format!("migration-{}-{index}", Uuid::new_v4());
            self.fs.validate_migration_view_name(&stage)?;
            // Preflight every historical image before writing target views.
            let historical = source.migration_snapshot_image(name)?;
            preflight(&historical, self.fs.active_key_epoch()?.is_some())?;
            stages.push((name.clone(), stage));
        }
        let mut report = MigrationReport {
            source_uuid: meta.uuid.clone(),
            destination_uuid: self.pool_uuid,
            inodes: 0,
            logical_bytes: 0,
            verified_bytes: 0,
            staging: staging.into(),
            snapshots: names,
            snapshot_staging: stages.iter().map(|(_, s)| s.clone()).collect(),
        };
        for (name, stage) in &stages {
            let historical = source.migration_snapshot_image(name)?;
            self.fs.fork_view("live", stage, true)?;
            self.copy_image(&source, &historical, stage, &mut report)?;
        }
        self.fs.fork_view("live", staging, true)?;
        report.inodes = self.copy_image(&source, &meta, staging, &mut report)?;
        self.fs.publish_migration(staging, &stages)?;
        self.fs.sync()?;
        Ok(report)
    }

    fn copy_image(
        &mut self,
        source: &ArgosFs,
        meta: &Metadata,
        staging: &str,
        report: &mut MigrationReport,
    ) -> Result<usize> {
        let mut map = BTreeMap::from([(1u64, 1u64)]);
        let mut stack = vec![1u64];
        while let Some(parent) = stack.pop() {
            for (encoded, &id) in &inode(meta, parent)?.entries {
                let name = &ArgosFs::migration_entry_name(encoded);
                if name == b"." || name == b".." {
                    continue;
                }
                let node = inode(meta, id)?;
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
                                let bytes = source.migration_read_image(meta, node, pos, size)?;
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
                        let target = ArgosFs::migration_symlink_target(node)?;
                        self.fs
                            .symlink(staging, dest_parent, name, &target, node.uid, node.gid)?
                    }
                    NodeKind::Special => self.fs.mknod(
                        staging,
                        dest_parent,
                        name,
                        node.mode,
                        0,
                        node.rdev as u32,
                        node.uid,
                        node.gid,
                    )?,
                };
                map.insert(id, dest);
                self.fs.maintenance_step()?;
            }
        }
        if map.len() != meta.inodes.len() {
            return Err(bad("source contains unreachable inodes"));
        }
        for (&id, &dest) in &map {
            let node = inode(meta, id)?;
            for name in node.xattrs.keys() {
                self.fs.setxattr(
                    staging,
                    dest,
                    name,
                    &hex::decode(&node.xattrs[name])
                        .map_err(|_| bad("invalid source xattr encoding"))?,
                )?;
            }
            if let Some(limit) = node.quota_bytes {
                self.fs.set_directory_quota(staging, dest, Some(limit))?;
            }
            self.fs.restore_import_attributes(staging, dest, node)?;
            self.fs.maintenance_step()?;
        }
        self.fs.sync()?;
        self.fs.audit()?;
        // Second independently decoded read pass. Compare the logical
        // namespace, hard-link identities, attributes and data windows.
        for (&id, &dest) in &map {
            let node = inode(meta, id)?;
            let target = self.fs.stat(staging, dest)?;
            let expected_kind = match node.kind {
                NodeKind::File => NamespaceKind::File,
                NodeKind::Directory => NamespaceKind::Directory,
                NodeKind::Symlink => NamespaceKind::Symlink,
                NodeKind::Special => NamespaceKind::from_special_mode(node.mode)?,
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
                || target.rdev as u64 != node.rdev
                || target.posix_acl_access != node.posix_acl_access
                || target.posix_acl_default != node.posix_acl_default
                || target.quota_limit != node.quota_bytes
                || target.boot_critical != node.boot_critical
                || target.storage_class != node.storage_class
                || target.atime_ns != (node.atime * 1e9).round() as u64
                || target.mtime_ns != (node.mtime * 1e9).round() as u64
                || target.ctime_ns != (node.ctime * 1e9).round() as u64
            {
                return Err(bad("migrated inode attributes mismatch"));
            }
            for name in node.xattrs.keys() {
                if target.xattrs.get(name)
                    != Some(
                        &hex::decode(&node.xattrs[name])
                            .map_err(|_| bad("invalid source xattr encoding"))?,
                    )
                {
                    return Err(bad("migrated xattr mismatch"));
                }
            }
            match node.kind {
                NodeKind::Directory => {
                    let entries = node
                        .entries
                        .iter()
                        .map(|(name, &child)| (ArgosFs::migration_entry_name(name), child))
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
                            let a = source.migration_read_image(meta, node, pos, size)?;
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
                    if self.fs.readlink(staging, dest)? != ArgosFs::migration_symlink_target(node)?
                    {
                        return Err(bad("migrated symlink mismatch"));
                    }
                }
                NodeKind::Special => {}
            }
        }
        Ok(map.len())
    }
}
