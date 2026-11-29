//! Opt-in managed V3 pool envelope. This is separate from the materialized
//! V3 adapter and cannot be opened by the old volume API. All geometry is
//! replicated in an immutable catalog, read under exclusive local leases.
use super::{
    format::*,
    paged_metadata::{
        objects::{DataRegion, ManagedFilesystem, ObjectLayout},
        Arena, TypedMetadata,
    },
    store,
};
use crate::{
    backend::{FileBlockBackend, StorageBackend},
    error::{ArgosError, Result},
    types::{BackendKind, Compression, StorageTier},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use uuid::Uuid;

mod epochs;
mod migrate;
mod replacement;
mod segmented;
mod topology;
pub use migrate::MigrationReport;

const MAGIC: &[u8; 8] = b"ARGMGT01";
const LIMIT: usize = 32;
const CATALOG_BYTES: usize = 4096 * (LIMIT + 1);

fn valid_flags(flags: u64) -> bool {
    flags == epochs::FLAGS || flags == epochs::FLAGS | segmented::FLAG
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
    let digest = Sha256::digest(&out[..CATALOG_BYTES - 32]);
    out[CATALOG_BYTES - 32..].copy_from_slice(&digest);
    Ok(out)
}

fn decode_catalog(bytes: &[u8]) -> Result<Vec<RawSuperblock>> {
    if bytes.len() != CATALOG_BYTES
        || &bytes[..8] != MAGIC
        || bytes[12..16] != [0; 4]
        || Sha256::digest(&bytes[..CATALOG_BYTES - 32])[..] != bytes[CATALOG_BYTES - 32..]
    {
        return Err(bad("invalid managed V3 catalog"));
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
        .chunks_exact(SUPERBLOCK_SIZE)
        .map(RawSuperblock::decode)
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
        || first.chunk_size != 65536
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
            return Err(bad("inconsistent managed V3 catalog"));
        }
    }
    Ok(())
}

fn lease(kind: BackendKind, paths: &[PathBuf]) -> Result<FileBlockBackend> {
    if paths.is_empty() || paths.len() > LIMIT * 2 {
        return Err(bad("managed V3 requires 1..64 discovery paths"));
    }
    let ids = paths
        .iter()
        .enumerate()
        .map(|(i, path)| (format!("disk-{i:04}"), path.clone()))
        .collect();
    match kind {
        BackendKind::LoopBlock => FileBlockBackend::open_loop_exclusive(ids),
        BackendKind::RawBlock => FileBlockBackend::open_raw_exclusive(ids),
        _ => Err(bad("managed V3 requires block or loop devices")),
    }
}
fn geometry(headers: &[RawSuperblock]) -> (Vec<Arena>, Vec<DataRegion>) {
    let arenas = headers
        .iter()
        .map(|sb| Arena {
            disk_id: sb.disk_id.clone(),
            offset: sb.metadata.offset,
            length: sb.metadata.length,
        })
        .collect();
    let regions = headers
        .iter()
        .map(|sb| DataRegion {
            disk_id: sb.disk_id.clone(),
            start: sb.data.offset,
            end: sb.data.offset + sb.data.length,
            block_size: 4096,
        })
        .collect();
    (arenas, regions)
}

