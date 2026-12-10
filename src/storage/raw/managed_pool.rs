//! Managed metadata pool envelope with segmented storage and certified epochs. All geometry is
//! replicated in an immutable catalog, read under exclusive local leases.
use super::{
    format::*,
    member_header,
    paged_metadata::{
        objects::{DataRegion, ManagedFilesystem, MemberObservation, ObjectLayout},
        Arena, TypedMetadata,
    },
};
use crate::{
    backend::{FileBlockBackend, StorageBackend},
    error::{ArgosError, Result},
    types::{BackendKind, StorageTier},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use uuid::Uuid;

mod ec_metadata;
mod ec_worker;
mod epochs;
mod io;
use io::PoolIo;
mod replacement;
mod segmented;
mod topology;

const MAGIC: &[u8; 8] = b"ARGMGT01";
// A single full-width GF(256) layout can address at most 256 shards.
const LIMIT: usize = 256;
const CATALOG_BYTES: usize = 4096 * (LIMIT + 1);

// These are the immutable bootstrap geometry requirements of the sole
// production format, not the evolving pool feature set. Optional features
// belong to the certified root (MetadataFeatures), which can be changed
// transactionally without rewriting genesis headers or membership catalogs.
fn valid_flags(flags: u64) -> bool {
    let base = epochs::FLAGS | segmented::FLAG;
    flags == base
        || flags == base | REQUIRED_FEATURE_MANAGED_EC_METADATA
        || flags == base | REQUIRED_FEATURE_MANAGED_BLOCK_TREE
}
pub(super) fn ec_metadata_enabled(headers: &[RawSuperblock]) -> bool {
    headers
        .first()
        .is_some_and(|sb| sb.required_feature_flags & REQUIRED_FEATURE_MANAGED_EC_METADATA != 0)
}
pub(super) fn block_tree_enabled(headers: &[RawSuperblock]) -> bool {
    headers
        .first()
        .is_some_and(|sb| sb.required_feature_flags & REQUIRED_FEATURE_MANAGED_BLOCK_TREE != 0)
}
fn bad(message: &str) -> ArgosError {
    ArgosError::IncompatibleFormat(message.into())
}

fn encode_catalog(headers: &[RawSuperblock]) -> Result<Vec<u8>> {
    validate_catalog(headers)?;
    let mut out = vec![0; CATALOG_BYTES];
    out[..8].copy_from_slice(MAGIC);
    out[8..12].copy_from_slice(&(headers.len() as u32).to_be_bytes());
    for (i, sb) in headers.iter().enumerate() {
        let start = 16 + i * SUPERBLOCK_SIZE;
        out[start..start + SUPERBLOCK_SIZE].copy_from_slice(&sb.encode());
    }
    let digest = crate::util::digest(&out[..CATALOG_BYTES - 32]);
    out[CATALOG_BYTES - 32..].copy_from_slice(&digest);
    Ok(out)
}

fn decode_catalog(bytes: &[u8]) -> Result<Vec<RawSuperblock>> {
    if bytes.len() != CATALOG_BYTES
        || &bytes[..8] != MAGIC
        || bytes[12..16] != [0; 4]
        || crate::util::digest(&bytes[..CATALOG_BYTES - 32])[..] != bytes[CATALOG_BYTES - 32..]
    {
        return Err(bad("invalid managed metadata catalog"));
    }
    let count = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if !(1..=LIMIT).contains(&count) {
        return Err(bad("invalid managed member count"));
    }
    let end = 16 + count * SUPERBLOCK_SIZE;
    if bytes[end..CATALOG_BYTES - 32].iter().any(|&b| b != 0) {
        return Err(bad("invalid managed catalog padding"));
    }
    let headers = bytes[16..end]
        .as_chunks::<{ SUPERBLOCK_SIZE }>()
        .0
        .iter()
        .map(|value| RawSuperblock::decode(value))
        .collect::<Result<Vec<_>>>()?;
    validate_catalog(&headers)?;
    Ok(headers)
}

fn validate_catalog(headers: &[RawSuperblock]) -> Result<()> {
    let first = headers
        .first()
        .ok_or_else(|| bad("empty managed catalog"))?;
    let count = headers.len();
    if count > LIMIT
        || first.k == 0
        || first.k as usize + first.m as usize != count
        || !ManagedFilesystem::supports_block_size(first.chunk_size)
    {
        return Err(bad("invalid managed layout"));
    }
    let mut uuids = BTreeSet::new();
    for (index, sb) in headers.iter().enumerate() {
        if sb.pool_uuid != first.pool_uuid
            || sb.k != first.k
            || sb.m != first.m
            || sb.chunk_size != first.chunk_size
            || sb.required_feature_flags != first.required_feature_flags
            || !valid_flags(sb.required_feature_flags)
            || sb.generation != 1
            || sb.disk_index as usize != index
            || sb.disk_id != format!("disk-{index:04}")
            || !uuids.insert(sb.device_uuid)
            || sb.allocator.length < CATALOG_BYTES as u64
        {
            return Err(bad("inconsistent managed metadata catalog"));
        }
    }
    Ok(())
}

fn lease(kind: BackendKind, paths: &[PathBuf]) -> Result<FileBlockBackend> {
    if paths.is_empty() || paths.len() > LIMIT * 2 {
        return Err(bad("managed metadata requires 1..512 discovery paths"));
    }
    let ids = paths
        .iter()
        .enumerate()
        .map(|(i, path)| (format!("disk-{i:04}"), path.clone()))
        .collect();
    match kind {
        // Host members are ordinary local files created under the volume
        // directory, so they take the same exclusive advisory lease as loop
        // images. Nothing about the metadata format depends on which it is.
        BackendKind::Host => FileBlockBackend::open_host_exclusive(ids),
        BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids),
        BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids),
    }
}