pub struct ManagedPool {
    pub fs: ManagedFilesystem,
    pub pool_uuid: Uuid,
    pub layout: ObjectLayout,
    pub available: Vec<String>,
    headers: Vec<RawSuperblock>,
    epoch: epochs::Epoch,
    backend: FileBlockBackend,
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
        Self::format_mode(kind, paths, k, m, label, false)
    }
    pub fn format_segmented(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
    ) -> Result<Self> {
        Self::format_mode(kind, paths, k, m, label, true)
    }
    fn format_mode(
        kind: BackendKind,
        paths: &[PathBuf],
        k: u32,
        m: u32,
        label: &str,
        segmented: bool,
    ) -> Result<Self> {
        if k == 0 || k.checked_add(m).map(|n| n as usize) != Some(paths.len()) {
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
                65536,
                d.capacity,
                label.into(),
            )?;
            sb.required_feature_flags = epochs::FLAGS | if segmented { segmented::FLAG } else { 0 };
            headers.push(sb);
        }
        let epoch = epochs::Epoch::initial(&headers)?;
        let catalog = encode_catalog(&headers)?;
        store::preflight_devices_empty(&backend, &headers, false)?;
        // Fence legacy open before touching any object arena. Partial
        // initialization cannot open because the new root is absent.
        store::initialize_member_headers(&backend, &headers)?;
        for sb in &headers {
            epochs::initialize(&backend, sb)?;
            backend.write_at(&sb.disk_id, sb.allocator.offset, &catalog)?;
            backend.flush_device(&sb.disk_id)?;
        }
        let tree = TypedMetadata::format(
            segmented::wrap(Arc::new(backend.clone()), &epoch.segments),
            *pool.as_bytes(),
            epoch.active.clone(),
        )?;
        let fs = ManagedFilesystem::initialize_leased(tree, epoch.regions.clone())?;
        Ok(Self::finish(
            fs,
            &headers,
            headers.iter().map(|s| s.disk_id.clone()).collect(),
            epoch,
            backend,
        ))
    }

    pub fn open(kind: BackendKind, paths: &[PathBuf], degraded: bool) -> Result<Self> {
        let backend = lease(kind, paths)?;
        let mut catalog = None;
        let mut ids = BTreeMap::new();
        let mut present = BTreeSet::new();
        let mut supplied = Vec::new();
        let mut uuids = BTreeSet::new();
        for device in backend.list_devices()? {
            let (sb, _) =
                store::read_managed_superblock(&backend, &device.device_id, device.capacity)?;
            if !valid_flags(sb.required_feature_flags) || sb.allocator.length < CATALOG_BYTES as u64
            {
                return Err(bad("not a managed V3 member"));
            }
            let mut bytes = vec![0; CATALOG_BYTES];
            backend.read_at(&device.device_id, sb.allocator.offset, &mut bytes)?;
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
        let union = backend.relabel(ids)?;
        let epochs::Selection {
            epoch,
            votes,
            needs_audit,
            verify_prior,
            damaged,
        } = epochs::select(&union, &headers, &supplied)?;
        if let Some(prior) = verify_prior {
            let ids = supplied
                .iter()
                .filter(|s| prior.members.contains(s))
                .map(|s| s.disk_id.clone())
                .collect::<BTreeSet<_>>();
            let old = TypedMetadata::open(
                segmented::wrap(Arc::new(union.subset_claimed(&ids)?), &prior.segments),
                *pool.as_bytes(),
                prior.active,
            )?;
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
        let tree = TypedMetadata::open(
            segmented::wrap(Arc::new(backend.clone()), &epoch.segments),
            *pool.as_bytes(),
            epoch.active.clone(),
        )?;
        let fs = ManagedFilesystem::open_leased(tree, present.len() != epoch.members.len())?;
        if fs.data_regions() != epoch.regions
            && (epoch.segments.is_empty()
                || !fs.valid_pending_segment_reservation(&epoch.regions)?)
        {
            return Err(bad(
                "managed data geometry differs from authenticated epoch",
            ));
        }
        if needs_audit {
            fs.audit()?;
        }
        epochs::repair_damaged(&union, &headers, &epoch, &damaged)?;
        if present.len() == epoch.members.len() {
            epochs::reconcile(&union, &headers, &epoch, &votes)?;
        }
        epochs::certify(&union, &headers, &epoch, &current)?;
        Ok(Self::finish(
            fs,
            &headers,
            present.into_iter().collect(),
            epoch,
            backend,
        ))
    }
    fn finish(
        fs: ManagedFilesystem,
        headers: &[RawSuperblock],
        available: Vec<String>,
        epoch: epochs::Epoch,
        backend: FileBlockBackend,
    ) -> Self {
        let first = &headers[0];
        Self {
            fs,
            pool_uuid: first.pool_uuid,
            layout: ObjectLayout {
                data_shards: epoch.k as usize,
                parity_shards: epoch.m as usize,
                devices: epoch.members.iter().map(|s| s.disk_id.clone()).collect(),
                compression: Compression::Lz4,
                compression_level: 3,
                tier: StorageTier::Warm,
            },
            available,
            headers: headers.to_vec(),
            epoch,
            backend,
        }
    }
}