/// Resolve the member image paths for a host volume, creating them on first
/// use. A host volume keeps its members inside its own `.argosfs/host`
/// directory so the whole volume stays a single movable tree.
pub fn host_member_paths(
    root: &std::path::Path,
    count: usize,
    member_bytes: u64,
) -> Result<Vec<PathBuf>> {
    let backend = crate::storage::backend::HostMemberBackend::ensure(root, count, member_bytes)?;
    Ok(backend
        .list_devices()?
        .into_iter()
        .map(|device| device.path)
        .collect())
}
fn geometry(headers: &[RawSuperblock]) -> Vec<DataRegion> {
    headers
        .iter()
        .map(|sb| DataRegion {
            disk_id: sb.disk_id.clone(),
            start: sb.data.offset,
            end: sb.data.offset + sb.data.length,
            block_size: 4096,
            additional: Vec::new(),
        })
        .collect()
}

/// Set a fresh member's metadata region and slide the allocator and data
/// regions to follow it. Only valid before any metadata is written.
fn set_metadata_length(sb: &mut RawSuperblock, target: u64) -> Result<()> {
    let target = target / 4096 * 4096;
    if target == sb.metadata.length {
        return Ok(());
    }
    let allocator_offset = sb
        .metadata
        .offset
        .checked_add(target)
        .ok_or_else(|| bad("metadata arena offset overflow"))?;
    let data_offset = allocator_offset
        .checked_add(sb.allocator.length)
        .ok_or_else(|| bad("metadata arena data offset overflow"))?;
    if data_offset
        .checked_add(4096)
        .is_none_or(|end| end > sb.backup_superblock_offset)
    {
        return Err(bad("metadata arena does not fit member"));
    }
    sb.metadata.length = target;
    sb.allocator.offset = allocator_offset;
    sb.data.offset = data_offset;
    sb.data.length = sb.backup_superblock_offset - data_offset;
    Ok(())
}

pub struct ManagedPool {
    pub fs: ManagedFilesystem,
    pub pool_uuid: Uuid,
    pub layout: ObjectLayout,
    pub available: Vec<String>,
    headers: Vec<RawSuperblock>,
    epoch: epochs::Epoch,
    backend: FileBlockBackend,
    io: PoolIo,
}
/// Immutable identity of a mounted member at the start of an external probe.
#[derive(Clone)]
pub(crate) struct SmartTarget {
    pub disk_id: String,
    pub device_uuid: Uuid,
    pub path: PathBuf,
}

pub(crate) struct SmartSample {
    pub target: SmartTarget,
    pub probe: crate::types::DiskProbe,
    pub json: Option<Vec<u8>>,
    pub collected_at: f64,
}

impl ManagedPool {
    /// Never overwrites a recognized pool or a nonzero protected region.
    /// Fresh format only: no force option or in-place migration.
    pub fn format(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
    ) -> Result<Self> {
        Self::format_with_block_size(kind, paths, k, m, label, 65536)
    }

    pub fn format_with_block_size(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
    ) -> Result<Self> {
        Self::format_with_mode(kind, paths, k, m, label, block_size, false, false, None)
    }

    /// Format a pool whose bulk metadata is erasure-coded instead of fully
    /// replicated on every member.
    pub fn format_ec_with_block_size(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
    ) -> Result<Self> {
        Self::format_with_mode(kind, paths, k, m, label, block_size, true, false, None)
    }

    /// Format a ZFS-style pool with shared per-member block allocation and
    /// self-describing erasure-coded `BlockPtr` metadata blocks.
    pub fn format_block_tree(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
    ) -> Result<Self> {
        Self::format_with_mode(kind, paths, k, m, label, block_size, false, true, None)
    }

    /// Format either metadata layout with an explicit per-member metadata
    /// region size. `arena_size` is the requested metadata bytes per member;
    /// the resulting region is at least that large after the allocator map is
    /// provisioned.
    #[allow(clippy::too_many_arguments)] // format policy
    pub fn format_with_block_size_and_arena(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
        ec_metadata: bool,
        arena_size: Option<u64>,
    ) -> Result<Self> {
        Self::format_with_mode(
            kind,
            paths,
            k,
            m,
            label,
            block_size,
            ec_metadata,
            false,
            arena_size,
        )
    }

    #[allow(clippy::too_many_arguments)] // format policy
    fn format_with_mode(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        block_size: u64,
        ec_metadata: bool,
        block_tree: bool,
        arena_size: Option<u64>,
    ) -> Result<Self> {
        if !ManagedFilesystem::supports_block_size(block_size) {
            return Err(bad(
                "block size must be a power of two between 4 KiB and 1 MiB",
            ));
        }
        if paths.len() > LIMIT
            || k == 0
            || k.checked_add(m).map(|n| n as usize) != Some(paths.len())
        {
            return Err(bad("layout must use every member"));
        }
        let backend = lease(kind, paths)?;
        let pool = Uuid::new_v4();
        let mut headers = Vec::new();
        for (index, d) in backend.list_devices()?.into_iter().enumerate() {
            let mut sb = RawSuperblock::new(
                pool,
                Uuid::new_v4(),
                d.device_id,
                index as u32,
                k,
                m,
                block_size,
                d.capacity,
                label.into(),
            )?;
            sb.required_feature_flags = epochs::FLAGS | segmented::FLAG;
            if block_tree {
                sb.required_feature_flags |= REQUIRED_FEATURE_MANAGED_BLOCK_TREE;
                // Only a tiny fixed 256 KiB replicated Root Ring is reserved;
                // all bulk metadata shares the unified DataRegion with data.
                set_metadata_length(
                    &mut sb,
                    crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE,
                )?;
            } else {
                if ec_metadata {
                    sb.required_feature_flags |= REQUIRED_FEATURE_MANAGED_EC_METADATA;
                }
                let target = match arena_size {
                    Some(bytes) => {
                        if !bytes.is_multiple_of(4096) {
                            return Err(bad("--arena-size must be 4 KiB aligned"));
                        }
                        if bytes > d.capacity / 2 {
                            return Err(bad(
                                "--arena-size must leave at least half the member for data",
                            ));
                        }
                        if bytes < 8 * 4096 {
                            return Err(bad("--arena-size is too small"));
                        }
                        Some(bytes)
                    }
                    // The EC fixed-arena default is capacity/12, bounded to
                    // 64 MiB..4 GiB. On the 31 GB pool cards this is about
                    // 2.6 GiB per member; the legacy capacity/64 region filled
                    // during a full Borg repository write.
                    None if ec_metadata => Some(
                        (d.capacity / 12)
                            .clamp(64 * 1024 * 1024, 4 * 1024 * 1024 * 1024)
                            .min(d.capacity / 2)
                            / 4096
                            * 4096,
                    ),
                    None => None,
                };
                if let Some(target) = target {
                    set_metadata_length(&mut sb, target)?;
                }
                segmented::provision_header(&mut sb)?;
                if let Some(requested) = arena_size {
                    let map = segmented::SegmentLayout::initial(&sb)?.map.length;
                    let backed = sb.metadata.length.saturating_sub(map);
                    if backed < 16 * 1024 * 1024 {
                        eprintln!(
                            "argosfs: --arena-size {requested} leaves only {backed} bytes of backed metadata on {} (allocator map {map} bytes); use a larger value",
                            sb.disk_id
                        );
                    }
                }
            }
            headers.push(sb);
        }
        let epoch = epochs::Epoch::initial(&headers)?;
        let catalog = encode_catalog(&headers)?;
        member_header::preflight_empty(&backend, &headers, false)?;
        // Fence legacy open before touching any object arena. Partial
        // initialization cannot open because the new root is absent.
        member_header::initialize_member_headers(&backend, &headers)?;
        for sb in &headers {
            epochs::initialize(&backend, sb)?;
            backend.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
            backend.flush_device(&sb.disk_id)?;
        }
        let tree = if block_tree {
            let write_layout =
                crate::storage::raw::paged_metadata::block_tree::ptr::BlockWriteLayout {
                    k: k as usize,
                    m: m as usize,
                    devices: headers.iter().map(|sb| sb.disk_id.clone()).collect(),
                    compression: crate::types::Compression::Lz4,
                    compression_level: 0,
                    digest_alg:
                        crate::storage::raw::paged_metadata::block_tree::ptr::BlockDigestAlg::Blake3,
                    key_epoch: 0,
                    key: None,
                };
            TypedMetadata::format_block_tree(
                Arc::new(backend.clone()),
                *pool.as_bytes(),
                epoch.active.clone(),
                write_layout,
            )?
        } else if ec_metadata {
            let all = headers
                .iter()
                .map(|sb| sb.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let ec = ec_metadata::EcMetadataBackend::open(Arc::new(backend.clone()), &epoch, &all)?;
            let arena = ec.arena();
            TypedMetadata::format(Arc::new(ec), *pool.as_bytes(), vec![arena])?
        } else {
            TypedMetadata::format(
                segmented::wrap(Arc::new(backend.clone()), &epoch.segments),
                *pool.as_bytes(),
                epoch.active.clone(),
            )?
        };
        let mut fs = ManagedFilesystem::initialize_leased(tree, epoch.regions.clone(), block_size)?;
        fs.set_available_members(headers.iter().map(|s| s.disk_id.clone()).collect());
        Self::finish(
            fs,
            &headers,
            headers.iter().map(|s| s.disk_id.clone()).collect(),
            epoch,
            backend,
            PoolIo::default(),
        )
    }

    pub fn open(kind: BackendKind, paths: &[PathBuf], degraded: bool) -> Result<Self> {
        Self::open_impl(kind, paths, degraded, None)
    }

    /// Install a physical-I/O decorator after member discovery and identity
    /// verification, before epoch selection, graph recovery and future I/O.
    /// Intended for fault-injection qualification of the production engine.
    #[doc(hidden)]
    pub fn open_with_backend(
        kind: BackendKind,
        paths: &[PathBuf],
        degraded: bool,
        decorate: impl FnOnce(Arc<dyn StorageBackend>) -> Arc<dyn StorageBackend> + 'static,
    ) -> Result<Self> {
        Self::open_impl(kind, paths, degraded, Some(Box::new(decorate)))
    }

    fn open_impl(
        kind: BackendKind,
        paths: &[PathBuf],
        degraded: bool,
        decorate: Option<io::Decorator>,
    ) -> Result<Self> {
        let backend = lease(kind, paths)?;
        let mut catalog = None;
        let mut ids = BTreeMap::new();
        let mut present = BTreeSet::new();
        let mut supplied = Vec::new();
        let mut uuids = BTreeSet::new();
        let devices = backend.list_devices()?;
        let device_count = devices.len();
        for device in devices {
            let (sb, _) = match member_header::read_superblock_with_backup(
                &backend,
                &device.device_id,
                device.capacity,
            ) {
                Ok(header) => header,
                Err(error) if degraded && error.is_fatal_device_error() => continue,
                Err(error) => return Err(error),
            };
            if !valid_flags(sb.required_feature_flags) || sb.allocator.length < CATALOG_BYTES as u64
            {
                return Err(bad("not a managed metadata member"));
            }
            let mut bytes = vec![0; CATALOG_BYTES];
            match backend.read_at(&device.device_id, sb.allocator.offset, &mut bytes) {
                Ok(()) => {}
                Err(error) if degraded && error.is_fatal_device_error() => continue,
                Err(error) => return Err(error),
            }
            let headers = decode_catalog(&bytes)?;
            if sb.pool_uuid != headers[0].pool_uuid
                || !uuids.insert(sb.device_uuid)
                || sb.disk_id != format!("disk-{:04}", sb.disk_index)
            {
                return Err(bad("invalid managed member identity"));
            }
            if catalog.as_ref().is_some_and(|old| old != &headers) {
                return Err(bad("divergent managed catalogs"));
            }
            catalog = Some(headers);
            if !present.insert(sb.disk_id.clone()) {
                return Err(bad("duplicate managed member"));
            }
            ids.insert(device.device_id, sb.disk_id.clone());
            supplied.push(sb);
        }
        let headers = catalog.ok_or_else(|| bad("missing managed catalog"))?;
        let pool = headers[0].pool_uuid;
        // Relabel only verified members, using their already leased file
        // descriptions. Never infer the identity of an unreadable member
        // from the caller's path order.
        let backend = if ids.len() != device_count {
            backend.subset_claimed(&ids.keys().cloned().collect())?
        } else {
            backend
        };
        let union = backend.relabel(ids)?;
        let io = PoolIo::new(&union, decorate);
        let union_io = io.select(&union);
        let epochs::Selection {
            epoch,
            votes,
            needs_audit,
            verify_prior,
            damaged,
        } = epochs::select(&*union_io, &headers, &supplied)?;
        if let Some(prior) = verify_prior {
            let ids = supplied
                .iter()
                .filter(|s| prior.members.contains(s))
                .map(|s| s.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let prior_backend = union.subset_claimed(&ids)?;
            let old = if block_tree_enabled(&headers) {
                let devices: Vec<String> = ids.iter().cloned().collect();
                let k = (prior.k as usize).min(devices.len()).max(1);
                let m = devices.len().saturating_sub(k);
                let layout =
                    crate::storage::raw::paged_metadata::block_tree::ptr::BlockWriteLayout {
                        k,
                        m,
                        devices,
                        compression: crate::types::Compression::Lz4,
                        compression_level: 0,
                        digest_alg:
                            crate::storage::raw::paged_metadata::block_tree::ptr::BlockDigestAlg::Blake3,
                        key_epoch: 0,
                        key: None,
                    };
                TypedMetadata::open_block_tree(
                    io.select(&prior_backend),
                    *pool.as_bytes(),
                    prior.active,
                    prior.number,
                    layout,
                )?
            } else if ec_metadata_enabled(&headers) {
                let ec =
                    ec_metadata::EcMetadataBackend::open(io.select(&prior_backend), &prior, &ids)?;
                let arena = ec.arena();
                TypedMetadata::open(Arc::new(ec), *pool.as_bytes(), vec![arena])?
            } else {
                TypedMetadata::open(
                    segmented::wrap(io.select(&prior_backend), &prior.segments),
                    *pool.as_bytes(),
                    prior.active,
                )?
            };
            if Some((old.txid(), old.root_hash())) != epoch.source {
                return Err(bad(
                    "staged topology predecessor advanced; refusing publication",
                ));
            }
        }
        let current = supplied
            .iter()
            .filter(|s| epoch.members.contains(s))
            .cloned()
            .collect::<Vec<_>>();
        let present = current
            .iter()
            .map(|s| s.disk_id.clone())
            .collect::<BTreeSet<_>>();
        if present.len() <= epoch.members.len() / 2
            || !degraded && present.len() != epoch.members.len()
        {
            return Err(bad("insufficient current managed members"));
        }
        let backend = union.subset_claimed(&present)?;
        segmented::validate_physical_capacity(&epoch, &backend)?;
        let ec = ec_metadata_enabled(&headers);
        let bt = block_tree_enabled(&headers);
        let tree = if bt {
            let devices: Vec<String> = present.iter().cloned().collect();
            let k = (epoch.k as usize).min(devices.len()).max(1);
            let m = devices.len().saturating_sub(k);
            let layout = crate::storage::raw::paged_metadata::block_tree::ptr::BlockWriteLayout {
                k,
                m,
                devices,
                compression: crate::types::Compression::Lz4,
                compression_level: 0,
                digest_alg:
                    crate::storage::raw::paged_metadata::block_tree::ptr::BlockDigestAlg::Blake3,
                key_epoch: 0,
                key: None,
            };
            TypedMetadata::open_block_tree(
                io.select(&backend),
                *pool.as_bytes(),
                epoch.active.clone(),
                epoch.number,
                layout,
            )?
        } else if ec {
            let ec_backend =
                ec_metadata::EcMetadataBackend::open(io.select(&backend), &epoch, &present)?;
            let arena = ec_backend.arena();
            TypedMetadata::open(Arc::new(ec_backend), *pool.as_bytes(), vec![arena])?
        } else {
            TypedMetadata::open(
                segmented::wrap(io.select(&backend), &epoch.segments),
                *pool.as_bytes(),
                epoch.active.clone(),
            )?
        };
        let mut fs = ManagedFilesystem::open_leased(tree, present.len() != epoch.members.len())?;
        fs.set_available_members(present.iter().cloned().collect());
        let pending_reclaim = fs.valid_pending_segment_reclaim(epoch.number, &epoch.regions)?;
        if fs.data_regions() != epoch.regions
            && !pending_reclaim
            && !fs.valid_pending_segment_reservation(&epoch.regions)?
        {
            return Err(bad(
                "managed data geometry differs from authenticated epoch",
            ));
        }
        if needs_audit {
            if !ec {
                for (disk, result) in fs.repair_metadata_members()? {
                    result.map_err(|err| {
                        ArgosError::CorruptedMetadata(format!("metadata recovery on {disk}: {err}"))
                    })?;
                }
            }
            fs.audit()?;
        }
        let union_io = io.select(&union);
        epochs::repair_damaged(&*union_io, &headers, &epoch, &damaged)?;
        if present.len() == epoch.members.len() {
            epochs::reconcile(&*union_io, &headers, &epoch, &votes)?;
        }
        epochs::certify(&*union_io, &headers, &epoch, &current)?;
        io.select(&backend);
        if pending_reclaim && present.len() == epoch.members.len() {
            fs.complete_segment_reclaim(epoch.number, &epoch.regions)?;
        }
        Self::finish(
            fs,
            &headers,
            present.into_iter().collect(),
            epoch,
            backend,
            io,
        )
    }
    /// Device identity and path under the held pool lease.
    pub fn member_devices(&self) -> Result<Vec<crate::backend::BackendDeviceInfo>> {
        self.backend.list_devices()
    }

    /// A staged host image may have been created but not initialized when a
    /// process died. Discover it only once its immutable catalog is readable.
    /// Active images are never filtered by this heuristic; the epoch remains
    /// the authority for required membership.
    pub fn initialized_host_candidate(path: &std::path::Path) -> bool {
        use std::os::unix::fs::FileExt;
        let result = (|| -> Result<()> {
            let (sb, _) =
                super::member_scan::inspect_device(BackendKind::LoopBlock, path.to_owned())?;
            if !valid_flags(sb.required_feature_flags) || sb.allocator.length < CATALOG_BYTES as u64
            {
                return Err(bad("not a managed host candidate"));
            }
            let file = std::fs::File::open(path)?;
            let mut bytes = vec![0; CATALOG_BYTES];
            file.read_exact_at(&mut bytes, sb.allocator.offset)?;
            let catalog = decode_catalog(&bytes)?;
            if catalog[0].pool_uuid != sb.pool_uuid {
                return Err(bad("staged host catalog identity mismatch"));
            }
            Ok(())
        })();
        result.is_ok()
    }

    pub fn backend_kind(&self) -> BackendKind {
        self.backend.backend_kind()
    }
    fn observation(&self, disk: &str) -> Result<MemberObservation> {
        let sb = self
            .epoch
            .members
            .iter()
            .find(|sb| sb.disk_id == disk)
            .ok_or_else(|| bad("unknown managed member"))?;
        Ok(self
            .fs
            .member_observations()?
            .remove(disk)
            .filter(|r| r.device_uuid == sb.device_uuid)
            .unwrap_or_else(|| MemberObservation {
                device_uuid: sb.device_uuid,
                status: Default::default(),
                probe: Default::default(),
                health: Default::default(),
                tier: None,
                weight: None,
            }))
    }

    fn observed_disk(
        &self,
        disk: &str,
        observation: &MemberObservation,
    ) -> Result<crate::types::Disk> {
        use crate::types::{CapacitySource, Disk, DiskStatus};
        let device = self
            .member_devices()?
            .into_iter()
            .find(|d| d.device_id == disk);
        let usage = self
            .fs
            .capacity_usage()?
            .into_iter()
            .find(|u| u.disk_id == disk)
            .ok_or_else(|| bad("missing member capacity"))?;
        let probe = &observation.probe;
        let status = device.as_ref().map_or(DiskStatus::Offline, |d| {
            if d.status == DiskStatus::Online {
                observation.status
            } else {
                d.status
            }
        });
        Ok(Disk {
            id: disk.to_owned(),
            path: device.map_or_else(PathBuf::new, |d| d.path),
            tier: observation.tier.unwrap_or_default(),
            weight: observation.weight.unwrap_or(1.0),
            status,
            manually_offline: false,
            offline_since: None,
            capacity_bytes: usage.capacity,
            capacity_source: CapacitySource::AutoProbe,
            used_bytes: usage.capacity.saturating_sub(usage.free),
            health: observation.health.clone(),
            class: probe.class,
            backing_device: probe.backing_device.clone(),
            backing_fs_id: probe.backing_fs_id.clone(),
            failure_domain: String::new(),
            sysfs_block: probe.sysfs_block.clone(),
            rotational: probe.rotational,
            numa_node: probe.numa_node,
            read_latency_ewma_ms: probe.measured_read_latency_ms,
            write_latency_ewma_ms: probe.measured_write_latency_ms,
            observed_read_mib_s: probe.measured_read_mib_s,
            observed_write_mib_s: probe.measured_write_mib_s,
            io_samples: 0,
            last_probe: probe.clone(),
            created_at: 0.0,
        })
    }

    pub fn member_health(&self) -> Result<Vec<crate::types::HealthDiskReport>> {
        self.layout
            .devices
            .iter()
            .map(|id| {
                let disk = self.observed_disk(id, &self.observation(id)?)?;
                Ok(crate::health::risk_report(&disk, &disk.path))
            })
            .collect()
    }

    pub(crate) fn smart_targets(&self) -> Result<Vec<SmartTarget>> {
        let devices = self.member_devices()?;
        Ok(self
            .epoch
            .members
            .iter()
            .filter_map(|sb| {
                let dev = devices.iter().find(|dev| {
                    dev.device_id == sb.disk_id && dev.status == crate::types::DiskStatus::Online
                })?;
                Some(SmartTarget {
                    disk_id: sb.disk_id.clone(),
                    device_uuid: sb.device_uuid,
                    path: dev.path.clone(),
                })
            })
            .collect())
    }

    /// Merge external probe results into the current observation, preserving
    /// concurrent policy changes and rejecting a replaced member's sample.
    /// One transaction per batch, not one sync per disk.
    pub(crate) fn publish_smart_samples(&mut self, samples: Vec<SmartSample>) -> Result<()> {
        let current = self.smart_targets()?;
        let mut updates = BTreeMap::new();
        for sample in samples {
            let target = sample.target;
            if !current.iter().any(|t| {
                t.disk_id == target.disk_id
                    && t.device_uuid == target.device_uuid
                    && t.path == target.path
            }) {
                continue;
            }
            let mut observation = self.observation(&target.disk_id)?;
            let mut probe = sample.probe;
            if probe.backing_device.is_none() {
                continue;
            }
            // Passive discovery must not erase earlier benchmark results.
            if observation.probe.backing_device == probe.backing_device {
                probe.measured_read_mib_s = observation.probe.measured_read_mib_s;
                probe.measured_write_mib_s = observation.probe.measured_write_mib_s;
                probe.measured_read_latency_ms = observation.probe.measured_read_latency_ms;
                probe.measured_write_latency_ms = observation.probe.measured_write_latency_ms;
                if probe.measured_read_mib_s != 0.0 || probe.measured_write_mib_s != 0.0 {
                    probe.recommended_weight = observation.probe.recommended_weight;
                    probe.recommended_tier = observation.probe.recommended_tier;
                }
                // Live free-space counters are separate from device discovery.
                probe.available_bytes = observation.probe.available_bytes;
            }
            let changed = observation.probe != probe;
            observation.probe = probe;
            let refreshed = if let Some(json) = sample
                .json
                .filter(|_| sample.collected_at > observation.health.last_smart_refresh_at)
            {
                let value: serde_json::Value = serde_json::from_slice(&json)?;
                let health = crate::health::parse_smart_health(
                    &observation.health,
                    &value,
                    sample.collected_at,
                );
                if !health.smart_fields_observed.is_empty()
                    || value
                        .pointer("/smart_status/passed")
                        .and_then(serde_json::Value::as_bool)
                        .is_some()
                {
                    observation.health = health;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if changed || refreshed {
                updates.insert(target.disk_id, observation);
            }
        }
        if !updates.is_empty() {
            self.ensure_metadata_headroom(512)?;
            self.fs.set_member_observations(updates)?;
        }
        Ok(())
    }

    pub fn refresh_member_probe(&mut self, disk: &str) -> Result<crate::types::DiskProbe> {
        let device = self
            .member_devices()?
            .into_iter()
            .find(|d| d.device_id == disk)
            .ok_or_else(|| bad("member is not present"))?;
        let mut observation = self.observation(disk)?;
        observation.probe = crate::health::probe_disk_path(&device.path, 0);
        self.ensure_metadata_headroom(512)?;
        let probe = observation.probe.clone();
        self.fs.set_member_observation(disk, observation)?;
        Ok(probe)
    }

    pub fn refresh_member_smart(&mut self, disk: &str) -> Result<crate::types::HealthCounters> {
        let device = self
            .member_devices()?
            .into_iter()
            .find(|d| d.device_id == disk)
            .ok_or_else(|| bad("member is not present"))?;
        let mut observation = self.observation(disk)?;
        observation.probe = crate::health::probe_disk_path(&device.path, 0);
        let observed = self.observed_disk(disk, &observation)?;
        observation.health = crate::health::refresh_smart(&observed)?;
        self.ensure_metadata_headroom(512)?;
        let health = observation.health.clone();
        self.fs.set_member_observation(disk, observation)?;
        Ok(health)
    }

    pub fn set_member_health(
        &mut self,
        disk: &str,
        update: impl FnOnce(&mut crate::types::HealthCounters),
    ) -> Result<()> {
        let mut observation = self.observation(disk)?;
        let before = observation.health.clone();
        let health = &mut observation.health;
        update(health);
        let now = crate::util::now_f64();
        for (old, new, delta, at) in [
            (
                before.reallocated_sectors,
                health.reallocated_sectors,
                &mut health.recent_reallocated_delta,
                &mut health.recent_reallocated_delta_at,
            ),
            (
                before.crc_errors,
                health.crc_errors,
                &mut health.recent_crc_delta,
                &mut health.recent_crc_delta_at,
            ),
            (
                before.io_errors,
                health.io_errors,
                &mut health.recent_io_error_delta,
                &mut health.recent_io_error_delta_at,
            ),
        ] {
            if old != new {
                *delta = new.saturating_sub(old);
                *at = if *delta > 0 { now } else { 0.0 };
            }
        }
        self.ensure_metadata_headroom(512)?;
        self.fs.set_member_observation(disk, observation)
    }

    /// Configure physical member placement without modifying the voting
    /// set. Tier-specific encodings preserve the configured parity count.
    pub fn set_member_placement(
        &mut self,
        disk: &str,
        tier: Option<StorageTier>,
        weight: Option<f64>,
    ) -> Result<()> {
        if weight.is_some_and(|w| !w.is_finite() || w <= 0.0) {
            return Err(bad("member placement weight must be finite and positive"));
        }
        let mut record = self.observation(disk)?;
        if let Some(tier) = tier {
            record.tier = Some(tier);
        }
        if let Some(weight) = weight {
            record.weight = Some(weight);
        }
        self.ensure_metadata_headroom(512)?;
        self.fs.set_member_observation(disk, record)
    }

    /// Administrative risk annotations never silently alter the voting set.
    /// Offline/failed/removed require explicit topology or replacement.
    pub fn mark_member_risk(&mut self, disk: &str, status: crate::types::DiskStatus) -> Result<()> {
        use crate::types::DiskStatus;
        if !matches!(
            status,
            DiskStatus::Online | DiskStatus::Degraded | DiskStatus::Draining
        ) {
            return Err(bad(
                "use certified evacuation, removal or replacement for unavailable members",
            ));
        }
        let mut observation = self.observation(disk)?;
        observation.status = status;
        self.ensure_metadata_headroom(512)?;
        self.fs.set_member_observation(disk, observation)
    }

    /// Use actual member availability and authenticated physical-incarnation
    /// observations. Never infer health from capacity or path names alone.
    pub fn member_at_risk(&self, disk: &str, threshold: f64) -> Result<bool> {
        if !self.available.iter().any(|id| id == disk) {
            return Ok(false);
        }
        let observation = self.observation(disk)?;
        let observed = self.observed_disk(disk, &observation)?;
        let report = crate::health::risk_report(&observed, &observed.path);
        Ok(report.status != crate::types::DiskStatus::Online
            || report.predicted_failure
            || report.risk_score >= threshold)
    }
    pub fn evacuation_layout(&self, disk: &str) -> Result<ObjectLayout> {
        let mut layout = self.layout.clone();
        if !layout.devices.iter().any(|id| id == disk) {
            return Err(bad("unknown member"));
        }
        layout.devices.retain(|id| id != disk);
        if layout.devices.is_empty() {
            return Err(bad("cannot remove the last member"));
        }
        if layout.data_shards > 1 {
            layout.data_shards -= 1;
        } else {
            layout.parity_shards -= 1;
        }
        Ok(layout)
    }
    pub fn label(&self) -> &str {
        &self.headers[0].label
    }
    pub fn uses_ec_metadata(&self) -> bool {
        ec_metadata_enabled(&self.headers)
    }
    pub fn uses_block_tree(&self) -> bool {
        block_tree_enabled(&self.headers)
    }

    fn finish(
        fs: ManagedFilesystem,
        headers: &[RawSuperblock],
        available: Vec<String>,
        epoch: epochs::Epoch,
        backend: FileBlockBackend,
        io: PoolIo,
    ) -> Result<Self> {
        backend.harden_host_members()?;
        let first = &headers[0];
        if fs.block_size() != first.chunk_size
            || epoch
                .members
                .iter()
                .any(|sb| sb.chunk_size != fs.block_size())
        {
            return Err(bad("namespace block size disagrees with member geometry"));
        }
        let (compression, compression_level) = fs.compression_policy()?;
        Ok(Self {
            fs,
            pool_uuid: first.pool_uuid,
            layout: ObjectLayout {
                data_shards: epoch.k as usize,
                parity_shards: epoch.m as usize,
                devices: epoch.members.iter().map(|s| s.disk_id.clone()).collect(),
                compression,
                compression_level,
                tier: StorageTier::Warm,
            },
            available,
            headers: headers.to_vec(),
            epoch,
            backend,
            io,
        })
    }
}
