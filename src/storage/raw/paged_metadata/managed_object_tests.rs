use super::super::objects::{BlockKey, DataRegion, ManagedObjectGraph, ObjectGraph};
use super::*;
use crate::types::{Compression, FileBlock, Shard, ShardLocation, StorageTier};

const ARENA_LEN: u64 = crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE;
const BLOCK: u64 = 4096;

pub(super) fn fixture_managed(
    count: usize,
    blocks: u64,
) -> (
    tempfile::TempDir,
    Arc<dyn StorageBackend>,
    Vec<Arena>,
    Vec<DataRegion>,
) {
    let dir = tempfile::tempdir().unwrap();
    let paths = (0..count)
        .map(|i| dir.path().join(format!("{i}.img")))
        .collect::<Vec<_>>();
    // Shared block allocation stores both data and metadata in the DataRegion,
    // so ensure each test image has enough room for the metadata tree too.
    let region_blocks = blocks.max(1024);
    for path in &paths {
        File::create(path)
            .unwrap()
            .set_len(ARENA_LEN + region_blocks * BLOCK)
            .unwrap();
    }
    let backend = Arc::new(FileBlockBackend::open_loop(&paths, true).unwrap());
    let arenas = (0..count)
        .map(|i| Arena {
            disk_id: format!("disk-{i:04}"),
            offset: 0,
            length: ARENA_LEN,
        })
        .collect::<Vec<_>>();
    let regions = arenas
        .iter()
        .map(|a| DataRegion {
            disk_id: a.disk_id.clone(),
            start: ARENA_LEN,
            end: ARENA_LEN + region_blocks * BLOCK,
            block_size: BLOCK,
            additional: Vec::new(),
        })
        .collect();
    (dir, backend, arenas, regions)
}

// Fault injection must change the stored byte, including random ciphertext.
fn flip_stored_bit(backend: &dyn StorageBackend, disk_id: &DeviceId, offset: u64) {
    let mut byte = [0u8; 1];
    backend.read_at(disk_id, offset, &mut byte).unwrap();
    byte[0] ^= 1;
    backend.write_at(disk_id, offset, &byte).unwrap();
}

pub(super) fn key(index: u64) -> BlockKey {
    BlockKey {
        inode: 1,
        offset: index * BLOCK,
    }
}

pub(super) fn template(data: &[u8], disk: &str) -> FileBlock {
    let digest = crate::util::digest_hex(data);
    FileBlock {
        layout_id: "single".into(),
        stripe_id: "managed".into(),
        raw_offset: 0,
        raw_size: data.len(),
        raw_sha256: digest.clone(),
        codec: Compression::None,
        encrypted: false,
        nonce_hex: String::new(),
        compressed_size: data.len(),
        shard_size: data.len(),
        shards: vec![Shard {
            slot: 0,
            disk_id: disk.into(),
            location: None,
            relpath: Default::default(),
            sha256: digest,
            checksum_block_size: 0,
            subblock_sha256: Vec::new(),
            size: data.len(),
        }],
        storage_class: StorageTier::Warm,
    }
}

pub(super) fn decode(_: &FileBlock, shards: &[Vec<u8>]) -> Result<Vec<u8>> {
    Ok(shards[0].clone())
}

pub(super) fn put(
    graph: &mut ManagedObjectGraph,
    view: &str,
    index: u64,
    data: &[u8],
    disk: &str,
) -> Result<u64> {
    graph.write_new(
        view,
        key(index),
        template(data, disk),
        &[data.to_vec()],
        decode,
    )
}
pub(super) fn read(graph: &ManagedObjectGraph, view: &str, index: u64) -> Vec<u8> {
    graph
        .read_verified(view, key(index), decode)
        .unwrap()
        .unwrap()
}
fn extent(graph: &ManagedObjectGraph, view: &str, index: u64) -> crate::types::PhysicalExtent {
    let object = graph.resolve(view, key(index)).unwrap().unwrap();
    let Some(ShardLocation::RawExtent(extent)) =
        object.placement.encoding.shards[0].location.clone()
    else {
        panic!("missing extent");
    };
    extent
}
pub(super) fn settle(graph: &mut ManagedObjectGraph) {
    for _ in 0..128 {
        graph.rotate().unwrap();
        graph.collect_nodes(32).unwrap();
        graph.collect_placements(32).unwrap();
        let audit = graph.audit().unwrap();
        if audit.retired_edges == 0 && audit.retired_placements == 0 {
            return;
        }
    }
    panic!("managed garbage collection did not converge");
}

#[test]
fn managed_objects_snapshot_clone_relocation_and_reuse_real_data() {
    let (_dir, backend, arenas, regions) = fixture_managed(2, 4);
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let full = graph.audit().unwrap().free_bytes;
    assert!(full > 0 && full <= 2 * 1024 * u128::from(BLOCK));
    let first = vec![17; BLOCK as usize];
    let second = vec![31; BLOCK as usize];
    let id = put(&mut graph, "live", 0, &first, "disk-0000").unwrap();
    let original = extent(&graph, "live", 0);
    assert_eq!(original.offset, ARENA_LEN);
    graph.fork_view("live", "snapshot", false).unwrap();
    graph.fork_view("snapshot", "clone", true).unwrap();
    let historical = graph.view_digest("snapshot").unwrap();
    put(&mut graph, "clone", 0, &second, "disk-0000").unwrap();
    assert_eq!(read(&graph, "snapshot", 0), first);
    assert_eq!(read(&graph, "clone", 0), second);
    graph
        .relocate(
            id,
            1,
            template(&first, "disk-0001"),
            std::slice::from_ref(&first),
            decode,
        )
        .unwrap();
    assert_eq!(graph.view_digest("snapshot").unwrap(), historical);
    assert_eq!(extent(&graph, "snapshot", 0).disk_id, "disk-0001");
    // Old location not freed until one further certified generation.
    let _ = graph.collect_placements(1).unwrap();
    assert_eq!(
        graph.audit().unwrap().owned_extents,
        3,
        "old placement must still be pinned until next generation"
    );
    graph.rotate().unwrap();
    assert!(graph.collect_placements(1).unwrap() >= 1);
    assert_eq!(graph.audit().unwrap().owned_extents, 2);
    let reused_id = put(&mut graph, "live", 1, &second, "disk-0000").unwrap();
    assert_ne!(id, reused_id);
    let reused = extent(&graph, "live", 1);
    assert_ne!(reused.generation, original.generation);
    assert_eq!(read(&graph, "snapshot", 0), first);
    drop(graph);
    // The old uncontrolled allocator API is forbidden on a managed graph.
    assert!(ObjectGraph::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap()).is_err());
    let mut graph = ManagedObjectGraph::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(read(&graph, "snapshot", 0), first);
    assert_eq!(read(&graph, "clone", 0), second);
    graph.delete_view("snapshot").unwrap();
    graph.delete_view("clone").unwrap();
    graph.unmap("live", key(0)).unwrap();
    graph.unmap("live", key(1)).unwrap();
    settle(&mut graph);
    let audit = graph.audit().unwrap();
    assert_eq!(audit.objects, 0);
    assert_eq!(audit.owned_extents, 0);
    assert!(audit.free_bytes > full - 256 * 1024);
    assert!(audit.free_extents >= 2);
}

#[test]
fn an_unreadable_root_ring_is_repaired_instead_of_shrinking_the_member_set() {
    let (_dir, backend, arenas, _regions) = fixture_managed(3, 4);
    let faults = Arc::new(FaultBackend::new(backend));
    drop(format_tree(faults.clone(), POOL, arenas.clone()).unwrap());

    // A transient EIO while one configured member's root ring is read must
    // not silently drop that member from the writable set. Keep it present so
    // the all-member barrier can rewrite its root/certificate.
    faults.set_errno_offline("disk-0002", true);
    let mut tree = open_tree(faults.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.block_tree().present_members(), 3);
    assert_eq!(tree.replica_health().certified, 2);

    faults.set_errno_offline("disk-0002", false);
    tree.confirm_all(3).unwrap();
    assert_eq!(tree.replica_health().certified, 3);
    drop(tree);

    let reopened = open_tree(faults, POOL, arenas).unwrap();
    assert_eq!(reopened.block_tree().present_members(), 3);
    assert_eq!(reopened.replica_health().certified, 3);
}

#[test]
fn managed_allocator_audit_distinguishes_io_failure_from_corruption() {
    let (_dir, backend, arenas, regions) = fixture_managed(3, 4);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let graph = ManagedObjectGraph::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let expected = graph.audit().unwrap();
    // With 2+1 erasure-coded metadata, losing a single member still reads via
    // parity; losing two members (with cache cleared) produces an I/O /
    // missing-device error rather than reporting corruption.
    faults.set_errno_offline("disk-0001", true);
    faults.set_errno_offline("disk-0002", true);
    assert!(open_tree(faults.clone(), POOL, arenas.clone()).is_err());
    faults.set_errno_offline("disk-0001", false);
    faults.set_errno_offline("disk-0002", false);
    assert_eq!(graph.audit().unwrap(), expected);

    faults.offline.lock().insert("disk-0001".into());
    faults.offline.lock().insert("disk-0002".into());
    assert!(open_tree(faults.clone(), POOL, arenas.clone()).is_err());
    faults.offline.lock().clear();
    assert_eq!(graph.audit().unwrap(), expected);
}

#[test]
fn managed_objects_certificate_failure_recovery_keeps_allocator_and_payload_atomic() {
    let (_dir, backend, arenas, regions) = fixture_managed(3, 4);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let data = vec![71; BLOCK as usize];
    // FaultBackend faults certificate writes, including the pre-data
    // barrier. Set faults inside the decoder after that barrier completes.
    let failure = || {
        *faults.failures.lock() = arenas
            .iter()
            .map(|a| (a.disk_id.clone(), Phase::Certificate))
            .collect();
    };
    let result = graph.write_new(
        "live",
        key(0),
        template(&data, "disk-0000"),
        std::slice::from_ref(&data),
        |_, shards| {
            failure();
            Ok(shards[0].clone())
        },
    );
    assert!(
        matches!(result, Err(ArgosError::IndeterminateCommit(_))),
        "{result:?}"
    );
    drop(graph);
    faults.failures.lock().clear();
    let mut graph =
        ManagedObjectGraph::open(open_tree(faults.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(read(&graph, "live", 0), data);
    let allocated = extent(&graph, "live", 0);
    assert_eq!(allocated.offset, ARENA_LEN);
    assert_eq!(graph.audit().unwrap().owned_extents, 1);
    put(&mut graph, "live", 1, &data, "disk-0000").unwrap();
    assert_ne!(extent(&graph, "live", 1).offset, allocated.offset);
    graph.unmap("live", key(0)).unwrap();
    graph.rotate().unwrap();
    graph.collect_nodes(32).unwrap();
    graph.rotate().unwrap();
    graph.collect_placements(1).unwrap();
    drop(graph);
    let mut graph = ManagedObjectGraph::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    put(&mut graph, "live", 0, &data, "disk-0000").unwrap();
    assert_ne!(extent(&graph, "live", 0).generation, allocated.generation);
    graph.audit().unwrap();
}

#[test]
fn managed_objects_allocation_failures_do_not_publish_or_overwrite() {
    let (_dir, backend, arenas, regions) = fixture_managed(1, 1024);
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let usage = graph.capacity_usage().unwrap()[0].clone();
    let reserve =
        crate::storage::raw::paged_metadata::objects::block_tree_reclaim_reserve(usage.capacity);
    let fill_len = ((usage.free - reserve) / BLOCK) * BLOCK;
    let data = vec![1; fill_len as usize];
    let second = vec![2; BLOCK as usize];
    put(&mut graph, "live", 0, &data, "disk-0000").unwrap();
    let txid = graph.txid();
    assert!(matches!(
        put(&mut graph, "live", 0, &second, "disk-0000"),
        Err(ArgosError::DiskFull { .. })
    ));
    assert_eq!(graph.txid(), txid);
    assert_eq!(read(&graph, "live", 0), data);
    graph.unmap("live", key(0)).unwrap();
    // Cannot reuse a retired extent even though its live mapping disappeared.
    assert!(matches!(
        put(&mut graph, "live", 0, &second, "disk-0000"),
        Err(ArgosError::DiskFull { .. })
    ));
    settle(&mut graph);
    let txid = graph.txid();
    let small = vec![1; BLOCK as usize];
    assert!(graph
        .write_new(
            "live",
            key(0),
            template(&small, "disk-0000"),
            std::slice::from_ref(&second),
            decode
        )
        .is_err());
    assert_eq!(graph.txid(), txid);
    put(&mut graph, "live", 0, &second, "disk-0000").unwrap();
    assert_eq!(read(&graph, "live", 0), second);
    graph.audit().unwrap();
    drop(graph);
    let (_dir, backend, arenas, mut regions) = fixture_managed(1, 2);
    regions[0].start = 0;
    assert!(
        ManagedObjectGraph::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .is_err()
    );
}

#[test]
fn managed_foreground_reads_skip_healthy_parity_but_recover_damaged_data() {
    use super::super::objects::ObjectLayout;
    let (_dir, backend, arenas, regions) = fixture_managed(3, 32);
    let fault = Arc::new(FaultBackend::new(backend.clone()));
    let mut graph =
        ManagedObjectGraph::initialize(format_tree(fault.clone(), POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let data = vec![0x42; 32_769];
    graph.write_plain("live", key(0), &data, &layout).unwrap();
    let object = graph.resolve("live", key(0)).unwrap().unwrap();
    let extents = object
        .placement
        .encoding
        .shards
        .iter()
        .map(|shard| match shard.location.as_ref().unwrap() {
            ShardLocation::RawExtent(extent) => extent.clone(),
            _ => panic!("expected raw extent"),
        })
        .collect::<Vec<_>>();
    fault.reads.lock().clear();
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    assert!(!fault
        .reads
        .lock()
        .contains_key(&(extents[2].disk_id.clone(), extents[2].offset)));
    backend
        .write_at(&extents[0].disk_id, extents[0].offset, &[0xff])
        .unwrap();
    backend.flush_device(&extents[0].disk_id).unwrap();
    fault.reads.lock().clear();
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    assert!(fault
        .reads
        .lock()
        .contains_key(&(extents[2].disk_id.clone(), extents[2].offset)));
}

#[test]
fn verified_decoded_cache_serves_repeat_reads_without_card_io() {
    use super::super::objects::ObjectLayout;
    let cache_dir = tempfile::tempdir().unwrap();
    let (_dir, backend, arenas, regions) = fixture_managed(3, 32);
    let fault = Arc::new(FaultBackend::new(backend.clone()));
    let mut graph =
        ManagedObjectGraph::initialize(format_tree(fault.clone(), POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let data = vec![0x42; 32_769];
    graph.write_plain("live", key(0), &data, &layout).unwrap();
    let extents = graph
        .resolve("live", key(0))
        .unwrap()
        .unwrap()
        .placement
        .encoding
        .shards
        .iter()
        .map(|shard| match shard.location.as_ref().unwrap() {
            ShardLocation::RawExtent(extent) => extent.clone(),
            _ => panic!("expected raw extent"),
        })
        .collect::<Vec<_>>();
    // Zero RAM, so every repeat read must be served by the persistent tier.
    graph.set_block_cache(Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        0,
        1024 * 1024,
    )));
    fault.reads.lock().clear();
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    assert_eq!(
        graph.block_cache_stats().unwrap()["l2_writes"]
            .as_u64()
            .unwrap(),
        1
    );
    fault.reads.lock().clear();
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    let reads = fault.reads.lock();
    for extent in &extents {
        for page in (extent.offset..extent.offset + extent.length).step_by(4096) {
            assert!(
                !reads.contains_key(&(extent.disk_id.clone(), page)),
                "a verified cached block was read from the cards again"
            );
        }
    }
    drop(reads);
    let stats = graph.block_cache_stats().unwrap();
    assert!(stats["l2_hits"].as_u64().unwrap() >= 1);
}

#[test]
fn enabling_encryption_purges_and_detaches_the_decoded_cache() {
    let cache_dir = tempfile::tempdir().unwrap();
    let (_dir, backend, arenas, regions) = fixture_managed(1, 8);
    let mut graph =
        ManagedObjectGraph::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let data = vec![0x33; BLOCK as usize];
    let layout = super::super::objects::ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    graph.write_plain("live", key(0), &data, &layout).unwrap();
    graph.set_block_cache(Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        0,
        1024 * 1024,
    )));
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    assert!(
        graph.block_cache_stats().unwrap()["l2_writes"]
            .as_u64()
            .unwrap()
            > 0
    );
    graph.enable_encryption("cache purge test").unwrap();
    assert!(graph.block_cache_stats().is_none());
    assert_eq!(
        std::fs::read_dir(cache_dir.path()).unwrap().count(),
        0,
        "plaintext cache entries survived the encryption boundary"
    );
}

#[test]
fn degraded_foreground_read_uses_only_one_parity_shard_per_missing_data_shard() {
    use super::super::objects::ObjectLayout;
    let (_dir, backend, arenas, regions) = fixture_managed(6, 32);
    let fault = Arc::new(FaultBackend::new(backend.clone()));
    let mut graph =
        ManagedObjectGraph::initialize(format_tree(fault.clone(), POOL, arenas).unwrap(), regions)
            .unwrap();
    let devices = (0..6)
        .map(|index| format!("disk-{index:04}"))
        .collect::<Vec<_>>();
    let layout = ObjectLayout {
        data_shards: 3,
        parity_shards: 3,
        devices,
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let data = vec![0x5a; 32_769];
    graph.write_plain("live", key(0), &data, &layout).unwrap();
    let object = graph.resolve("live", key(0)).unwrap().unwrap();
    let extents = object
        .placement
        .encoding
        .shards
        .iter()
        .map(|shard| match shard.location.as_ref().unwrap() {
            ShardLocation::RawExtent(extent) => extent.clone(),
            _ => panic!("expected raw extent"),
        })
        .collect::<Vec<_>>();
    // Damage one data shard. Recovering it needs exactly one of the three
    // parity shards; reading the other two would be a 1.5x byte regression.
    backend
        .write_at(&extents[0].disk_id, extents[0].offset, &[0xff])
        .unwrap();
    backend.flush_device(&extents[0].disk_id).unwrap();
    fault.reads.lock().clear();
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    let reads = fault.reads.lock();
    let parity_reads = extents[3..]
        .iter()
        .filter(|extent| reads.contains_key(&(extent.disk_id.clone(), extent.offset)))
        .count();
    assert_eq!(
        parity_reads, 1,
        "one missing data shard needs one parity shard"
    );
}

#[test]
fn managed_native_rs_reconstructs_snapshot_only_object_and_reencodes_layout() {
    use super::super::objects::ObjectLayout;
    let (_dir, backend, arenas, regions) = fixture_managed(4, 32);
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let data = (0..19_700)
        .map(|i| (i * 131 % 251) as u8)
        .collect::<Vec<_>>();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    let id = graph.write_plain("live", key(0), &data, &layout).unwrap();
    graph.fork_view("live", "saved", false).unwrap();
    let digest = graph.view_digest("saved").unwrap();
    graph.unmap("live", key(0)).unwrap();
    graph.rotate().unwrap();
    graph.collect_nodes(16).unwrap();
    let old = graph.resolve("saved", key(0)).unwrap().unwrap();
    let Some(ShardLocation::RawExtent(damaged)) = &old.placement.encoding.shards[0].location else {
        panic!("expected raw extent");
    };
    backend
        .write_at(&damaged.disk_id, damaged.offset, &[0xff; 4096])
        .unwrap();
    backend.flush_device(&damaged.disk_id).unwrap();
    assert_eq!(graph.read_plain("saved", key(0)).unwrap().unwrap(), data);
    let reshaped = ObjectLayout {
        data_shards: 1,
        parity_shards: 2,
        devices: vec!["disk-0001".into(), "disk-0002".into(), "disk-0003".into()],
        compression: Compression::Zstd,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    graph.reencode("saved", key(0), &reshaped).unwrap();
    assert_eq!(graph.view_digest("saved").unwrap(), digest);
    let new = graph.resolve("saved", key(0)).unwrap().unwrap();
    assert_eq!(new.id, id);
    assert_eq!(new.placement.revision, 2);
    assert_eq!(new.placement.encoding.codec, Compression::Zstd);
    assert_eq!(new.placement.encoding.shards.len(), 3);
    assert_eq!(graph.read_plain("saved", key(0)).unwrap().unwrap(), data);
    assert_eq!(graph.audit().unwrap().retired_placements, 1);
    drop(graph);
    let mut graph =
        ManagedObjectGraph::open(open_tree(backend.clone(), POOL, arenas).unwrap()).unwrap();
    assert_eq!(graph.read_plain("saved", key(0)).unwrap().unwrap(), data);
    graph.rotate().unwrap();
    graph.collect_placements(1).unwrap();
    assert_eq!(graph.audit().unwrap().owned_extents, 3);
    // Now corrupt two current shards. The new 1+2 layout must still read
    // the historical object, and old disk-0000 is no longer needed.
    for shard in &new.placement.encoding.shards[..2] {
        let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
            panic!("missing extent");
        };
        backend
            .write_at(&extent.disk_id, extent.offset, &[0xfe])
            .unwrap();
        backend.flush_device(&extent.disk_id).unwrap();
    }
    assert_eq!(graph.read_plain("saved", key(0)).unwrap().unwrap(), data);
    let lz4 = ObjectLayout {
        compression: Compression::Lz4,
        ..reshaped
    };
    graph.reencode("saved", key(0), &lz4).unwrap();
    assert_eq!(graph.read_plain("saved", key(0)).unwrap().unwrap(), data);
    graph.delete_view("saved").unwrap();
    settle(&mut graph);
    let report = graph.audit().unwrap();
    assert_eq!(report.owned_extents, 0);
    assert!(report.free_extents >= 4);
    assert!(report.free_bytes > 0);
}

#[test]
fn managed_retirement_waits_for_repaired_members_actual_alternate_root() {
    let (_dir, backend, arenas, regions) = fixture_managed(3, 8);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let data = vec![5; BLOCK as usize];
    let id = put(&mut graph, "live", 0, &data, "disk-0000").unwrap();
    let old = extent(&graph, "live", 0);
    // Advance slot 1 on all 3 members to txid 3 before failing slot 0 (txid 4)
    // on disk-0002, then rotate twice (txid 5, 6) so repair writes txid 6 to
    // slot 0 while disk-0002's slot 1 still retains txid 3 (< retired_at 4).
    graph.rotate().unwrap();
    graph
        .relocate(
            id,
            1,
            template(&data, "disk-0001"),
            std::slice::from_ref(&data),
            |_, shards| {
                faults
                    .failures
                    .lock()
                    .insert("disk-0002".into(), Phase::Root);
                Ok(shards[0].clone())
            },
        )
        .unwrap();
    graph.rotate().unwrap();
    graph.rotate().unwrap();
    drop(graph);
    faults.failures.lock().clear();
    let mut graph = ManagedObjectGraph::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    // Repairing the stale member advances both of its root slots to the
    // current certified root so it no longer pins an ancient recovery barrier,
    // allowing deferred reclamation to safely free the retired placement.
    assert!(graph
        .repair_metadata_members()
        .unwrap()
        .values()
        .all(std::result::Result::is_ok));
    assert!(graph.collect_placements(1).unwrap() >= 1);
    assert_eq!(graph.audit().unwrap().owned_extents, 1);
    put(&mut graph, "live", 1, &data, "disk-0000").unwrap();
    assert_ne!(extent(&graph, "live", 1).generation, old.generation);
    assert_eq!(read(&graph, "live", 0), data);
    graph.audit().unwrap();
}

#[test]
fn managed_namespace_snapshots_clones_rollback_and_sparse_truncate() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 512);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let initial = fs.audit().unwrap();
    assert_eq!(initial.namespace_nodes, 1);
    let dir = fs
        .create(
            "live",
            1,
            b"dir",
            NamespaceKind::Directory,
            0o755,
            1000,
            1000,
        )
        .unwrap();
    let file = fs
        .create("live", dir, b"file", NamespaceKind::File, 0o640, 1000, 1000)
        .unwrap();
    fs.link("live", file, dir, b"alias").unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::Lz4,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    fs.write_at("live", file, 0, b"abcdefgh", &layout).unwrap();
    fs.write_at("live", file, 65536 + 3, b"tail", &layout)
        .unwrap();
    assert_eq!(fs.stat("live", file).unwrap().size, 65543);
    assert_eq!(
        fs.read_at("live", file, 65534, 12).unwrap(),
        b"\0\0\0\0\0tail"
    );
    fs.fork_view("live", "snapshot", false).unwrap();
    fs.fork_view("snapshot", "clone", true).unwrap();
    assert!(fs
        .create("snapshot", 1, b"bad", NamespaceKind::File, 0o600, 0, 0)
        .is_err());
    assert!(fs.write_at("snapshot", file, 0, b"BAD", &layout).is_err());
    fs.rename("clone", dir, b"file", 1, b"moved").unwrap();
    fs.unlink("clone", dir, b"alias").unwrap();
    assert_eq!(fs.stat("clone", file).unwrap().links, 1);
    fs.truncate("clone", file, 3, &layout).unwrap();
    fs.truncate("clone", file, 65543, &layout).unwrap();
    assert_eq!(fs.read_at("clone", file, 0, 8).unwrap(), b"abc\0\0\0\0\0");
    assert_eq!(fs.read_at("clone", file, 65534, 9).unwrap(), vec![0; 9]);
    assert_eq!(fs.read_at("snapshot", file, 0, 8).unwrap(), b"abcdefgh");
    assert_eq!(fs.lookup("snapshot", dir, b"file").unwrap(), Some(file));
    assert_eq!(fs.lookup("clone", dir, b"file").unwrap(), None);
    assert_eq!(fs.lookup("clone", 1, b"moved").unwrap(), Some(file));
    fs.rollback("live", "clone").unwrap();
    assert_eq!(fs.lookup("live", 1, b"moved").unwrap(), Some(file));
    assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"abc\0\0\0\0\0");
    fs.audit().unwrap();
    drop(fs);
    assert!(
        ManagedObjectGraph::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap())
            .is_err()
    );
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("snapshot", file, 65539, 4).unwrap(), b"tail");
    fs.unlink("live", 1, b"moved").unwrap();
    assert!(fs.stat("live", file).is_err());
    fs.delete_view("clone").unwrap();
    fs.delete_view("snapshot").unwrap();
    for _ in 0..128 {
        fs.rotate().unwrap();
        fs.collect_nodes(128).unwrap();
        fs.collect_placements(32).unwrap();
        let audit = fs.audit().unwrap();
        if audit.retired_edges == 0 && audit.retired_placements == 0 {
            break;
        }
    }
    let audit = fs.audit().unwrap();
    assert_eq!(audit.objects, 0);
    assert_eq!(audit.owned_extents, 0);
    assert!(audit.free_bytes > initial.free_bytes - 256 * 1024);
}

#[test]
fn managed_namespace_wide_directory_paging_and_rename_cycle() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 32);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let dir = fs
        .create("live", 1, b"dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let sub = fs
        .create("live", dir, b"sub", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    assert!(fs.rename("live", 1, b"dir", sub, b"bad").is_err());
    for i in 0..40 {
        fs.create(
            "live",
            dir,
            format!("file-{i:03}").as_bytes(),
            NamespaceKind::File,
            0o600,
            0,
            0,
        )
        .unwrap();
        fs.rotate().unwrap();
        fs.collect_nodes(128).unwrap();
    }
    fs.create("live", dir, b"\xff", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.fork_view("live", "snapshot", false).unwrap();
    let mut names = Vec::new();
    let mut cursor = None;
    loop {
        let (page, more) = fs.readdir("snapshot", dir, cursor.as_deref(), 7).unwrap();
        cursor = page.last().map(|(name, _)| name.clone());
        names.extend(page.into_iter().map(|(name, _)| name));
        if !more {
            break;
        }
    }
    assert_eq!(names.len(), 42);
    assert_eq!(names.last().unwrap(), b"\xff");
    for offset in [0, 1, 7, 15, 16, 31, 40, 41, 42, 100] {
        let (page, more) = fs.readdir_at("snapshot", dir, offset, 5).unwrap();
        let expected = names
            .iter()
            .skip(offset as usize)
            .take(5)
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            page.into_iter().map(|(name, _)| name).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(more, offset + 5 < names.len() as u64);
    }

    assert!(fs.unlink("live", 1, b"dir").is_err());
    fs.rename("live", dir, b"sub", 1, b"sub").unwrap();
    assert_eq!(fs.stat("live", sub).unwrap().parent, 1);
    assert_eq!(fs.stat("snapshot", sub).unwrap().parent, dir);
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.lookup("snapshot", dir, b"sub").unwrap(), Some(sub));
    assert_eq!(fs.lookup("live", 1, b"sub").unwrap(), Some(sub));
    fs.audit().unwrap();
}

#[test]
fn managed_namespace_atomic_write_and_rename_recover_lost_certificate() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 32);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    fs.write_at("live", ino, 0, b"old", &layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(matches!(
        fs.rename("live", 1, b"file", 1, b"new"),
        Err(ArgosError::IndeterminateCommit(_))
    ));
    drop(fs);
    faults.failures.lock().clear();
    let mut fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.lookup("live", 1, b"file").unwrap(), None);
    assert_eq!(fs.lookup("live", 1, b"new").unwrap(), Some(ino));
    assert_eq!(fs.lookup("saved", 1, b"file").unwrap(), Some(ino));
    fs.write_at("live", ino, 16, b"tail", &layout).unwrap();
    assert_eq!(fs.stat("live", ino).unwrap().size, 20);
    assert_eq!(fs.stat("saved", ino).unwrap().size, 3);
    assert_eq!(fs.read_at("saved", ino, 0, 20).unwrap(), b"old");
    assert_eq!(fs.read_at("live", ino, 16, 4).unwrap(), b"tail");
    fs.audit().unwrap();
}

#[test]
#[ignore = "requires a permitted Linux FUSE mount"]
fn managed_namespace_readonly_fuse_snapshot_mount() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use std::os::unix::ffi::OsStrExt;
    let (dir, backend, arenas, regions) = fixture_managed(1, 32);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    fs.write_at("live", ino, 0, b"original", &layout).unwrap();
    fs.link("live", ino, 1, b"alias").unwrap();
    for i in 0..40 {
        fs.create(
            "live",
            1,
            format!("empty-{i:03}").as_bytes(),
            NamespaceKind::File,
            0o644,
            0,
            0,
        )
        .unwrap();
        fs.rotate().unwrap();
        fs.collect_nodes(128).unwrap();
    }
    fs.create("live", 1, b"\xff", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    fs.symlink("live", 1, b"sym", b"file", 0, 0).unwrap();
    fs.setxattr("live", ino, "user.tag", b"saved").unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.write_at("live", ino, 0, b"modified", &layout).unwrap();
    fs.rename("live", 1, b"file", 1, b"changed").unwrap();
    let mountpoint = dir.path().join("mnt");
    std::fs::create_dir(&mountpoint).unwrap();
    let config = crate::frontend::fuse::Config {
        mount_options: vec![
            crate::frontend::fuse::MountOption::RO,
            crate::frontend::fuse::MountOption::NoSuid,
            crate::frontend::fuse::MountOption::NoDev,
        ],
        ..Default::default()
    };
    let session = crate::frontend::fuse::spawn_mount(
        crate::frontend::managed_readonly::ManagedReadonly::new(fs, "saved".into()).unwrap(),
        &mountpoint,
        &config,
    )
    .unwrap();
    assert_eq!(std::fs::read(mountpoint.join("file")).unwrap(), b"original");
    assert_eq!(
        std::fs::read(mountpoint.join("alias")).unwrap(),
        b"original"
    );
    assert!(!mountpoint.join("changed").exists());
    let names = std::fs::read_dir(&mountpoint)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 44);
    assert_eq!(
        std::fs::read_link(mountpoint.join("sym")).unwrap(),
        std::path::PathBuf::from("file")
    );
    assert_eq!(std::fs::read(mountpoint.join("sym")).unwrap(), b"original");
    assert!(names.iter().any(|name| name.as_bytes() == b"\xff"));
    assert!(std::fs::write(mountpoint.join("file"), b"bad").is_err());
    session.umount_and_join().unwrap();
}

#[test]
fn managed_namespace_metadata_symlinks_and_directory_links_are_snapshot_scoped() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 32);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let a = fs
        .create("live", 1, b"a", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let b = fs
        .create("live", a, b"b", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let link = fs
        .symlink("live", b, b"link", b"../target", 1000, 1000)
        .unwrap();
    assert_eq!(fs.stat("live", 1).unwrap().nlink(), 3);
    assert_eq!(fs.stat("live", a).unwrap().nlink(), 3);
    assert_eq!(fs.stat("live", b).unwrap().nlink(), 2);
    fs.setxattr("live", link, "user.tag", b"old").unwrap();
    fs.set_attributes("live", link, Some(0o755), None, Some((123, 456)))
        .unwrap();
    fs.fork_view("live", "old", false).unwrap();
    fs.setxattr("live", link, "user.tag", b"new").unwrap();
    fs.rename("live", a, b"b", 1, b"b").unwrap();
    assert_eq!(fs.stat("live", 1).unwrap().nlink(), 4);
    assert_eq!(fs.stat("live", a).unwrap().nlink(), 2);
    assert_eq!(fs.stat("old", 1).unwrap().nlink(), 3);
    assert_eq!(fs.readlink("old", link).unwrap(), b"../target");
    assert_eq!(fs.getxattr("old", link, "user.tag").unwrap(), b"old");
    assert_eq!(fs.getxattr("live", link, "user.tag").unwrap(), b"new");
    assert_eq!(fs.stat("old", link).unwrap().mtime_ns, 456);
    assert!(fs
        .setxattr("live", link, "security.capability", b"no")
        .is_err());
    assert!(fs.setxattr("old", link, "user.tag", b"bad").is_err());
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.stat("old", a).unwrap().nlink(), 3);
    fs.unlink("live", b, b"link").unwrap();
    fs.unlink("live", 1, b"b").unwrap();
    assert_eq!(fs.stat("live", 1).unwrap().nlink(), 3);
    fs.audit().unwrap();
}

#[test]
fn managed_exclusive_loop_lease_blocks_legacy_opens_and_aliases() {
    use super::super::objects::ManagedFilesystem;
    let (dir, backend, arenas, regions) = fixture_managed(2, 16);
    let devices = backend
        .list_devices()
        .unwrap()
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<Vec<_>>();
    let paths = devices.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>();
    let alias = dir.path().join("alias.img");
    std::fs::hard_link(&paths[0], &alias).unwrap();
    assert!(ManagedFilesystem::format_exclusive_loop(
        devices.clone(),
        POOL,
        arenas.clone(),
        regions.clone()
    )
    .is_err());
    drop(backend);
    let fs =
        ManagedFilesystem::format_exclusive_loop(devices.clone(), POOL, arenas.clone(), regions)
            .unwrap();
    assert!(fs.has_exclusive_loop_lease());
    assert!(FileBlockBackend::open_loop(&paths, false).is_err());
    assert!(FileBlockBackend::open_loop(&[alias], true).is_err());
    assert!(ManagedFilesystem::open_exclusive_loop(devices.clone(), POOL, arenas.clone()).is_err());
    drop(fs);
    let fs = ManagedFilesystem::open_exclusive_loop(devices, POOL, arenas).unwrap();
    assert!(fs.has_exclusive_loop_lease());
    drop(fs);
    assert!(FileBlockBackend::open_loop(&paths, true).is_ok());
}

#[test]
fn managed_maintenance_batches_reclamation_without_redundant_rotation() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", ino, 0, b"old", &layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.write_at("live", ino, 0, b"new", &layout).unwrap();
    fs.create("live", 1, b"other", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let before = fs.txid();
    assert!(fs.maintenance_step().unwrap() > 0);
    assert!(fs.txid() <= before + 2);
    assert_eq!(fs.read_at("saved", ino, 0, 3).unwrap(), b"old");
    assert_eq!(fs.read_at("live", ino, 0, 3).unwrap(), b"new");
    fs.delete_view("saved").unwrap();
    fs.unlink("live", 1, b"file").unwrap();
    fs.unlink("live", 1, b"other").unwrap();
    for _ in 0..32 {
        fs.maintenance_step().unwrap();
        let audit = fs.audit().unwrap();
        if audit.retired_edges == 0 && audit.retired_placements == 0 {
            break;
        }
    }
    let audit = fs.audit().unwrap();
    assert_eq!(audit.retired_edges, 0);
    assert_eq!(audit.retired_placements, 0);
    assert_eq!(audit.owned_extents, 0);
    let before = fs.txid();
    assert_eq!(fs.maintenance_step().unwrap(), 0);
    assert_eq!(fs.txid(), before);
    drop(fs);
    ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap())
        .unwrap()
        .audit()
        .unwrap();
}

#[test]
fn managed_snapshot_changes_ownership_without_rewriting_immutable_nodes() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", ino, 0, b"contents", &layout).unwrap();
    drop(fs);
    let tree = open_tree(backend.clone(), POOL, arenas.clone()).unwrap();
    let before = tree.records().unwrap();
    let mut fs = ManagedFilesystem::open(tree).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.audit().unwrap();
    drop(fs);
    let tree = open_tree(backend, POOL, arenas).unwrap();
    let after = tree.records().unwrap();
    let immutable = |records: &BTreeMap<TypedKey, Vec<u8>>| {
        records
            .iter()
            .filter(|(k, _)| k.domain() == 20)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let ownership = |records: &BTreeMap<TypedKey, Vec<u8>>| {
        records
            .iter()
            .filter(|(k, _)| k.domain() == 22)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    assert!(!immutable(&before).is_empty());
    assert_eq!(immutable(&before), immutable(&after));
    assert_ne!(ownership(&before), ownership(&after));
    let fs = ManagedFilesystem::open(tree).unwrap();
    assert_eq!(fs.read_at("saved", ino, 0, 8).unwrap(), b"contents");
    fs.audit().unwrap();
}

#[test]
fn managed_large_compound_write_does_not_publish_intermediate_block_roots() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"data", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let data = (0..1024 * 1024)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let before = fs.audit().unwrap();
    let generation = fs.txid();
    fs.write_at("live", ino, 0, &data, &layout).unwrap();
    assert_eq!(fs.txid(), generation + 1);
    let report = fs.audit().unwrap();
    assert!(
        report.retired_edges <= before.retired_edges + 1,
        "{report:?}"
    );
    assert_eq!(fs.read_at("live", ino, 0, data.len()).unwrap(), data);
    fs.fork_view("live", "saved", false).unwrap();
    fs.write_at("live", ino, 32768, &vec![23; 65536], &layout)
        .unwrap();
    assert_eq!(fs.read_at("saved", ino, 0, data.len()).unwrap(), data);
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(
        fs.read_at("live", ino, 32768, 65536).unwrap(),
        vec![23; 65536]
    );
    assert_eq!(fs.read_at("saved", ino, 0, data.len()).unwrap(), data);
}

#[test]
fn managed_namespace_multiblock_write_is_atomic_and_preserves_snapshot() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 64);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let first = vec![17; 65540];
    let txid = fs.txid();
    fs.write_at("live", ino, 0, &first, &layout).unwrap();
    assert_eq!(fs.txid(), txid + 1);
    fs.fork_view("live", "saved", false).unwrap();
    let changed = vec![93; 16];
    let txid = fs.txid();
    fs.write_at("live", ino, 65530, &changed, &layout).unwrap();
    assert_eq!(fs.txid(), txid + 1);
    assert_eq!(fs.read_at("saved", ino, 65530, 16).unwrap(), vec![17; 10]);
    assert_eq!(fs.read_at("live", ino, 65530, 16).unwrap(), changed);
    let before = fs.audit().unwrap();
    let txid = fs.txid();
    let cap = fs.capacity_usage().unwrap()[0].capacity as usize;
    assert!(matches!(
        fs.write_at("live", ino, 131072, &vec![5; cap + 65536], &layout),
        Err(ArgosError::DiskFull { .. })
    ));
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.audit().unwrap(), before);
    assert_eq!(fs.stat("live", ino).unwrap().size, 65546);
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", ino, 65530, 16).unwrap(), changed);
    assert_eq!(fs.read_at("saved", ino, 0, first.len()).unwrap(), first);
    fs.audit().unwrap();
}

#[test]
fn managed_namespace_open_unlink_and_rename_orphans_survive_reopen() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 64);
    let devices = backend
        .list_devices()
        .unwrap()
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<Vec<_>>();
    drop(backend);
    let mut fs =
        ManagedFilesystem::format_exclusive_loop(devices.clone(), POOL, arenas.clone(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", a, 0, b"first", &layout).unwrap();
    fs.write_at("live", b, 0, b"second", &layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.rename_preserving_target("live", 1, b"a", 1, b"b")
        .unwrap();
    assert_eq!(fs.lookup("live", 1, b"b").unwrap(), Some(a));
    assert_eq!(fs.stat("live", b).unwrap().nlink(), 0);
    assert_eq!(fs.read_at("live", b, 0, 20).unwrap(), b"second");
    fs.write_at("live", b, 6, b" still open", &layout).unwrap();
    fs.unlink_preserving("live", 1, b"b").unwrap();
    assert_eq!(fs.lookup("live", 1, b"b").unwrap(), None);
    assert_eq!(fs.read_at("live", a, 0, 20).unwrap(), b"first");
    assert_eq!(fs.pending_orphans("live", 128).unwrap(), vec![a, b]);
    assert!(fs.fork_view("live", "unsafe", false).is_err());
    assert!(fs.rollback("live", "saved").is_err());
    assert!(fs.link("live", a, 1, b"resurrect").is_err());
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open_exclusive_loop(devices, POOL, arenas).unwrap();
    assert_eq!(fs.read_at("live", b, 0, 20).unwrap(), b"second still open");
    assert_eq!(fs.recover_orphans("live", 1).unwrap(), 1);
    assert!(fs.stat("live", a).is_err());
    assert_eq!(fs.recover_orphans("live", 1).unwrap(), 1);
    assert!(fs.stat("live", b).is_err());
    assert_eq!(fs.recover_orphans("live", 1).unwrap(), 0);
    assert_eq!(fs.read_at("saved", a, 0, 20).unwrap(), b"first");
    assert_eq!(fs.read_at("saved", b, 0, 20).unwrap(), b"second");
    fs.rollback("live", "saved").unwrap();
    fs.audit().unwrap();
}

#[test]
#[ignore = "requires a permitted Linux FUSE mount"]
fn managed_acl_grants_rights_that_posix_mode_bits_deny() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use crate::types::{Nfs4Ace, Nfs4AceType, Nfs4Acl};
    use std::os::unix::fs::MetadataExt;
    let (dir, backend, arenas, regions) = fixture_managed(1, 512);
    let devices = backend
        .list_devices()
        .unwrap()
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<Vec<_>>();
    drop(backend);
    let mut fs = ManagedFilesystem::format_exclusive_loop(devices, POOL, arenas, regions).unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let acl = Nfs4Acl {
        entries: vec![
            Nfs4Ace {
                ace_type: Nfs4AceType::Deny,
                principal: "EVERYONE@".into(),
                flags: vec![],
                permissions: vec!["write-data".into(), "delete".into()],
            },
            Nfs4Ace {
                ace_type: Nfs4AceType::Allow,
                principal: "EVERYONE@".into(),
                flags: vec![],
                permissions: vec!["all".into()],
            },
        ],
    };
    // The file is readable by the world but deliberately not writable by mode.
    let id = fs
        .create("live", 1, b"acl", NamespaceKind::File, 0o444, 0, 0)
        .unwrap();
    fs.write_at("live", id, 0, b"payload", &layout).unwrap();
    fs.setxattr(
        "live",
        id,
        crate::acl::NFS4_ACL_XATTR,
        &serde_json::to_vec(&acl).unwrap(),
    )
    .unwrap();
    let mountpoint = dir.path().join("acl-mnt");
    std::fs::create_dir(&mountpoint).unwrap();
    let config = crate::frontend::fuse::Config {
        mount_options: vec![
            crate::frontend::fuse::MountOption::NoSuid,
            crate::frontend::fuse::MountOption::NoDev,
        ],
        ..Default::default()
    };
    let _session = crate::frontend::fuse::spawn_mount(
        crate::frontend::managed_writable::ManagedWritable::new(fs, "live".into(), layout).unwrap(),
        &mountpoint,
        &config,
    )
    .unwrap();
    let path = mountpoint.join("acl");
    // Reads succeed and the mode is reported unchanged.
    assert_eq!(std::fs::read(&path).unwrap(), b"payload");
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o444);
    // This test normally runs under sudo, so the interesting half is the
    // DENY: root bypasses DAC but must still be stopped by an explicit ACE.
    // The "grant overrides a denying mode" half needs a non-root caller and is
    // covered directly by the `managed_permissions` unit tests.
    assert!(
        unsafe { libc::geteuid() } == 0,
        "expected a privileged FUSE run"
    );
    assert!(std::fs::OpenOptions::new().write(true).open(&path).is_err());
    assert!(std::fs::write(&path, b"nope").is_err());
}

#[test]
#[ignore = "requires a permitted Linux FUSE mount"]
fn managed_namespace_writable_fuse_open_unlink_and_reopen() {
    use super::super::objects::{ManagedFilesystem, ObjectLayout};
    use std::io::{Read, Seek, SeekFrom, Write};
    let (dir, backend, arenas, regions) = fixture_managed(1, 512);
    let devices = backend
        .list_devices()
        .unwrap()
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<Vec<_>>();
    drop(backend);
    let fs =
        ManagedFilesystem::format_exclusive_loop(devices.clone(), POOL, arenas.clone(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let mountpoint = dir.path().join("rw");
    std::fs::create_dir(&mountpoint).unwrap();
    // Authorization is the filesystem's own: POSIX DAC for inodes without an
    // ACL and the ordered ACL alone for inodes with one.
    let config = crate::frontend::fuse::Config {
        mount_options: vec![
            crate::frontend::fuse::MountOption::NoSuid,
            crate::frontend::fuse::MountOption::NoDev,
        ],
        ..Default::default()
    };
    let session = crate::frontend::fuse::spawn_mount(
        crate::frontend::managed_writable::ManagedWritable::new(fs, "live".into(), layout).unwrap(),
        &mountpoint,
        &config,
    )
    .unwrap();
    std::fs::create_dir(mountpoint.join("dir")).unwrap();
    // Kernel POSIX ACL negotiation, inherited masks, and special nodes.
    use std::ffi::CString;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let directory = CString::new(mountpoint.join("dir").as_os_str().as_encoded_bytes()).unwrap();
    let acl = crate::acl::parse_posix_acl("u::rwx,u:1234:r-x,g::r-x,m::r-x,o::---").unwrap();
    let bytes = crate::acl::posix_acl_to_xattr(&acl);
    let name = c"system.posix_acl_default";
    assert_eq!(
        unsafe {
            libc::setxattr(
                directory.as_ptr(),
                name.as_ptr(),
                bytes.as_ptr().cast(),
                bytes.len(),
                0,
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let fifo = CString::new(mountpoint.join("fifo").as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(
        unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    assert!(std::fs::symlink_metadata(mountpoint.join("fifo"))
        .unwrap()
        .file_type()
        .is_fifo());
    let acl_file = mountpoint.join("dir/acl-file");
    std::fs::write(&acl_file, b"acl").unwrap();
    let access = CString::new(acl_file.as_os_str().as_encoded_bytes()).unwrap();
    let mut actual = [0u8; 1024];
    let n = unsafe {
        libc::getxattr(
            access.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            actual.as_mut_ptr().cast(),
            actual.len(),
        )
    };
    assert!(n > 0, "{}", std::io::Error::last_os_error());
    let inherited = crate::acl::parse_posix_acl_xattr(&actual[..n as usize]).unwrap();
    assert!(inherited.entries.iter().any(|e| e.id == Some(1234)));
    assert_eq!(
        std::fs::metadata(&acl_file).unwrap().permissions().mode() & 0o777,
        0o640
    );
    std::fs::set_permissions(&acl_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let n = unsafe {
        libc::getxattr(
            access.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            actual.as_mut_ptr().cast(),
            actual.len(),
        )
    };
    assert!(n > 0);
    let updated = crate::acl::parse_posix_acl_xattr(&actual[..n as usize]).unwrap();
    assert_eq!(crate::acl::mode_from_access_acl(&updated, 0), 0o600);
    let file = mountpoint.join("dir/file");
    let data = (0..140000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    std::fs::write(&file, &data).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), data);
    use std::os::fd::AsRawFd;
    let lock_a = std::fs::File::open(&file).unwrap();
    let lock_b = std::fs::File::open(&file).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock_a.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    assert_ne!(
        unsafe { libc::flock(lock_b.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    drop(lock_a);
    assert_eq!(
        unsafe { libc::flock(lock_b.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    drop(lock_b);
    #[cfg(target_os = "linux")]
    {
        let fd1 = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        let fd2 = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        let mut lock = libc::flock {
            l_type: libc::F_WRLCK as i16,
            l_whence: libc::SEEK_SET as i16,
            l_start: 0,
            l_len: 64,
            l_pid: 0,
        };
        assert_eq!(
            unsafe { libc::fcntl(fd1.as_raw_fd(), libc::F_OFD_SETLK, &lock) },
            0
        );
        assert_eq!(
            unsafe { libc::fcntl(fd2.as_raw_fd(), libc::F_OFD_SETLK, &lock) },
            -1
        );
        lock.l_type = libc::F_UNLCK as i16;
        assert_eq!(
            unsafe { libc::fcntl(fd1.as_raw_fd(), libc::F_OFD_SETLK, &lock) },
            0
        );
        lock.l_type = libc::F_WRLCK as i16;
        assert_eq!(
            unsafe { libc::fcntl(fd2.as_raw_fd(), libc::F_OFD_SETLK, &lock) },
            0
        );
    }

    let mut held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file)
        .unwrap();
    std::fs::hard_link(&file, mountpoint.join("alias")).unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_file(mountpoint.join("alias")).unwrap();
    assert!(!file.exists());
    held.seek(SeekFrom::Start(65530)).unwrap();
    held.write_all(b"new boundary data").unwrap();
    held.sync_all().unwrap();
    held.seek(SeekFrom::Start(65530)).unwrap();
    let mut bytes = [0; 17];
    held.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"new boundary data");
    drop(held);
    std::fs::write(mountpoint.join("source"), b"source").unwrap();
    std::fs::write(mountpoint.join("target"), b"target").unwrap();
    let mut old = std::fs::File::open(mountpoint.join("target")).unwrap();
    std::fs::rename(mountpoint.join("source"), mountpoint.join("target")).unwrap();
    let mut text = String::new();
    old.read_to_string(&mut text).unwrap();
    assert_eq!(text, "target");
    drop(old);
    assert_eq!(std::fs::read(mountpoint.join("target")).unwrap(), b"source");
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(mountpoint.join("target"))
        .unwrap();
    append.write_all(b"-append").unwrap();
    append.sync_all().unwrap();
    drop(append);
    std::os::unix::fs::symlink("target", mountpoint.join("sym")).unwrap();
    assert_eq!(
        std::fs::read(mountpoint.join("sym")).unwrap(),
        b"source-append"
    );
    let fd = std::fs::OpenOptions::new()
        .write(true)
        .open(mountpoint.join("target"))
        .unwrap();
    fd.set_len(3).unwrap();
    fd.set_len(12).unwrap();
    drop(fd);
    assert_eq!(
        std::fs::read(mountpoint.join("target")).unwrap(),
        b"sou\0\0\0\0\0\0\0\0\0"
    );
    let clone_source = mountpoint.join("clone-source");
    let clone_target = mountpoint.join("clone-target");
    std::fs::write(&clone_source, &data).unwrap();
    let source_fd = std::fs::File::open(&clone_source).unwrap();
    let target_fd = std::fs::File::create(&clone_target).unwrap();
    let mut copied = 0;
    while copied < data.len() {
        let n = unsafe {
            libc::copy_file_range(
                source_fd.as_raw_fd(),
                std::ptr::null_mut(),
                target_fd.as_raw_fd(),
                std::ptr::null_mut(),
                data.len() - copied,
                0,
            )
        };
        assert!(n > 0, "{}", std::io::Error::last_os_error());
        copied += n as usize;
    }
    target_fd.sync_all().unwrap();
    drop(source_fd);
    drop(target_fd);
    assert_eq!(std::fs::read(&clone_target).unwrap(), data);
    session.umount_and_join().unwrap();
    let mut fs = ManagedFilesystem::open_exclusive_loop(devices, POOL, arenas).unwrap();
    while fs.recover_orphans("live", 128).unwrap() != 0 {}
    let ino = fs.lookup("live", 1, b"target").unwrap().unwrap();
    assert_eq!(
        fs.read_at("live", ino, 0, 12).unwrap(),
        b"sou\0\0\0\0\0\0\0\0\0"
    );
    let source = fs.lookup("live", 1, b"clone-source").unwrap().unwrap();
    let target = fs.lookup("live", 1, b"clone-target").unwrap().unwrap();
    for offset in (0..data.len() as u64).step_by(fs.block_size() as usize) {
        assert_eq!(
            fs.file_object("live", source, offset).unwrap().unwrap().id,
            fs.file_object("live", target, offset).unwrap().unwrap().id
        );
    }
    assert!(fs.pending_orphans("live", 128).unwrap().is_empty());
    fs.audit().unwrap();
}

#[test]
fn managed_capacity_and_combined_setattr_are_transactional() {
    use super::super::objects::{InodeUpdate, ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 18);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let initial = fs.capacity_usage().unwrap()[0].free;
    fs.write_at("live", id, 0, &vec![3; 65536], &layout)
        .unwrap();
    assert!(fs.capacity_usage().unwrap()[0].free <= initial - 65536);
    fs.fork_view("live", "saved", false).unwrap();
    let txid = fs.txid();
    fs.update_inode(
        "live",
        id,
        InodeUpdate {
            size: Some(10),
            mode: Some(0o640),
            mtime: Some(123),
            ..Default::default()
        },
        &layout,
    )
    .unwrap();
    assert_eq!(fs.txid(), txid + 1);
    let inode = fs.stat("live", id).unwrap();
    assert_eq!((inode.size, inode.mode, inode.mtime_ns), (10, 0o640, 123));
    let saved = fs.stat("saved", id).unwrap();
    assert_eq!((saved.size, saved.mode), (65536, 0o600));
    assert!(fs.capacity_usage().unwrap()[0].free <= initial - 65536 - 4096);
    let before = fs.stat("live", id).unwrap();
    fs.update_inode(
        "live",
        id,
        InodeUpdate {
            size: Some(1),
            mode: Some(0o644),
            ..Default::default()
        },
        &layout,
    )
    .unwrap();
    assert_eq!(fs.stat("live", id).unwrap().size, 1);
    assert_eq!(fs.stat("live", id).unwrap().mode, 0o644);
    assert_ne!(fs.stat("live", id).unwrap().size, before.size);
    let txid = fs.txid();
    let result = fs.update_inode(
        "saved",
        id,
        InodeUpdate {
            size: Some(5),
            mode: Some(0o777),
            ..Default::default()
        },
        &layout,
    );
    assert!(result.is_err());
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.stat("saved", id).unwrap().mode, 0o600);
    assert_eq!(before.mode, 0o640);
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.delete_view("saved").unwrap();
    fs.unlink("live", 1, b"file").unwrap();
    for _ in 0..128 {
        fs.maintenance_step().unwrap();
        let report = fs.audit().unwrap();
        if report.retired_edges == 0 && report.retired_placements == 0 {
            break;
        }
    }
    assert_eq!(fs.audit().unwrap().owned_extents, 0);
    assert!(fs.capacity_usage().unwrap()[0].free > initial - 256 * 1024);
    fs.audit().unwrap();
}

#[test]
fn managed_degraded_mount_writes_and_scrubs_snapshot_only_objects() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(4, 128);
    let devices = backend
        .list_devices()
        .unwrap()
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<Vec<_>>();
    drop(backend);
    let mut fs =
        ManagedFilesystem::format_exclusive_loop(devices.clone(), POOL, arenas.clone(), regions)
            .unwrap();
    let old_layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let new_layout = ObjectLayout {
        devices: vec!["disk-0001".into(), "disk-0002".into(), "disk-0003".into()],
        ..old_layout.clone()
    };
    let data = (0..17000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let ino = fs
        .create("live", 1, b"history", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    fs.write_at("live", ino, 0, &data, &old_layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.unlink("live", 1, b"history").unwrap();
    for _ in 0..8 {
        fs.maintenance_step().unwrap();
    }
    let (objects, more) = fs.objects_page(None, 1).unwrap();
    assert!(!more);
    let original = objects[0].id;
    drop(fs);
    let available = devices
        .iter()
        .filter(|(id, _)| id != "disk-0000")
        .cloned()
        .collect::<Vec<_>>();
    let mut fs =
        ManagedFilesystem::open_exclusive_loop_degraded(available, POOL, arenas.clone()).unwrap();
    assert_eq!(fs.read_at("saved", ino, 0, data.len()).unwrap(), data);
    let current = fs
        .create("live", 1, b"new", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    let before = fs.txid();
    assert!(fs
        .write_at("live", current, 0, b"bad layout", &old_layout)
        .is_err());
    assert_eq!(fs.txid(), before);
    fs.write_at("live", current, 0, b"new data", &new_layout)
        .unwrap();
    assert_eq!(fs.read_at("live", current, 0, 20).unwrap(), b"new data");
    let first = fs.scrub_page(None, 1, Some(&new_layout)).unwrap();
    assert_eq!(first.scanned, 1);
    assert_eq!(first.damaged, 1);
    assert_eq!(first.repaired, 1);
    assert_eq!(first.next, Some(original));
    assert!(first.more && first.failures.is_empty());
    let second = fs.scrub_page(first.next, 1, Some(&new_layout)).unwrap();
    assert_eq!(second.scanned, 1);
    assert_eq!(second.damaged, 0);
    assert!(!second.more);
    assert_eq!(fs.read_at("saved", ino, 0, data.len()).unwrap(), data);
    assert!(fs.collect_placements(1).is_err());
    fs.sync().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open_exclusive_loop(devices, POOL, arenas).unwrap();
    assert!(fs
        .repair_metadata_members()
        .unwrap()
        .values()
        .all(std::result::Result::is_ok));
    assert_eq!(fs.read_at("saved", ino, 0, data.len()).unwrap(), data);
    assert_eq!(fs.read_at("live", current, 0, 20).unwrap(), b"new data");
    for _ in 0..16 {
        fs.maintenance_step().unwrap();
    }
    assert_eq!(fs.audit().unwrap().retired_placements, 0);
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let historical = objects.iter().find(|object| object.id == original).unwrap();
    assert_eq!(historical.placement.revision, 2);
    assert!(historical
        .placement
        .encoding
        .shards
        .iter()
        .all(|s| s.disk_id != "disk-0000"));
    assert_eq!(fs.scrub_page(None, 16, None).unwrap().damaged, 0);
}

#[test]
fn managed_scrub_cursor_resumes_and_excludes_new_objects() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    fs.write_at("live", id, 0, b"first", &layout).unwrap();
    fs.write_at("live", id, 65536, b"second", &layout).unwrap();
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let first = objects[0].id;
    let second = objects[1].id;
    let Some(ShardLocation::RawExtent(bad)) = &objects[1].placement.encoding.shards[0].location
    else {
        panic!("missing extent");
    };
    flip_stored_bit(backend.as_ref(), &bad.disk_id, bad.offset);
    backend.flush_device(&bad.disk_id).unwrap();
    let healthy = objects[0].placement.clone();
    fs.start_scrub_original().unwrap();
    assert!(fs.start_scrub(None).is_err());
    let (progress, page) = fs.scrub_step(1).unwrap();
    assert_eq!(progress.after, Some(first));
    assert_eq!(page.scanned, 1);
    assert_eq!(
        fs.file_object("live", id, 0).unwrap().unwrap().placement,
        healthy
    );
    assert!(!progress.complete);
    fs.write_at("live", id, 131072, b"new object", &layout)
        .unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.scrub_progress().unwrap(), Some(progress));
    let (progress, page) = fs.scrub_step(1).unwrap();
    assert_eq!(progress.after, Some(second));
    assert_eq!(page.repaired, 1);
    let repaired = fs.file_object("live", id, 65536).unwrap().unwrap();
    assert_eq!(
        repaired.placement.encoding.layout_id,
        objects[1].placement.encoding.layout_id
    );
    assert_eq!(
        repaired
            .placement
            .encoding
            .shards
            .iter()
            .map(|s| &s.disk_id)
            .collect::<Vec<_>>(),
        objects[1]
            .placement
            .encoding
            .shards
            .iter()
            .map(|s| &s.disk_id)
            .collect::<Vec<_>>()
    );
    // If a new object made the page's "more" bit true, the next page
    // completes the finite sweep without processing that new object.
    let progress = if progress.complete {
        progress
    } else {
        fs.scrub_step(1).unwrap().0
    };
    assert!(progress.complete);
    assert_eq!(progress.scanned, 2);
    assert_eq!(progress.damaged, 1);
    assert_eq!(progress.repaired, 1);
    assert_eq!(progress.failed, 0);
    assert_eq!(fs.read_at("live", id, 65536, 6).unwrap(), b"second");
    fs.audit().unwrap();
    fs.start_scrub(None).unwrap();
    let (progress, _) = fs.scrub_step(16).unwrap();
    assert!(progress.complete);
    assert_eq!(progress.scanned, 3);
    assert_eq!(progress.damaged, 0);
}

#[test]
fn managed_scrub_checkpoint_batches_clean_pages_and_resumes() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use std::time::Duration;

    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for i in 0..8 {
        fs.write_at("live", ino, i * 65536, &[i as u8; 32], &layout)
            .unwrap();
    }
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    assert_eq!(objects.len(), 8);
    let Some(ShardLocation::RawExtent(bad)) = &objects[4].placement.encoding.shards[0].location
    else {
        panic!("missing extent");
    };
    flip_stored_bit(backend.as_ref(), &bad.disk_id, bad.offset);
    backend.flush_device(&bad.disk_id).unwrap();
    fs.start_scrub_original().unwrap();
    let txid = fs.txid();
    let progress = fs.scrub_checkpointed(2, 2, Duration::MAX).unwrap();
    assert_eq!(progress.scanned, 4);
    assert_eq!(progress.after, Some(objects[3].id));
    assert!(!progress.complete);
    assert!(progress.meta_complete);
    assert_eq!(
        fs.txid(),
        txid + 1,
        "two scan pages, one durable checkpoint"
    );
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(fs.scrub_progress().unwrap(), Some(progress));
    let progress = fs.scrub_checkpointed(1, 64, Duration::MAX).unwrap();
    assert_eq!(progress.scanned, 5, "damage forces an early checkpoint");
    assert_eq!(progress.damaged, 1);
    assert_eq!(progress.repaired, 1);
    assert_eq!(progress.failed, 0);
    assert_eq!(fs.scrub_progress().unwrap(), Some(progress));
    let txid = fs.txid();
    let progress = fs.scrub_checkpointed(1, 64, Duration::ZERO).unwrap();
    assert_eq!(
        progress.scanned, 6,
        "elapsed limit is checked between pages"
    );
    assert_eq!(fs.txid(), txid + 1);
    let txid = fs.txid();
    let progress = fs.scrub_checkpointed(1, 64, Duration::MAX).unwrap();
    assert!(progress.complete);
    assert_eq!(progress.scanned, 8);
    assert_eq!(progress.damaged, 1);
    assert_eq!(progress.repaired, 1);
    assert_eq!(fs.txid(), txid + 1);
    assert!(progress.completed_at_ns.is_some());
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.scrub_progress().unwrap(), Some(progress.clone()));
    let txid = fs.txid();
    assert_eq!(
        fs.scrub_checkpointed(1, 64, Duration::MAX).unwrap(),
        progress
    );
    assert_eq!(fs.txid(), txid, "completed sweeps must not write");
    assert_eq!(fs.read_at("live", ino, 4 * 65536, 32).unwrap(), vec![4; 32]);
    fs.audit().unwrap();
}

#[test]
fn managed_scrub_checkpoint_failure_replays_unpublished_pages() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    use std::time::Duration;

    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = layout_for(&["disk-0000", "disk-0001", "disk-0002"], 2, 1);
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for i in 0..6 {
        fs.write_at("live", ino, i * 65536, &[i as u8; 32], &layout)
            .unwrap();
    }
    fs.start_scrub(None).unwrap();
    let durable = fs.scrub_checkpointed(1, 2, Duration::MAX).unwrap();
    assert_eq!(durable.scanned, 2);
    let txid = fs.txid();
    // Fail the body writes of the next grouped checkpoint, after its clean
    // data pages have been scanned but before any new root is published.
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Body))
        .collect();
    assert!(fs.scrub_checkpointed(1, 3, Duration::MAX).is_err());
    drop(fs);
    faults.failures.lock().clear();
    let mut fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.scrub_progress().unwrap(), Some(durable));
    let progress = fs.scrub_checkpointed(1, 64, Duration::MAX).unwrap();
    assert!(progress.complete);
    assert_eq!(progress.scanned, 6);
    assert_eq!(progress.failed, 0);
    fs.audit().unwrap();
}

#[test]
fn managed_online_scrub_batches_ticks_and_publishes_damage() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    use std::time::{Duration, Instant};

    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = layout_for(&["disk-0000", "disk-0001", "disk-0002"], 2, 1);
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for i in 0..8 {
        fs.write_at("live", ino, i * 65536, &[i as u8; 32], &layout)
            .unwrap();
    }
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    assert_eq!(objects.len(), 8);
    let Some(ShardLocation::RawExtent(bad)) = &objects[4].placement.encoding.shards[0].location
    else {
        panic!("missing extent");
    };
    flip_stored_bit(backend.as_ref(), &bad.disk_id, bad.offset);
    backend.flush_device(&bad.disk_id).unwrap();
    let initial = fs.start_scrub_original().unwrap();
    let txid = fs.txid();
    let now = Instant::now();
    for n in 1..=2 {
        let (progress, page) = fs
            .online_scrub_step(1, Some(0), now + Duration::from_secs(n))
            .unwrap();
        assert_eq!(page.scanned, 1);
        assert_eq!(progress.scanned, n);
        assert_eq!(progress.after, Some(objects[n as usize - 1].id));
        assert!(progress.meta_complete);
        assert_eq!(fs.txid(), txid);
        assert_eq!(fs.scrub_progress().unwrap(), Some(initial.clone()));
    }
    let (durable, _) = fs
        .online_scrub_step(1, Some(0), now + Duration::from_secs(301))
        .unwrap();
    assert_eq!(durable.scanned, 3);
    assert_eq!(fs.txid(), txid + 1);
    assert_eq!(fs.scrub_progress().unwrap(), Some(durable.clone()));
    let (pending, _) = fs
        .online_scrub_step(1, Some(0), now + Duration::from_secs(302))
        .unwrap();
    assert_eq!(pending.scanned, 4);
    assert_eq!(fs.scrub_progress().unwrap(), Some(durable.clone()));
    // Losing volatile progress must replay object four from the certified cursor.
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(fs.scrub_progress().unwrap(), Some(durable));
    let (replayed, _) = fs
        .online_scrub_step(1, Some(0), now + Duration::from_secs(303))
        .unwrap();
    assert_eq!(replayed.scanned, 4);
    let (halted, page) = fs
        .online_scrub_step(1, Some(0), now + Duration::from_secs(304))
        .unwrap();
    assert_eq!(page.damaged, 1);
    assert_eq!(page.repaired, 1);
    assert!(halted.halted);
    assert_eq!(halted.scanned, 5);
    assert_eq!(fs.scrub_progress().unwrap(), Some(halted.clone()));
    assert_eq!(fs.online_scrub_step(1, Some(0), now).unwrap().0, halted);
    // Manual resumption remains durable, including the stop state.
    let (done, _) = fs.scrub_step(8).unwrap();
    assert!(done.complete && !done.halted);
    assert_eq!(done.scanned, 8);
    assert_eq!(done.damaged, 1);
    assert_eq!(done.repaired, 1);
    assert_eq!(fs.scrub_progress().unwrap(), Some(done));
    fs.audit().unwrap();
}

#[test]
fn managed_online_scrub_invalidates_pending_and_replays_failed_checkpoint() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    use std::time::{Duration, Instant};

    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = layout_for(&["disk-0000", "disk-0001", "disk-0002"], 2, 1);
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for i in 0..6 {
        fs.write_at("live", ino, i * 65536, &[i as u8; 32], &layout)
            .unwrap();
    }
    let initial = fs.start_scrub(None).unwrap();
    let now = Instant::now();
    assert_eq!(fs.online_scrub_step(2, None, now).unwrap().0.scanned, 2);
    fs.cancel_scrub().unwrap();
    assert!(fs.scrub_progress().unwrap().is_none());
    // Restart with the same high-water mark and same settings (ABA).
    assert_eq!(fs.start_scrub(None).unwrap(), initial);
    assert_eq!(fs.online_scrub_step(1, None, now).unwrap().0.scanned, 1);
    assert_eq!(fs.scrub_step(1).unwrap().0.scanned, 1);
    assert_eq!(fs.online_scrub_step(1, None, now).unwrap().0.scanned, 2);
    let durable = fs.scrub_progress().unwrap().unwrap();
    assert_eq!(durable.scanned, 1);
    let txid = fs.txid();
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Body))
        .collect();
    assert!(fs
        .online_scrub_step(1, None, now + Duration::from_secs(300))
        .is_err());
    drop(fs);
    faults.failures.lock().clear();
    let mut fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.scrub_progress().unwrap(), Some(durable));
    let (done, _) = fs.online_scrub_step(8, None, now).unwrap();
    assert!(done.complete);
    assert_eq!(done.scanned, 6);
    assert_eq!(fs.scrub_progress().unwrap(), Some(done));
    fs.audit().unwrap();
}

#[test]
fn managed_online_scrub_checkpoint_object_cap() {
    use super::super::objects::ManagedFilesystem;
    use std::time::Instant;

    let (_dir, backend, arenas, regions) = fixture_managed(1, 32768);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = layout_for(&["disk-0000"], 1, 0);
    let names = (0..4097)
        .map(|i| format!("bulk-{i:04}").into_bytes())
        .collect::<Vec<_>>();
    for batch in names.chunks(128) {
        let inodes = fs
            .create_empty_files("live", 1, batch, 0o600, 0, 0)
            .unwrap();
        let writes = inodes
            .iter()
            .zip(batch)
            .map(|(&ino, bytes)| (ino, 0, bytes.as_slice()))
            .collect::<Vec<_>>();
        fs.write_many("live", &writes, &layout).unwrap();
    }
    fs.sync().unwrap();
    fs.start_scrub(None).unwrap();
    let txid = fs.txid();
    let now = Instant::now();
    for n in 1..=4 {
        let (progress, page) = fs.online_scrub_step(1024, None, now).unwrap();
        assert_eq!(page.scanned, 1024);
        assert_eq!(progress.scanned, n * 1024);
        assert!(!progress.complete);
        assert_eq!(fs.txid(), txid + u64::from(n == 4));
    }
    assert_eq!(fs.scrub_progress().unwrap().unwrap().scanned, 4096);
    let (done, page) = fs.online_scrub_step(1024, None, now).unwrap();
    assert_eq!(page.scanned, 1);
    assert!(done.complete);
    assert_eq!(done.scanned, 4097);
    assert_eq!(fs.txid(), txid + 2);
    fs.audit().unwrap();
}

#[test]
fn managed_scrub_damage_limit_persists_and_manual_step_resumes() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for (i, data) in [b"first", b"other", b"third"].into_iter().enumerate() {
        fs.write_at("live", ino, i as u64 * 65536, data, &layout)
            .unwrap();
    }
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    for object in &objects[..2] {
        let Some(ShardLocation::RawExtent(bad)) = &object.placement.encoding.shards[0].location
        else {
            panic!("missing extent");
        };
        flip_stored_bit(backend.as_ref(), &bad.disk_id, bad.offset);
        backend.flush_device(&bad.disk_id).unwrap();
    }
    fs.start_scrub_original().unwrap();
    let (progress, page) = fs.scrub_step_with_limit(1, Some(0)).unwrap();
    assert_eq!(page.damaged, 1);
    assert_eq!(page.repaired, 1);
    assert!(progress.halted);
    assert!(!progress.complete);
    fs.sync().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.scrub_progress().unwrap(), Some(progress.clone()));
    // Explicit operator step resumes the persisted cursor.
    let (resumed, page) = fs.scrub_step(1).unwrap();
    assert!(!resumed.halted);
    assert_eq!(resumed.scanned, 2);
    assert_eq!(page.repaired, 1);
    assert!(fs.scrub_step(16).unwrap().0.complete);
    assert_eq!(fs.read_at("live", ino, 65536, 5).unwrap(), b"other");
    fs.audit().unwrap();
}

#[test]
fn managed_scrub_batches_large_object_budget_into_one_commit() {
    use super::super::objects::{ManagedFilesystem, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let names = (0..1100)
        .map(|i| format!("bulk-{i:04}").into_bytes())
        .collect::<Vec<_>>();
    let mut inodes = Vec::with_capacity(names.len());
    for batch in names.chunks(128) {
        inodes.extend(
            fs.create_empty_files("live", 1, batch, 0o600, 0, 0)
                .unwrap(),
        );
    }
    let payloads = (0..inodes.len())
        .map(|i| format!("payload-{i:04}").into_bytes())
        .collect::<Vec<_>>();
    let writes = inodes
        .iter()
        .zip(&payloads)
        .map(|(&ino, payload)| (ino, 0, payload.as_slice()))
        .collect::<Vec<_>>();
    for batch in writes.chunks(128) {
        fs.write_many("live", batch, &layout).unwrap();
    }
    fs.sync().unwrap();
    fs.start_scrub(None).unwrap();
    let txid = fs.txid();
    let (progress, page) = fs.scrub_step_with_limit(2000, None).unwrap();
    assert_eq!(fs.txid(), txid + 1);
    assert!(progress.complete);
    assert_eq!(progress.scanned, 1100);
    assert_eq!(page.scanned, 1100);
    assert_eq!(progress.damaged, 0);
    assert_eq!(progress.failed, 0);
    fs.audit().unwrap();
}

#[test]
fn managed_member_evacuation_persists_exclusion_and_moves_historical_data() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let old = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let new = ObjectLayout {
        devices: vec!["disk-0001".into(), "disk-0002".into()],
        ..old.clone()
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", id, 0, b"historical", &old).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.write_at("live", id, 0, b"current", &old).unwrap();
    fs.start_evacuation("disk-0000", new.clone()).unwrap();
    assert!(fs.write_at("live", id, 65536, b"blocked", &old).is_err());
    let progress = fs.evacuation_step(1).unwrap();
    assert_eq!(progress.migrated, 1);
    assert!(!progress.complete);
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.evacuation_progress().unwrap(), Some(progress));
    assert!(fs.write_at("live", id, 65536, b"blocked", &old).is_err());
    fs.write_at("live", id, 65536, b"allowed", &new).unwrap();
    for _ in 0..32 {
        if fs.evacuation_step(1).unwrap().complete {
            break;
        }
    }
    assert!(fs.evacuation_progress().unwrap().unwrap().complete);
    let usage = fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .find(|u| u.disk_id == "disk-0000")
        .unwrap();
    assert_eq!(usage.capacity, usage.free);
    assert_eq!(fs.read_at("saved", id, 0, 20).unwrap(), b"historical");
    assert_eq!(fs.read_at("live", id, 0, 7).unwrap(), b"current");
    assert_eq!(fs.read_at("live", id, 65536, 20).unwrap(), b"allowed");
    assert!(fs.write_at("live", id, 0, b"still blocked", &old).is_err());
    fs.audit().unwrap();
    fs.cancel_evacuation().unwrap();
    fs.write_at("live", id, 0, b"back", &old).unwrap();
    fs.audit().unwrap();
}

#[test]
fn managed_evacuation_batches_objects_into_one_certified_transaction() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 256);
    let fault = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(fault.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let old = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let new = ObjectLayout {
        devices: vec!["disk-0001".into(), "disk-0002".into()],
        ..old.clone()
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for block in 0..8u64 {
        fs.write_at(
            "live",
            id,
            block * 65536,
            format!("block-{block}").as_bytes(),
            &old,
        )
        .unwrap();
    }
    fs.start_evacuation("disk-0000", new.clone()).unwrap();
    fault.reset_write_bytes();
    let before = fs.txid();
    let progress = fs.evacuation_step(4).unwrap();
    let committed = fs.txid() - before;
    eprintln!(
        "batched evacuation wrote {} bytes for four objects",
        fault.write_bytes()
    );
    assert!(fault.write_bytes() < 16 * 1024 * 1024);
    assert_eq!(progress.migrated, 4);
    // One transaction for the four object relocations and one for the
    // progress cursor. The old per-object path needed four relocations plus
    // the cursor.
    assert_eq!(
        committed, 2,
        "evacuation did not batch its metadata commits"
    );
    for _ in 0..8 {
        if fs.evacuation_step(4).unwrap().complete {
            break;
        }
    }
    assert!(fs.evacuation_progress().unwrap().unwrap().complete);
    for block in 0..8u64 {
        assert_eq!(
            fs.read_at("live", id, block * 65536, 7).unwrap(),
            format!("block-{block}").as_bytes()
        );
    }
    fs.audit().unwrap();
}

#[test]
fn managed_object_pages_allow_large_scrub_batches() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 256);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    for block in 0..80u64 {
        fs.write_at("live", id, block * 65536, b"payload", &layout)
            .unwrap();
    }
    let (objects, more) = fs.objects_page(None, 128).unwrap();
    assert_eq!(objects.len(), 80);
    assert!(!more);
    fs.audit().unwrap();
}

#[test]
fn managed_encrypted_snapshot_epochs_and_rekey_survive_reopen() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    assert_eq!(fs.add_key_epoch("test-old-passphrase").unwrap(), 1);
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let old = b"historical plaintext content";
    fs.write_at("live", id, 0, old, &layout).unwrap();
    let healthy = fs
        .create("live", 1, b"healthy", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", healthy, 0, b"intact old epoch", &layout)
        .unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let old_id = objects[0].id;
    let block = &objects[0].placement.encoding;
    assert!(block.encrypted);
    assert_eq!(block.stripe_id, "managed-rs-enc-v1:1");
    let Some(ShardLocation::RawExtent(extent)) = &block.shards[0].location else {
        panic!("missing encrypted extent");
    };
    let mut cipher = vec![0; block.shards[0].size];
    backend
        .read_at(&extent.disk_id, extent.offset, &mut cipher)
        .unwrap();
    assert!(!cipher.windows(old.len()).any(|w| w == old));
    assert_eq!(fs.add_key_epoch("test-new-passphrase").unwrap(), 2);
    assert!(fs.retire_key_epoch(1).is_err());
    fs.write_at("live", id, 0, b"current encrypted content", &layout)
        .unwrap();
    fs.write_at(
        "live",
        id,
        65530,
        b"cross boundary encrypted write",
        &layout,
    )
    .unwrap();
    assert_eq!(fs.read_at("saved", id, 0, 128).unwrap(), old);
    fs.audit().unwrap();
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(fs.active_key_epoch().unwrap(), Some(2));
    assert!(fs.read_at("live", id, 0, 128).is_err());
    assert!(fs.unlock_epoch(2, "incorrect").is_err());
    fs.unlock_epoch(2, "test-new-passphrase").unwrap();
    assert_eq!(
        fs.read_at("live", id, 0, 25).unwrap(),
        b"current encrypted content"
    );
    assert!(fs.read_at("saved", id, 0, 128).is_err());
    fs.unlock_epoch(1, "test-old-passphrase").unwrap();
    assert_eq!(fs.read_at("saved", id, 0, 128).unwrap(), old);
    // Corrupt one old ciphertext shard. Reconstruct and rekey the
    // historical object with the new epoch and a different codec/layout.
    flip_stored_bit(backend.as_ref(), &extent.disk_id, extent.offset);
    backend.flush_device(&extent.disk_id).unwrap();
    let new_layout = ObjectLayout {
        devices: vec!["disk-0001".into(), "disk-0002".into()],
        compression: Compression::Zstd,
        ..layout
    };
    let report = fs.scrub_page(None, 16, Some(&new_layout)).unwrap();
    assert_eq!(report.damaged, 1);
    assert_eq!(report.repaired, 1);
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let historical = objects.iter().find(|o| o.id == old_id).unwrap();
    assert_eq!(historical.placement.revision, 2);
    assert_eq!(
        historical.placement.encoding.stripe_id,
        "managed-rs-enc-v1:2"
    );
    assert_eq!(fs.read_at("saved", id, 0, 128).unwrap(), old);
    fs.start_rekey(new_layout.clone()).unwrap();
    assert!(fs.add_key_epoch("third").is_err());
    let (progress, _) = fs.scrub_step(1).unwrap();
    assert!(!progress.complete);
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.unlock_epoch(2, "test-new-passphrase").unwrap();
    assert!(fs.scrub_step(1).is_err());
    fs.unlock_epoch(1, "test-old-passphrase").unwrap();
    let (progress, _) = fs.scrub_step(16).unwrap();
    assert!(progress.complete);
    assert_eq!(progress.rekeyed, 1);
    assert_eq!(progress.failed, 0);
    assert_eq!(
        fs.read_at("saved", healthy, 0, 128).unwrap(),
        b"intact old epoch"
    );
    assert!(fs
        .objects_page(None, 16)
        .unwrap()
        .0
        .iter()
        .all(|o| o.placement.encoding.stripe_id == "managed-rs-enc-v1:2"));

    assert_eq!(fs.read_at("saved", id, 0, 128).unwrap(), old);
    assert_eq!(
        fs.read_at("live", id, 65530, 30).unwrap(),
        b"cross boundary encrypted write"
    );
    fs.truncate("live", id, 4, &new_layout).unwrap();
    assert_eq!(fs.read_at("live", id, 0, 128).unwrap(), b"curr");
    for _ in 0..128 {
        fs.maintenance_step().unwrap();
        let report = fs.audit().unwrap();
        if report.retired_edges == 0 && report.retired_placements == 0 {
            break;
        }
    }
    fs.retire_key_epoch(1).unwrap();
    assert!(fs.unlock_epoch(1, "test-old-passphrase").is_err());
    assert!(fs.retire_key_epoch(2).is_err());
    assert_eq!(fs.read_at("saved", id, 0, 128).unwrap(), old);
    assert_eq!(fs.active_key_epoch().unwrap(), Some(2));
    fs.audit().unwrap();
}

#[test]
fn managed_encryption_rejects_external_plaintext_and_nonempty_enable() {
    use super::super::objects::ManagedObjectGraph;
    let (_dir, backend, arenas, regions) = fixture_managed(1, 32);
    let mut graph =
        ManagedObjectGraph::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let data = vec![9; 4096];
    let layout = layout_for(&["disk-0000"], 1, 0);
    graph.write_plain("live", key(0), &data, &layout).unwrap();
    // Registering an epoch without converting would leave that object behind
    // as unreadable plaintext; the conversion path is the supported one.
    let report = graph
        .convert_plaintext("test-passphrase", layout.clone())
        .unwrap();
    assert_eq!(report.epoch, 1);
    assert_eq!(report.rekeyed, 1);
    assert_eq!(report.failures, 0);
    // Existing content survives the conversion and is readable under the key.
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    // The external plaintext template path stays refused once encrypted.
    let txid = graph.txid();
    assert!(put(&mut graph, "live", 1, &data, "disk-0000").is_err());
    assert_eq!(graph.txid(), txid);
    graph.audit().unwrap();
}

fn layout_for(devices: &[&str], k: usize, m: usize) -> super::super::objects::ObjectLayout {
    super::super::objects::ObjectLayout {
        data_shards: k,
        parity_shards: m,
        devices: devices.iter().map(|d| (*d).to_string()).collect(),
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    }
}

#[test]
fn plaintext_conversion_rewrites_every_object_and_resumes_after_interruption() {
    use super::super::objects::ManagedObjectGraph;
    let (_dir, backend, arenas, regions) = fixture_managed(2, 64);
    let mut graph = ManagedObjectGraph::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions.clone(),
    )
    .unwrap();
    // Keys must be distinct: `key(index)` is a 4 KiB block offset.
    let payloads = (0..6).map(|i| vec![i as u8; 4096]).collect::<Vec<_>>();
    let plain = layout_for(&["disk-0000"], 1, 0);
    for (i, payload) in payloads.iter().enumerate() {
        graph
            .write_plain("live", key(i as u64), payload, &plain)
            .unwrap();
    }
    graph.audit().unwrap();
    let layout = layout_for(&["disk-0000", "disk-0001"], 2, 0);
    // Interrupt: register the epoch and run only one sweep page.
    let epoch = graph.enable_encryption("convert-passphrase").unwrap();
    assert_eq!(epoch, 1);
    graph.start_rekey(layout.clone()).unwrap();
    let (partial, _) = graph.scrub_step(2).unwrap();
    assert!(!partial.complete);
    assert!(partial.rekeyed > 0);
    let cursor = partial.after;
    drop(graph);
    // Resume on a reopened handle; the durable cursor must not restart.
    let mut graph = ManagedObjectGraph::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    // The key registry survives reopen but the passphrase does not, so the
    // sweep must refuse to continue until the epoch is unlocked again.
    assert!(graph.scrub_progress().unwrap().is_some_and(|p| !p.complete));
    graph.unlock_epoch(1, "convert-passphrase").unwrap();
    let report = graph.convert_with_layout(1, layout).unwrap();
    assert_eq!(report.epoch, 1);
    assert_eq!(report.failures, 0);
    // `report` continues the same durable sweep, so its counters are
    // cumulative: every object was rewritten exactly once across both passes.
    assert_eq!(report.rekeyed, 6);
    assert_eq!(report.scanned, 6);
    assert!(graph.scrub_progress().unwrap().unwrap().complete);
    assert!(graph.scrub_progress().unwrap().unwrap().after >= cursor);
    // Every object reads back under the new epoch.
    for (i, payload) in payloads.iter().enumerate() {
        assert_eq!(
            graph.read_plain("live", key(i as u64)).unwrap().unwrap(),
            *payload
        );
    }
    graph.audit().unwrap();
}

#[test]
fn managed_namespace_quota_is_exact_across_hardlinks_moves_and_snapshots() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let sub = fs
        .create("live", a, b"sub", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let file = fs
        .create("live", sub, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"123456", &layout).unwrap();
    fs.link("live", file, a, b"alias").unwrap();
    fs.set_directory_quota("live", 1, Some(12)).unwrap();
    fs.set_directory_quota("live", a, Some(10)).unwrap();
    fs.set_directory_quota("live", b, Some(5)).unwrap();
    assert_eq!(fs.directory_quota("live", 1).unwrap(), (Some(12), 6));
    assert_eq!(fs.directory_quota("live", a).unwrap(), (Some(10), 6));
    let before = fs.txid();
    assert!(matches!(
        fs.rename("live", a, b"sub", b, b"sub"),
        Err(ArgosError::QuotaExceeded { .. })
    ));
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.lookup("live", a, b"sub").unwrap(), Some(sub));
    fs.set_directory_quota("live", b, Some(8)).unwrap();
    fs.rename("live", a, b"sub", b, b"sub").unwrap();
    assert_eq!(fs.directory_quota("live", 1).unwrap().1, 6);
    assert_eq!(fs.directory_quota("live", a).unwrap().1, 6);
    assert_eq!(fs.directory_quota("live", b).unwrap().1, 6);
    fs.fork_view("live", "saved", false).unwrap();
    let before = fs.txid();
    assert!(matches!(
        fs.write_at("live", file, 8, b"bad", &layout),
        Err(ArgosError::QuotaExceeded { .. })
    ));
    assert_eq!(fs.txid(), before);
    fs.truncate("live", file, 3, &layout).unwrap();
    assert_eq!(fs.directory_quota("live", 1).unwrap().1, 3);
    assert_eq!(fs.directory_quota("live", a).unwrap().1, 3);
    assert_eq!(fs.directory_quota("live", b).unwrap().1, 3);
    assert_eq!(fs.directory_quota("saved", b).unwrap().1, 6);
    fs.unlink("live", a, b"alias").unwrap();
    assert_eq!(fs.directory_quota("live", a).unwrap().1, 0);
    fs.unlink_preserving("live", sub, b"file").unwrap();
    assert_eq!(fs.directory_quota("live", 1).unwrap().1, 0);
    assert_eq!(fs.directory_quota("live", b).unwrap().1, 0);
    fs.write_at("live", file, 3, b"unlinked", &layout).unwrap();
    fs.reap_orphan("live", file).unwrap();
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.rollback("live", "saved").unwrap();
    assert_eq!(fs.directory_quota("live", a).unwrap().1, 6);
    fs.set_directory_quota("live", a, None).unwrap();
    assert_eq!(fs.directory_quota("live", a).unwrap(), (None, 0));
    fs.audit().unwrap();
}

#[test]
fn managed_returning_metadata_member_is_repaired_before_payload_allocation() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 256);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = layout_for(&["disk-0000", "disk-0001", "disk-0002"], 2, 1);
    let file = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"original", &layout).unwrap();
    let before = fs.txid();
    faults
        .failures
        .lock()
        .insert("disk-0001".into(), Phase::Root);
    let dir = fs
        .create("live", 1, b"new-dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    assert!(fs.txid() > before);
    assert_eq!(fs.metadata_replica_health().current, 2);
    let acknowledged = fs.txid();
    assert!(fs
        .write_at("live", file, 0, b"unpublished", &layout)
        .is_err());
    assert_eq!(fs.txid(), acknowledged);
    assert_eq!(fs.read_at("live", file, 0, 32).unwrap(), b"original");
    faults.failures.lock().clear();
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(faults.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    for (_, res) in fs.repair_metadata_members().unwrap() {
        res.unwrap();
    }
    fs.write_at("live", file, 0, b"restored", &layout).unwrap();
    assert_eq!(fs.metadata_replica_health().certified, 3);
    fs.audit().unwrap();
    fs.sync().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.lookup("live", 1, b"new-dir").unwrap(), Some(dir));
    assert_eq!(fs.read_at("live", file, 0, 32).unwrap(), b"restored");
    fs.audit().unwrap();
}

#[test]
fn managed_parallel_payload_batch_failure_does_not_publish() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"old", &layout).unwrap();
    let before = fs.txid();
    let capacity_before = serde_json::to_value(fs.capacity_usage().unwrap()).unwrap();
    faults
        .failures
        .lock()
        .insert("disk-0001".into(), Phase::Body);
    assert!(fs
        .write_at("live", file, 0, &vec![8; 65540], &layout)
        .is_err());
    drop(fs);
    faults.failures.lock().clear();
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.txid(), before);
    assert_eq!(
        serde_json::to_value(fs.capacity_usage().unwrap()).unwrap(),
        capacity_before
    );
    assert_eq!(fs.read_at("live", file, 0, 20).unwrap(), b"old");
    fs.audit().unwrap();
}

#[test]
#[ignore = "bounded randomized managed namespace fault workload"]
fn managed_randomized_snapshot_fault_recovery_workload() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Model {
        live: Vec<u8>,
        views: BTreeMap<String, Vec<u8>>,
    }
    fn matches_model(fs: &ManagedFilesystem, file: u64, model: &Model) -> bool {
        if fs.read_at("live", file, 0, 16384).ok().as_ref() != Some(&model.live) {
            return false;
        }
        for i in 0..4 {
            let name = format!("snap-{i}");
            match model.views.get(&name) {
                Some(expected) => {
                    if fs.read_at(&name, file, 0, 16384).ok().as_ref() != Some(expected) {
                        return false;
                    }
                }
                None => {
                    if !matches!(fs.stat(&name, file), Err(ArgosError::NotFound(_))) {
                        return false;
                    }
                }
            }
        }
        true
    }
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    fs.set_metadata_cache_budget(1024 * 1024);
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let mut model = Model {
        live: Vec::new(),
        views: BTreeMap::new(),
    };
    let steps = std::env::var("ARGOSFS_MANAGED_ATEST_STEPS")
        .ok()
        .map(|s| s.parse::<usize>().expect("invalid managed atest steps"))
        .unwrap_or(512);
    assert!((1..=1_000_000).contains(&steps));
    let seed = std::env::var("ARGOSFS_MANAGED_ATEST_SEED")
        .ok()
        .map(|s| s.parse::<u64>().expect("invalid managed atest seed"))
        .unwrap_or(0x83a91ef207d2c649u64);
    assert_ne!(seed, 0);
    let mut random = seed;
    let mut next = || {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random
    };
    let mut injections = 0;
    let mut ambiguous = 0;
    for step in 0..steps {
        let op = next() % 8;
        let name = format!("snap-{}", next() % 4);
        let mut candidate = model.clone();
        let phase = match next() % 9 {
            0 => Some(Phase::Body),
            1 => Some(Phase::Root),
            2 => Some(Phase::Certificate),
            _ => None,
        };
        let inject = phase.is_some() && op != 7;
        if let Some(phase) = phase.filter(|_| inject) {
            let count = if next() % 3 == 0 { 1 } else { 3 };
            *faults.failures.lock() = arenas
                .iter()
                .take(count)
                .map(|a| (a.disk_id.clone(), phase))
                .collect();
            injections += count;
        }
        let result = match op {
            0..=2 => {
                let offset = (next() % 8192) as usize;
                let size = (next() % 128 + 1) as usize;
                let data = (0..size).map(|_| next() as u8).collect::<Vec<_>>();
                candidate
                    .live
                    .resize(candidate.live.len().max(offset + size), 0);
                candidate.live[offset..offset + size].copy_from_slice(&data);
                fs.write_at("live", file, offset as u64, &data, &layout)
                    .map(|_| ())
            }
            3 => {
                let size = (next() % 8192) as usize;
                candidate.live.resize(size, 0);
                fs.truncate("live", file, size as u64, &layout)
            }
            4 if !model.views.contains_key(&name) => {
                candidate.views.insert(name.clone(), model.live.clone());
                fs.fork_view("live", &name, false).map(|_| ())
            }
            5 if model.views.contains_key(&name) => {
                candidate.views.remove(&name);
                fs.delete_view(&name)
            }
            6 if model.views.contains_key(&name) => {
                candidate.live = model.views[&name].clone();
                fs.rollback("live", &name)
            }
            _ => Ok(()),
        };
        faults.failures.lock().clear();
        let reopen = inject || step % 17 == 0 || result.is_err();
        if reopen {
            drop(fs);
            fs = ManagedFilesystem::open(open_tree(faults.clone(), POOL, arenas.clone()).unwrap())
                .unwrap();
            fs.set_metadata_cache_budget(1024 * 1024);
            for (_, repair) in fs.repair_metadata_members().unwrap() {
                repair.unwrap();
            }
        }
        if result.is_ok() {
            assert!(
                matches_model(&fs, file, &candidate),
                "successful transaction differs from model at step {step}"
            );
            model = candidate;
        } else {
            ambiguous += 1;
            if matches_model(&fs, file, &candidate) {
                model = candidate;
            } else {
                assert!(
                    matches_model(&fs, file, &model),
                    "partial publication at step {step}: {result:?}"
                );
            }
        }
        // Retire unreachable graph edges between operations and verify
        // independently. GC is never counted as a user-visible mutation.
        fs.maintenance_step().unwrap();
        if step % 16 == 0 {
            fs.audit().unwrap_or_else(|err|panic!("audit at step {step}, op {op}, phase {phase:?}, injected={inject}, result={result:?}: {err}"));
        }
    }
    fs.audit().unwrap();
    assert!(matches_model(&fs, file, &model));
    eprintln!("managed randomized workload: {steps} steps, seed {seed}, {injections} configured member fault injections, {ambiguous} failed/ambiguous operations");
}

#[test]
fn managed_grouped_independent_writes_are_one_transaction_and_quota_atomic() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 256);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let before = fs.txid();
    fs.write_many("live", &[(a, 0, b"abc"), (b, 0, b"xyz")], &layout)
        .unwrap();
    assert_eq!(fs.txid(), before + 1);
    fs.fork_view("live", "saved", false).unwrap();
    fs.set_directory_quota("live", 1, Some(8)).unwrap();
    let before = fs.txid();
    assert!(matches!(
        fs.write_many("live", &[(a, 3, b"12"), (b, 3, b"34")], &layout),
        Err(ArgosError::QuotaExceeded { .. })
    ));
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.read_at("live", a, 0, 100).unwrap(), b"abc");
    assert_eq!(fs.read_at("live", b, 0, 100).unwrap(), b"xyz");
    fs.write_many("live", &[(a, 1, b"Q"), (b, 3, b"1")], &layout)
        .unwrap();
    assert_eq!(fs.directory_quota("live", 1).unwrap(), (Some(8), 7));
    assert_eq!(fs.read_at("live", a, 0, 100).unwrap(), b"aQc");
    assert_eq!(fs.read_at("saved", a, 0, 100).unwrap(), b"abc");
    let before = fs.txid();
    faults
        .failures
        .lock()
        .insert("disk-0000".into(), Phase::Body);
    assert!(fs
        .write_many("live", &[(a, 0, b"new"), (b, 0, b"next")], &layout)
        .is_err());
    faults.failures.lock().clear();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.read_at("live", a, 0, 100).unwrap(), b"aQc");
    assert_eq!(fs.read_at("live", b, 0, 100).unwrap(), b"xyz1");
    fs.audit().unwrap();
}

#[test]
fn managed_batch_create_discards_unpublished_roots_and_is_atomic() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let dir = fs
        .create("live", 1, b"dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    fs.set_directory_quota("live", dir, Some(1024)).unwrap();
    fs.fork_view("live", "before", false).unwrap();
    let before = fs.audit().unwrap().retired_edges;
    let txid = fs.txid();
    let names = (0..128)
        .map(|i| format!("file-{i:04}").into_bytes())
        .collect::<Vec<_>>();
    let ids = fs
        .create_empty_files("live", dir, &names, 0o600, 1000, 1000)
        .unwrap();
    assert_eq!(fs.txid(), txid + 1);
    assert_eq!(ids.len(), names.len());
    let after = fs.audit().unwrap();
    assert_eq!(
        after.retired_edges,
        before + 1,
        "only the base namespace root was ever published"
    );
    assert_eq!(fs.directory_quota("live", dir).unwrap(), (Some(1024), 0));
    assert_eq!(fs.lookup("before", dir, &names[0]).unwrap(), None);
    let txid = fs.txid();
    assert!(fs
        .create_empty_files(
            "live",
            dir,
            &[b"new".to_vec(), names[0].clone()],
            0o600,
            0,
            0
        )
        .is_err());
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.lookup("live", dir, b"new").unwrap(), None);
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    for (name, id) in names.iter().zip(ids) {
        assert_eq!(fs.lookup("live", dir, name).unwrap(), Some(id));
        assert_eq!(fs.stat("live", id).unwrap().uid, 1000);
    }
    fs.audit().unwrap();
}

#[test]
fn managed_sparse_accounting_and_seek_across_branches_snapshots_and_truncate() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let c = fs
        .create("live", 1, b"c", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    const B: u64 = 65536;
    fs.write_at("live", a, 0, b"a", &layout).unwrap();
    fs.write_at("live", c, 0, b"c", &layout).unwrap();
    // 40 mapped windows cross multiple block leaves; the 16-window
    // writes are bounded by the public compound write API.
    for i in 0..3 {
        let n = if i == 2 { 8 } else { 16 };
        fs.write_at(
            "live",
            b,
            (1 + i * 16) * B,
            &vec![7; n * B as usize],
            &layout,
        )
        .unwrap();
    }
    fs.write_at("live", b, 43 * B + 7, b"x", &layout).unwrap();
    fs.truncate("live", b, 50 * B, &layout).unwrap();
    assert_eq!(fs.stat("live", a).unwrap().allocated_sectors, 1);
    assert_eq!(fs.stat("live", c).unwrap().allocated_sectors, 1);
    assert_eq!(fs.stat("live", b).unwrap().allocated_sectors, 40 * 128 + 1);
    assert_eq!(
        fs.seek_data_or_hole("live", b, 0, libc::SEEK_DATA).unwrap(),
        B
    );
    assert_eq!(
        fs.seek_data_or_hole("live", b, 0, libc::SEEK_HOLE).unwrap(),
        0
    );
    assert_eq!(
        fs.seek_data_or_hole("live", b, B + 123, libc::SEEK_HOLE)
            .unwrap(),
        41 * B
    );
    assert_eq!(
        fs.seek_data_or_hole("live", b, 41 * B, libc::SEEK_DATA)
            .unwrap(),
        43 * B
    );
    assert_eq!(
        fs.seek_data_or_hole("live", b, 43 * B, libc::SEEK_HOLE)
            .unwrap(),
        43 * B + 8
    );
    assert!(matches!(
        fs.seek_data_or_hole("live", b, 44 * B, libc::SEEK_DATA),
        Err(ArgosError::NoData(_))
    ));
    assert!(matches!(
        fs.seek_data_or_hole("live", b, 50 * B, libc::SEEK_HOLE),
        Err(ArgosError::NoData(_))
    ));
    fs.fork_view("live", "saved", false).unwrap();
    fs.truncate("live", b, 3 * B + 1, &layout).unwrap();
    assert_eq!(fs.stat("live", b).unwrap().allocated_sectors, 2 * 128 + 1);
    assert_eq!(
        fs.seek_data_or_hole("live", b, B, libc::SEEK_HOLE).unwrap(),
        3 * B + 1
    );
    assert_eq!(fs.stat("saved", b).unwrap().allocated_sectors, 40 * 128 + 1);
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.stat("saved", b).unwrap().allocated_sectors, 40 * 128 + 1);
    assert_eq!(
        fs.seek_data_or_hole("saved", b, B, libc::SEEK_HOLE)
            .unwrap(),
        41 * B
    );
    fs.audit().unwrap();
}

#[test]
fn managed_punch_hole_is_atomic_preserves_history_and_reclaims_full_windows() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    const B: usize = 65536;
    let data = vec![42; B * 6 + 9];
    fs.write_at("live", id, 0, &data, &layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    let before = fs.txid();
    faults
        .failures
        .lock()
        .insert("disk-0001".into(), Phase::Body);
    assert!(fs
        .punch_hole("live", id, 23, (B * 4 + 9) as u64, &layout)
        .is_err());
    faults.failures.lock().clear();
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(faults.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.read_at("live", id, 0, data.len()).unwrap(), data);
    let end = B * 4 + 32;
    fs.punch_hole("live", id, 23, (end - 23) as u64, &layout)
        .unwrap();
    let mut expected = data.clone();
    expected[23..end].fill(0);
    assert_eq!(fs.stat("live", id).unwrap().size, data.len() as u64);
    assert_eq!(fs.read_at("live", id, 0, data.len()).unwrap(), expected);
    assert_eq!(
        fs.stat("live", id).unwrap().allocated_sectors,
        1 + 2 * 128 + 1
    );
    assert_eq!(
        fs.seek_data_or_hole("live", id, 0, libc::SEEK_HOLE)
            .unwrap(),
        23
    );
    assert_eq!(
        fs.seek_data_or_hole("live", id, 23, libc::SEEK_DATA)
            .unwrap(),
        4 * B as u64
    );
    assert_eq!(fs.read_at("saved", id, 0, data.len()).unwrap(), data);
    fs.punch_hole("live", id, 0, data.len() as u64, &layout)
        .unwrap();
    assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 0);
    assert_eq!(
        fs.read_at("live", id, 0, data.len()).unwrap(),
        vec![0; data.len()]
    );
    assert!(matches!(
        fs.seek_data_or_hole("live", id, 0, libc::SEEK_DATA),
        Err(ArgosError::NoData(_))
    ));
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("saved", id, 0, data.len()).unwrap(), data);
    assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 0);
    fs.audit().unwrap();
}

#[test]
fn managed_deferred_namespace_visible_then_certified_and_reopened() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 512);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::None,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    let before = fs.txid();
    fs.set_deferred_metadata(true).unwrap();
    let dir = fs
        .create("live", 1, b"dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let file = fs
        .create("live", dir, b"file", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"first", &layout).unwrap();
    fs.write_at("live", file, 5, b"second", &layout).unwrap();
    assert_eq!(fs.read_at("live", file, 0, 11).unwrap(), b"firstsecond");
    assert_eq!(fs.lookup("live", dir, b"file").unwrap(), Some(file));
    assert_eq!(fs.txid(), before);
    assert!(fs.has_pending_metadata());
    fs.sync().unwrap();
    assert_eq!(fs.txid(), before + 1);
    fs.audit().unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.write_at("live", file, 0, b"other", &layout).unwrap();
    fs.sync().unwrap();
    assert_eq!(fs.read_at("saved", file, 0, 11).unwrap(), b"firstsecond");
    fs.audit().unwrap();
    drop(fs);
    let mut fs =
        ManagedFilesystem::open(open_tree(backend.clone(), POOL, arenas.clone()).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", file, 0, 11).unwrap(), b"othersecond");
    assert_eq!(fs.read_at("saved", file, 0, 11).unwrap(), b"firstsecond");
    fs.audit().unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let gone = fs
        .create(
            "live",
            dir,
            b"uncommitted",
            NamespaceKind::File,
            0o600,
            0,
            0,
        )
        .unwrap();
    assert_eq!(fs.lookup("live", dir, b"uncommitted").unwrap(), Some(gone));
    // Drop without sync models process loss before root publication.
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.lookup("live", dir, b"uncommitted").unwrap(), None);
    fs.audit().unwrap();
    assert!(!fs.strict_durability().unwrap());
    fs.set_strict_durability(true).unwrap();
    assert!(fs.strict_durability().unwrap());
}

#[test]
fn managed_deferred_payload_corruption_fences_before_metadata_publication() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use crate::types::ShardLocation;
    let (_dir, backend, arenas, regions) = fixture_managed(1, 512);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"payload", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"durable old", &layout)
        .unwrap();
    fs.sync().unwrap();
    let before = fs.txid();
    fs.set_deferred_metadata(true).unwrap();
    fs.write_at("live", file, 0, b"new payload", &layout)
        .unwrap();
    assert_eq!(fs.read_at("live", file, 0, 11).unwrap(), b"new payload");
    assert_eq!(fs.txid(), before);
    let object = fs.file_object("live", file, 0).unwrap().unwrap();
    let Some(ShardLocation::RawExtent(extent)) = &object.placement.encoding.shards[0].location
    else {
        panic!("missing extent")
    };
    flip_stored_bit(backend.as_ref(), &extent.disk_id, extent.offset);
    assert!(matches!(fs.sync(), Err(ArgosError::Checksum(_))));
    assert_eq!(fs.txid(), before);
    assert!(fs.configuration_fenced());
    assert!(fs.sync().is_err());
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", file, 0, 11).unwrap(), b"durable old");
    fs.audit().unwrap();
}

#[test]
fn managed_background_verification_defers_detection_and_recent_sweep_repairs() {
    use super::super::objects::{
        ManagedFilesystem, NamespaceKind, ObjectLayout, WriteVerification,
    };
    use crate::types::ShardLocation;
    let (_dir, backend, arenas, regions) = fixture_managed(2, 512);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::None,
        compression_level: 3,
        tier: StorageTier::Warm,
    };
    fs.set_deferred_metadata(true).unwrap();
    fs.set_write_verification(WriteVerification::Background);
    let file = fs
        .create("live", 1, b"payload", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"durable payload", &layout)
        .unwrap();
    let object = fs.file_object("live", file, 0).unwrap().unwrap();
    let Some(ShardLocation::RawExtent(extent)) = &object.placement.encoding.shards[0].location
    else {
        panic!("missing extent")
    };
    flip_stored_bit(backend.as_ref(), &extent.disk_id, extent.offset);
    // Background policy publishes without a foreground payload readback; a
    // full verification policy would reject this corrupt shard during sync.
    fs.sync().unwrap();
    let high = fs.object_high_water().unwrap();
    let page = fs.verify_recent_page(Some(0), high, 8).unwrap();
    assert_eq!(page.damaged, 1);
    assert_eq!(page.repaired, 1);
    assert!(page.failures.is_empty());
    assert_eq!(fs.read_at("live", file, 0, 15).unwrap(), b"durable payload");
    fs.audit().unwrap();
}

#[test]
fn managed_aligned_encrypted_parity_preserves_snapshot_and_reopens() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let block_size = 256 * 1024;
    let mut fs = ManagedFilesystem::initialize_with_block_size(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
        block_size,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into(), "disk-0002".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    fs.add_key_epoch("parallel-test").unwrap();
    let ino = fs
        .create("live", 1, b"parallel", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let old: Vec<u8> = (0..4 * block_size)
        .map(|i| ((i / block_size * 17 + i % 251) % 256) as u8)
        .collect();
    let new: Vec<u8> = old.iter().map(|v| v.wrapping_add(53)).collect();
    let before = fs.txid();
    fs.write_at("live", ino, 0, &old, &layout).unwrap();
    assert_eq!(fs.txid(), before + 1);
    fs.fork_view("live", "saved", false).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let before = fs.txid();
    fs.write_at("live", ino, 0, &new, &layout).unwrap();
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.read_at("live", ino, 0, new.len()).unwrap(), new);
    assert_eq!(fs.read_at("saved", ino, 0, old.len()).unwrap(), old);
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.unlock_epoch(1, "parallel-test").unwrap();
    assert_eq!(fs.read_at("live", ino, 0, new.len()).unwrap(), new);
    assert_eq!(fs.read_at("saved", ino, 0, old.len()).unwrap(), old);
    fs.audit().unwrap();
}

#[test]
fn managed_private_block_reuse_and_read_hints_follow_exact_view() {
    use super::super::objects::{FileCreate, ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    fs.set_deferred_metadata(true).unwrap();
    let dir = fs
        .create("live", 1, b"dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let names: Vec<_> = (0..80).map(|i| format!("file-{i:03}")).collect();
    let requests: Vec<_> = names
        .iter()
        .map(|name| FileCreate {
            parent: dir,
            name: name.as_bytes(),
            mode: 0o600,
            umask: 0,
            uid: 0,
            gid: 0,
        })
        .collect();
    let ids = fs.create_files("live", &requests).unwrap();
    let payload = vec![17u8; 1024];
    for &id in &ids {
        fs.write_at("live", id, 0, &payload, &layout).unwrap();
    }
    fs.sync().unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    // Repeated lookups populate all namespace and block leaf hints.
    for _ in 0..2 {
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(
                fs.lookup("live", dir, names[i].as_bytes()).unwrap(),
                Some(id)
            );
            assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 2);
            assert_eq!(fs.read_at("live", id, 0, 1024).unwrap(), payload);
        }
    }
    // Replace mappings at both interior and boundary inodes; the private
    // block root may reuse its ID but not its old descriptor.
    let changed = vec![29u8; 1536];
    for &i in &[0, 15, 16, 31, 32, 47, 63, 79] {
        let id = ids[i];
        fs.write_at("live", id, 0, &changed, &layout).unwrap();
        fs.truncate("live", id, 512, &layout).unwrap();
        assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 1);
        assert_eq!(fs.read_at("live", id, 0, 1024).unwrap(), changed[..512]);
        assert_eq!(fs.read_at("saved", id, 0, 1024).unwrap(), payload);
        assert_eq!(fs.stat("saved", id).unwrap().allocated_sectors, 2);
    }
    fs.rename("live", dir, names[31].as_bytes(), dir, b"renamed")
        .unwrap();
    assert_eq!(fs.lookup("live", dir, names[31].as_bytes()).unwrap(), None);
    assert_eq!(fs.lookup("live", dir, b"renamed").unwrap(), Some(ids[31]));
    assert_eq!(
        fs.lookup("saved", dir, names[31].as_bytes()).unwrap(),
        Some(ids[31])
    );
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    for &i in &[0, 15, 16, 31, 32, 47, 63, 79] {
        assert_eq!(fs.stat("live", ids[i]).unwrap().allocated_sectors, 1);
        assert_eq!(fs.stat("saved", ids[i]).unwrap().allocated_sectors, 2);
    }
    fs.audit().unwrap();
}

#[test]
fn managed_typed_inode_workset_merges_overwrites_and_respects_namespace_mutations() {
    use super::super::objects::{InodeUpdate, ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", ino, 0, b"certified", &layout).unwrap();
    fs.fork_view("live", "snapshot", false).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let before = fs.txid();
    for time in 1..5 {
        fs.write_at("live", ino, 0, b"unpublished", &layout)
            .unwrap();
        fs.update_inode(
            "live",
            ino,
            InodeUpdate {
                mode: None,
                owner: None,
                atime: None,
                mtime: Some(time),
                size: None,
            },
            &layout,
        )
        .unwrap();
        let node = fs.stat("live", ino).unwrap();
        assert_eq!(node.size, 11);
        assert_eq!(node.mtime_ns, time);
        assert_eq!(fs.read_at("live", ino, 0, 11).unwrap(), b"unpublished");
        assert_eq!(fs.read_at("snapshot", ino, 0, 11).unwrap(), b"certified");
        assert_eq!(fs.txid(), before);
    }
    fs.rename("live", 1, b"file", 1, b"renamed").unwrap();
    assert_eq!(fs.lookup("live", 1, b"renamed").unwrap(), Some(ino));
    assert_eq!(fs.stat("live", ino).unwrap().mtime_ns, 4);
    fs.sync().unwrap();
    fs.audit().unwrap();
    fs.write_at("live", ino, 0, b"discard", &layout).unwrap();
    fs.unlink("live", 1, b"renamed").unwrap();
    assert_eq!(fs.lookup("live", 1, b"renamed").unwrap(), None);
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.lookup("live", 1, b"renamed").unwrap(), None);
    assert_eq!(fs.read_at("snapshot", ino, 0, 11).unwrap(), b"certified");
    fs.audit().unwrap();
}

#[test]
fn managed_typed_create_visible_rank_and_structural_mutation() {
    use super::super::objects::{FileCreate, ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let dir = fs
        .create("live", 1, b"dir", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let names: Vec<_> = (0..100).map(|n| format!("f{n:03}")).collect();
    for i in (0..100).step_by(2) {
        fs.create(
            "live",
            dir,
            names[i].as_bytes(),
            NamespaceKind::File,
            0o600,
            0,
            0,
        )
        .unwrap();
    }
    fs.fork_view("live", "saved", false).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let txid = fs.txid();
    let requests: Vec<_> = (1..100)
        .step_by(2)
        .rev()
        .map(|i| FileCreate {
            parent: dir,
            name: names[i].as_bytes(),
            mode: 0o600,
            umask: 0,
            uid: 0,
            gid: 0,
        })
        .collect();
    let ids = fs.create_files("live", &requests).unwrap();
    assert_eq!(fs.txid(), txid);
    assert!(fs.create_files("live", &requests[..1]).is_err());
    assert_eq!(fs.txid(), txid);
    for size in [1, 3, 17, 100] {
        let mut off = 0;
        while off < 100 {
            let (page, more) = fs.readdir_at("live", dir, off as u64, size).unwrap();
            let end = (off + size).min(100);
            assert_eq!(
                page.iter()
                    .map(|(name, _)| name.as_slice())
                    .collect::<Vec<_>>(),
                names[off..end]
                    .iter()
                    .map(|name| name.as_bytes())
                    .collect::<Vec<_>>()
            );
            assert_eq!(more, end < 100);
            off = end;
        }
    }
    let (page, more) = fs.readdir("live", dir, Some(b"f040"), 7).unwrap();
    assert_eq!(page[0].0, b"f041");
    assert_eq!(page[6].0, b"f047");
    assert!(more);
    assert!(fs.readdir_at("live", dir, 100, 4).unwrap().0.is_empty());
    assert_eq!(fs.readdir("saved", dir, None, 100).unwrap().0.len(), 50);
    let id = ids[0];
    fs.write_at("live", id, 0, b"typed", &layout).unwrap();
    assert_eq!(fs.read_at("live", id, 0, 5).unwrap(), b"typed");
    fs.rename("live", dir, b"f099", dir, b"renamed").unwrap();
    fs.unlink("live", dir, b"f001").unwrap();
    assert_eq!(fs.lookup("live", dir, b"renamed").unwrap(), Some(id));
    assert_eq!(fs.lookup("live", dir, b"f001").unwrap(), None);
    assert_eq!(fs.readdir("live", dir, None, 100).unwrap().0.len(), 99);
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", id, 0, 5).unwrap(), b"typed");
    assert_eq!(fs.readdir("live", dir, None, 100).unwrap().0.len(), 99);
    assert_eq!(fs.readdir("saved", dir, None, 100).unwrap().0.len(), 50);
    fs.audit().unwrap();
}

#[test]
fn managed_deferred_append_mapping_visibility_and_ownership() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"append", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs.block_size();
    fs.write_at("live", id, 0, &vec![1; b as usize], &layout)
        .unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let before = fs.txid();
    fs.write_at("live", id, b, &vec![2; b as usize], &layout)
        .unwrap();
    fs.write_at("live", id, 3 * b, b"abc", &layout).unwrap();
    assert_eq!(fs.txid(), before);
    assert_eq!(
        fs.stat("live", id).unwrap().allocated_sectors,
        2 * b / 512 + 1
    );
    assert_eq!(fs.read_at("live", id, b, 8).unwrap(), vec![2; 8]);
    assert_eq!(fs.read_at("live", id, 3 * b, 3).unwrap(), b"abc");
    assert_eq!(
        fs.seek_data_or_hole("live", id, 0, libc::SEEK_HOLE)
            .unwrap(),
        2 * b
    );
    assert_eq!(
        fs.seek_data_or_hole("live", id, 2 * b, libc::SEEK_DATA)
            .unwrap(),
        3 * b
    );
    assert_eq!(
        fs.seek_data_or_hole("live", id, 3 * b, libc::SEEK_HOLE)
            .unwrap(),
        3 * b + 3
    );
    assert_eq!(fs.stat("saved", id).unwrap().size, b);
    // An overwrite consumes the staged edges in the same edit; the
    // previous certified snapshot is not modified.
    fs.write_at("live", id, b + 4, b"XYZ", &layout).unwrap();
    assert_eq!(
        fs.read_at("live", id, b, 8).unwrap(),
        b"\x02\x02\x02\x02XYZ\x02"
    );
    fs.write_at("live", id, 4 * b, b"tail", &layout).unwrap();
    fs.punch_hole("live", id, 3 * b, b, &layout).unwrap();
    assert_eq!(
        fs.seek_data_or_hole("live", id, 2 * b, libc::SEEK_DATA)
            .unwrap(),
        4 * b
    );
    fs.truncate("live", id, 2 * b, &layout).unwrap();
    assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 2 * b / 512);
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.stat("live", id).unwrap().size, 2 * b);
    assert_eq!(fs.read_at("live", id, b + 4, 3).unwrap(), b"XYZ");
    assert_eq!(fs.read_at("saved", id, 0, 8).unwrap(), vec![1; 8]);
    fs.audit().unwrap();
}

#[test]
fn managed_sequential_read_prefetches_next_blocks_into_cache() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        8 * 1024 * 1024,
        0,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"sequential", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 8).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    assert_eq!(fs.read_at("live", ino, 0, block).unwrap(), payload[..block]);
    assert_eq!(
        fs.read_at("live", ino, block as u64, block).unwrap(),
        payload[block..block * 2]
    );
    // The second sequential read triggered readahead for the following blocks.
    assert_eq!(
        fs.read_at("live", ino, 2 * block as u64, block).unwrap(),
        payload[block * 2..block * 3]
    );
    let stats = fs.block_cache_stats().unwrap();
    assert!(
        stats["memory_items"].as_u64().unwrap() >= 8,
        "readahead should populate the decoded block cache: {stats:?}"
    );
}

#[test]
fn managed_random_reads_do_not_prefetch_other_blocks() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        8 * 1024 * 1024,
        0,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"random", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 16).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    for index in [12usize, 7, 2, 14, 5, 1] {
        assert_eq!(
            fs.read_at("live", ino, (index * block) as u64, block)
                .unwrap(),
            payload[index * block..(index + 1) * block]
        );
    }
    let stats = fs.block_cache_stats().unwrap();
    assert_eq!(
        stats["memory_items"].as_u64().unwrap(),
        6,
        "random reads must not prefetch other blocks: {stats:?}"
    );
}

#[test]
fn managed_forward_strided_reads_start_readahead() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        8 * 1024 * 1024,
        0,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"strided", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 32).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    for index in [0usize, 2, 4, 6] {
        let offset = (index * block) as u64;
        assert_eq!(
            fs.read_at("live", ino, offset, 4096).unwrap(),
            payload[index * block..index * block + 4096]
        );
    }
    let stats = fs.block_cache_stats().unwrap();
    assert!(
        stats["memory_items"].as_u64().unwrap() > 4,
        "forward-strided reads should trigger a bounded prefetch: {stats:?}"
    );
    let offset = (8 * block + 100) as u64;
    assert_eq!(
        fs.read_at("live", ino, offset, 128).unwrap(),
        payload[8 * block + 100..8 * block + 228]
    );
}

#[test]
fn managed_batch_prefetch_populates_volatile_cache_and_promotes_on_read() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        8 * 1024 * 1024,
        0,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"prefetch", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 16).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    fs.prefetch_at("live", ino, 0, (block * 8) as u64).unwrap();
    let stats = fs.block_cache_stats().unwrap();
    assert_eq!(
        stats["prefetch_bytes"].as_u64().unwrap(),
        (block * 8) as u64
    );
    assert_eq!(stats["memory_items"].as_u64().unwrap(), 0);
    assert_eq!(
        fs.read_at("live", ino, (block * 3) as u64, block).unwrap(),
        payload[block * 3..block * 4]
    );
    let stats = fs.block_cache_stats().unwrap();
    assert_eq!(stats["prefetch_hits"].as_u64().unwrap(), 1);
    assert_eq!(
        stats["prefetch_bytes"].as_u64().unwrap(),
        (block * 7) as u64
    );
    assert_eq!(stats["memory_items"].as_u64().unwrap(), 1);
    assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
}

#[test]
fn managed_read_after_overwrite_discards_stale_prefetched_block() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        8 * 1024 * 1024,
        0,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"overwrite", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 8).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    fs.prefetch_at("live", ino, 0, payload.len() as u64)
        .unwrap();
    assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
    let replacement = vec![0x5a; block];
    fs.write_at("live", ino, (2 * block) as u64, &replacement, &layout)
        .unwrap();
    assert_eq!(
        fs.read_at("live", ino, (2 * block) as u64, block).unwrap(),
        replacement
    );
    assert_eq!(
        fs.read_at("live", ino, (3 * block) as u64, block).unwrap(),
        payload[3 * block..4 * block]
    );
}

#[test]
fn managed_demand_probes_each_plaintext_block_once_including_short_blocks() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"short", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let block = fs.block_size() as usize;
    let mut data = vec![0x75; block + 17];
    fs.write_at("live", ino, 0, &data, &layout).unwrap();
    data.resize(3 * block, 0);
    fs.truncate("live", ino, data.len() as u64, &layout)
        .unwrap();
    let cache = Arc::new(crate::cache::BlockCache::new(
        dir.path().join("cache"),
        4 * block,
        0,
    ));
    fs.set_block_cache(cache.clone());
    assert_eq!(fs.read_at_demand("live", ino, 0, data.len()).unwrap(), data);
    assert_eq!(cache.stats()["misses"], 2);
    assert_eq!(
        fs.read_at_demand("live", ino, 9, data.len()).unwrap(),
        data[9..]
    );
    assert_eq!(
        fs.read_at_demand("live", ino, (block + 18) as u64, 32)
            .unwrap(),
        vec![0; 32]
    );
    assert_eq!(cache.stats()["misses"], 2);
    assert_eq!(cache.stats()["hits"], 3);
}

#[test]
fn managed_repeated_reads_are_served_from_block_cache() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 4096);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    fs.set_block_cache(std::sync::Arc::new(crate::cache::BlockCache::new(
        cache_dir.path(),
        0,
        1024 * 1024,
    )));
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"repeated", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..block * 8).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    for _ in 0..3 {
        assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
    }
    let stats = fs.block_cache_stats().unwrap();
    assert!(
        stats["l2_hits"].as_u64().unwrap() > 0,
        "repeated reads should use the block cache: {stats:?}"
    );
}

#[test]
fn managed_parallel_encode_preserves_every_block_in_order() {
    // A batch of blocks is encoded concurrently and then staged in order.
    // Getting the completion accounting wrong would let the ordered pass run
    // before every block is encoded, so this covers a large multi-block write
    // and checks each block against the bytes that were written to it.
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 8192);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"parallel", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    // Enough blocks that the batch spans every encode worker.
    let blocks = 40usize;
    let payload: Vec<u8> = (0..blocks * block).map(|i| (i % 251) as u8).collect();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
    // Every block must map to its own object, in offset order.
    for index in 0..blocks {
        let object = fs
            .file_object("live", ino, (index * block) as u64)
            .unwrap()
            .expect("mapped block");
        assert_eq!(object.length as usize, block);
        let slice = &payload[index * block..(index + 1) * block];
        assert_eq!(object.digest, crate::util::digest_hex(slice));
    }
    fs.sync().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
    fs.audit().unwrap();
}

#[test]
fn managed_native_blocks_rotate_shard_devices_in_groups() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let devices = [
        "disk-0000",
        "disk-0001",
        "disk-0002",
        "disk-0003",
        "disk-0004",
    ];
    let (_dir, backend, arenas, regions) = fixture_managed(devices.len(), 2048);
    let mut fs = ManagedFilesystem::initialize_with_block_size(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
        4096,
    )
    .unwrap();
    let block = fs.block_size() as usize;
    let layout = ObjectLayout {
        data_shards: 3,
        parity_shards: 2,
        devices: devices.iter().map(|d| (*d).into()).collect(),
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"rotated", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let blocks = 6 * 64usize;
    let payload: Vec<u8> = (0..blocks * block).map(|i| (i % 251) as u8).collect();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    assert_eq!(fs.read_at("live", ino, 0, payload.len()).unwrap(), payload);
    let stride = devices.len() as u64 + 1;
    let mut data_hits = std::collections::BTreeMap::<String, usize>::new();
    let mut parity_hits = std::collections::BTreeMap::<String, usize>::new();
    for index in 0..blocks {
        let object = fs
            .file_object("live", ino, (index * block) as u64)
            .unwrap()
            .expect("mapped rotated block");
        let rotation = ((object.id / (stride * 64)) % devices.len() as u64) as usize;
        assert_eq!(object.placement.encoding.shards.len(), devices.len());
        for (slot, shard) in object.placement.encoding.shards.iter().enumerate() {
            assert_eq!(shard.slot, slot);
            let expected = devices[(slot + rotation) % devices.len()];
            assert_eq!(shard.disk_id, expected);
            let Some(ShardLocation::RawExtent(extent)) = shard.location.as_ref() else {
                panic!("missing rotated shard extent");
            };
            assert_eq!(extent.disk_id, expected);
            let counts = if slot < layout.data_shards {
                &mut data_hits
            } else {
                &mut parity_hits
            };
            *counts.entry(expected.to_string()).or_default() += 1;
        }
    }
    assert_eq!(data_hits.len(), devices.len());
    assert_eq!(parity_hits.len(), devices.len());
    for device in devices {
        assert!(data_hits.get(device).is_some_and(|n| *n > 0));
        assert!(parity_hits.get(device).is_some_and(|n| *n > 0));
    }
    let original = fs.file_object("live", ino, 0).unwrap().unwrap();
    let before = original
        .placement
        .encoding
        .shards
        .iter()
        .map(|s| s.disk_id.clone())
        .collect::<Vec<_>>();
    fs.reencode_object(original.id, &layout).unwrap();
    let reencoded = fs.file_object("live", ino, 0).unwrap().unwrap();
    assert_eq!(reencoded.id, original.id);
    assert_eq!(
        reencoded
            .placement
            .encoding
            .shards
            .iter()
            .map(|s| s.disk_id.clone())
            .collect::<Vec<_>>(),
        before
    );
    fs.sync().unwrap();
    fs.audit().unwrap();
}

#[test]
fn managed_deferred_overwrites_bridge_canonical_holes_and_preserve_snapshot() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let id = fs
        .create("live", 1, b"hole", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs.block_size();
    fs.write_at("live", id, 0, &vec![1; b as usize], &layout)
        .unwrap();
    fs.write_at("live", id, 2 * b, &vec![3; b as usize], &layout)
        .unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    let before = fs.txid();
    fs.write_at("live", id, b, &vec![2; b as usize], &layout)
        .unwrap();
    for n in 4..8 {
        fs.write_at("live", id, b + 10, &[n; 8], &layout).unwrap();
        assert_eq!(fs.read_at("live", id, b + 10, 8).unwrap(), vec![n; 8]);
        assert_eq!(fs.stat("live", id).unwrap().allocated_sectors, 3 * b / 512);
        assert_eq!(
            fs.seek_data_or_hole("live", id, 0, libc::SEEK_HOLE)
                .unwrap(),
            3 * b
        );
        assert_eq!(
            fs.seek_data_or_hole("saved", id, 0, libc::SEEK_HOLE)
                .unwrap(),
            b
        );
        assert_eq!(fs.txid(), before);
    }
    fs.sync().unwrap();
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", id, b + 10, 8).unwrap(), vec![7; 8]);
    assert_eq!(fs.read_at("saved", id, b + 10, 8).unwrap(), vec![0; 8]);
    fs.audit().unwrap();
}

#[test]
fn managed_namespace_gc_consumes_mature_subtrees_without_requeue_amplification() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let names = (0..128)
        .map(|i| format!("file-{i:04}").into_bytes())
        .collect::<Vec<_>>();
    let ids = fs
        .create_empty_files("live", 1, &names, 0o600, 0, 0)
        .unwrap();
    for _ in 0..64 {
        if fs.maintenance_step().unwrap() == 0 {
            break;
        }
    }
    assert_eq!(fs.audit().unwrap().retired_edges, 0);
    fs.fork_view("live", "saved", false).unwrap();
    fs.create("live", 1, b"one", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.create("live", 1, b"two", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.rotate().unwrap();
    assert_eq!(fs.audit().unwrap().retired_edges, 2);
    assert_eq!(fs.collect_nodes(1).unwrap(), 1);
    assert_eq!(fs.audit().unwrap().retired_edges, 1);
    assert_eq!(fs.collect_nodes(1).unwrap(), 1);
    // The old collector published a separate retirement for every child of
    // this mature internal root, growing the queue instead of reclaiming it.
    assert_eq!(fs.audit().unwrap().retired_edges, 0);
    fs.sync().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    for (name, id) in names.iter().zip(ids) {
        assert_eq!(fs.lookup("live", 1, name).unwrap(), Some(id));
        assert_eq!(fs.lookup("saved", 1, name).unwrap(), Some(id));
    }
    assert!(fs.lookup("live", 1, b"two").unwrap().is_some());
    assert_eq!(fs.lookup("saved", 1, b"two").unwrap(), None);
    fs.audit().unwrap();
}

#[test]
fn managed_namespace_removal_can_use_metadata_reclamation_reserve() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind};
    for deferred in [false, true] {
        let (_dir, backend, arenas, regions) = fixture_managed(3, 1024);
        let mut fs = ManagedFilesystem::initialize(
            format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
            regions,
        )
        .unwrap();
        let mut layout = layout_for(&["disk-0000", "disk-0001", "disk-0002"], 2, 1);
        layout.compression = Compression::None;
        let scratch = fs
            .create("live", 1, b"scratch", NamespaceKind::Directory, 0o700, 0, 0)
            .unwrap();
        let filler = fs
            .create("live", 1, b"filler", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let usage = fs.capacity_usage().unwrap()[0].clone();
        let reserve = crate::storage::raw::paged_metadata::objects::block_tree_reclaim_reserve(
            usage.capacity,
        );
        // Consume all non-reserve data space so ordinary writes hit ENOSPC
        // while metadata deletions can still use the reclamation reserve.
        let chunk = vec![0x7a; 65536];
        let mut off = 0u64;
        let mut full = false;
        while off < usage.capacity * 4 {
            match fs.write_at("live", filler, off, &chunk, &layout) {
                Ok(_) => off += chunk.len() as u64,
                Err(ArgosError::DiskFull { .. }) => {
                    full = true;
                    break;
                }
                Err(error) => panic!("unexpected growth error: {error:?}"),
            }
        }
        assert!(
            full && reserve > 0,
            "fixture must reach the reclamation reserve"
        );
        assert!(!fs.configuration_fenced());
        assert_eq!(fs.lookup("live", 1, b"scratch").unwrap(), Some(scratch));
        fs.set_deferred_metadata(deferred).unwrap();
        fs.unlink("live", 1, b"scratch").unwrap();
        fs.sync().unwrap();
        assert_eq!(fs.lookup("live", 1, b"scratch").unwrap(), None);
        drop(fs);
        let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
        assert_eq!(fs.lookup("live", 1, b"scratch").unwrap(), None);
        fs.audit().unwrap();
    }
}

#[test]
fn managed_unpublished_payload_member_outage_preserves_accepted_work() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    for (deferred, raw_errno) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
        let faults = Arc::new(FaultBackend::new(backend));
        let mut fs = ManagedFilesystem::initialize(
            format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
            regions,
        )
        .unwrap();
        let layout = ObjectLayout {
            data_shards: 2,
            parity_shards: 1,
            devices: (0..3).map(|i| format!("disk-{i:04}")).collect(),
            compression: Compression::None,
            compression_level: 0,
            tier: StorageTier::Warm,
        };
        let file = fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let other = fs
            .create("live", 1, b"other", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        fs.write_at("live", file, 0, b"original", &layout).unwrap();
        fs.fork_view("live", "saved", false).unwrap();
        fs.set_deferred_metadata(deferred).unwrap();
        fs.write_at("live", other, 0, b"accepted", &layout).unwrap();
        let before = fs.txid();
        if raw_errno {
            faults.errno_offline.lock().insert("disk-0001".into());
        } else {
            *faults.payload_outage.lock() = Some(("disk-0001".into(), ARENA_LEN));
        }
        let err = fs
            .write_at("live", file, 0, b"rejected", &layout)
            .unwrap_err();
        assert!(matches!(err, ArgosError::DeviceFailed { .. }), "{err:?}");
        assert!(!fs.configuration_fenced());
        assert_eq!(fs.txid(), before);
        assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"original");
        assert_eq!(fs.read_at("live", other, 0, 8).unwrap(), b"accepted");
        *faults.payload_outage.lock() = None;
        faults.errno_offline.lock().clear();
        fs.write_at("live", file, 0, b"accepted", &layout).unwrap();
        fs.sync().unwrap();
        fs.audit().unwrap();
        drop(fs);
        let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
        assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"accepted");
        assert_eq!(fs.read_at("live", other, 0, 8).unwrap(), b"accepted");
        assert_eq!(fs.read_at("saved", file, 0, 8).unwrap(), b"original");
        fs.audit().unwrap();
    }
}

#[test]
fn managed_deferred_flush_outage_replays_private_payloads_without_fencing_reads() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: (0..3).map(|i| format!("disk-{i:04}")).collect(),
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let other = fs
        .create("live", 1, b"other", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"original", &layout).unwrap();
    fs.set_deferred_metadata(true).unwrap();
    fs.set_write_verification(super::super::objects::WriteVerification::Background);
    fs.write_at("live", other, 0, b"accepted", &layout).unwrap();
    let before = fs.txid();
    let object = fs.file_object("live", other, 0).unwrap().unwrap();
    let shard = object
        .placement
        .encoding
        .shards
        .iter()
        .find(|s| s.disk_id == "disk-0001")
        .unwrap();
    let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
        panic!("missing extent")
    };
    // Buffered writes may be accepted before an EIO at flush, and the failed
    // writeback may lose the dirty bytes. Simulate that on the private extent.
    backend
        .write_at(&extent.disk_id, extent.offset, &vec![0; shard.size])
        .unwrap();
    faults.set_errno_offline("disk-0001", true);
    let err = fs.sync().unwrap_err();
    assert!(matches!(err, ArgosError::DeviceFailed { .. }), "{err:?}");
    assert!(!fs.configuration_fenced());
    assert_eq!(fs.txid(), before);
    assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"original");
    assert_eq!(fs.read_at("live", other, 0, 8).unwrap(), b"accepted");
    assert!(fs.sync().is_err());
    assert_eq!(fs.txid(), before);
    faults.set_errno_offline("disk-0001", false);
    fs.sync().unwrap();
    let mut recovered = vec![0; shard.size];
    backend
        .read_at(&extent.disk_id, extent.offset, &mut recovered)
        .unwrap();
    assert!(crate::util::digest_hex(&recovered) == shard.sha256);
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"original");
    assert_eq!(fs.read_at("live", other, 0, 8).unwrap(), b"accepted");
    fs.audit().unwrap();
}

#[test]
fn managed_payload_outage_does_not_mask_another_device_io_failure() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 2048);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: (0..3).map(|i| format!("disk-{i:04}")).collect(),
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"original", &layout).unwrap();
    let before = fs.txid();
    *faults.payload_outage.lock() = Some(("disk-0000".into(), ARENA_LEN));
    faults
        .failures
        .lock()
        .insert("disk-0002".into(), Phase::Body);
    let err = fs
        .write_at("live", file, 0, b"rejected", &layout)
        .unwrap_err();
    assert!(matches!(err, ArgosError::Io(_)), "{err:?}");
    assert!(fs.configuration_fenced());
    assert_eq!(fs.txid(), before);
    drop(fs);
    *faults.payload_outage.lock() = None;
    faults.failures.lock().clear();
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", file, 0, 8).unwrap(), b"original");
    fs.audit().unwrap();
}

#[test]
fn managed_file_clone_shares_sparse_objects_and_isolates_writes() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    for deferred in [false, true] {
        let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
        let mut fs = ManagedFilesystem::initialize(
            format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
            regions,
        )
        .unwrap();
        fs.set_deferred_metadata(deferred).unwrap();
        let layout = ObjectLayout {
            data_shards: 1,
            parity_shards: 0,
            devices: vec!["disk-0000".into()],
            compression: Compression::None,
            compression_level: 0,
            tier: StorageTier::Warm,
        };
        let src = fs
            .create("live", 1, b"src", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let dst = fs
            .create("live", 1, b"dst", NamespaceKind::File, 0o6755, 0, 0)
            .unwrap();
        let block = fs.block_size();
        let first = vec![0x55; block as usize];
        fs.write_at("live", src, 0, &first, &layout).unwrap();
        fs.write_at("live", src, 2 * block, b"tail", &layout)
            .unwrap();
        fs.write_at("live", dst, block, &first, &layout).unwrap();
        assert_eq!(
            fs.clone_aligned_range("live", (src, 0), (dst, 0), 3 * block, &layout)
                .unwrap(),
            Some((2 * block + 4) as usize)
        );
        for offset in [0, 2 * block] {
            assert_eq!(
                fs.file_object("live", src, offset).unwrap().unwrap().id,
                fs.file_object("live", dst, offset).unwrap().unwrap().id
            );
        }
        assert!(fs.file_object("live", dst, block).unwrap().is_none());
        assert_eq!(fs.stat("live", dst).unwrap().size, 2 * block + 4);
        assert_eq!(fs.read_at("live", dst, block, 8).unwrap(), vec![0; 8]);
        assert_eq!(fs.read_at("live", dst, 2 * block, 8).unwrap(), b"tail");
        fs.sync().unwrap();
        fs.fork_view("live", "saved", false).unwrap();
        fs.write_at("live", dst, 0, b"new", &layout).unwrap();
        assert_eq!(fs.read_at("live", src, 0, 3).unwrap(), b"UUU");
        assert_eq!(fs.read_at("live", dst, 0, 3).unwrap(), b"new");
        assert_ne!(
            fs.file_object("live", src, 0).unwrap().unwrap().id,
            fs.file_object("live", dst, 0).unwrap().unwrap().id
        );
        fs.unlink("live", 1, b"src").unwrap();
        fs.sync().unwrap();
        fs.audit().unwrap();
        drop(fs);
        let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
        assert_eq!(fs.read_at("live", dst, 2 * block, 4).unwrap(), b"tail");
        assert_eq!(fs.read_at("saved", src, 0, 3).unwrap(), b"UUU");
        fs.audit().unwrap();
    }
}

#[test]
fn managed_background_dedup_is_bounded_and_preserves_inode_metadata() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 1, 2)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o644, 3, 4)
        .unwrap();
    let c = fs
        .create("live", 1, b"c", NamespaceKind::File, 0o600, 1, 2)
        .unwrap();
    let block = fs.block_size();
    let data = vec![0x42; block as usize];
    for ino in [a, b, c] {
        fs.write_at("live", ino, 0, &data, &layout).unwrap();
        fs.write_at(
            "live",
            ino,
            2 * block,
            if ino == c { b"diff" } else { b"same" },
            &layout,
        )
        .unwrap();
    }
    fs.sync().unwrap();
    fs.fork_view("live", "before-dedup", false).unwrap();
    let free_before = fs.capacity_usage().unwrap()[0].free;
    let old_duplicate = fs.file_object("live", b, 0).unwrap().unwrap().id;
    let before = fs.stat("live", b).unwrap();
    let id = |fs: &ManagedFilesystem, ino, offset| {
        fs.file_object("live", ino, offset).unwrap().unwrap().id
    };
    assert_ne!(id(&fs, a, 0), id(&fs, b, 0));
    assert_eq!(fs.deduplicate_files(1).unwrap(), block);
    assert_eq!(id(&fs, a, 0), id(&fs, b, 0));
    assert_ne!(id(&fs, a, 2 * block), id(&fs, b, 2 * block));
    assert_eq!(fs.deduplicate_files(1).unwrap(), 4);
    assert_eq!(id(&fs, a, 2 * block), id(&fs, b, 2 * block));
    assert_ne!(id(&fs, a, 0), id(&fs, c, 0));
    assert_eq!(fs.deduplicate_files(10).unwrap(), 0);
    let after = fs.stat("live", b).unwrap();
    assert_eq!(
        (
            before.mode,
            before.uid,
            before.gid,
            before.mtime_ns,
            before.ctime_ns,
            before.size
        ),
        (
            after.mode,
            after.uid,
            after.gid,
            after.mtime_ns,
            after.ctime_ns,
            after.size
        )
    );
    assert_eq!(
        fs.file_object("before-dedup", b, 0).unwrap().unwrap().id,
        old_duplicate
    );
    fs.delete_view("before-dedup").unwrap();
    for _ in 0..64 {
        fs.rotate().unwrap();
        fs.collect_nodes(128).unwrap();
        fs.collect_placements(32).unwrap();
        let audit = fs.audit().unwrap();
        if audit.retired_edges == 0 && audit.retired_placements == 0 {
            break;
        }
    }
    assert!(fs.capacity_usage().unwrap()[0].free >= free_before + block + BLOCK);
    fs.audit().unwrap();
    fs.write_at("live", a, 0, b"changed", &layout).unwrap();
    assert_eq!(fs.read_at("live", b, 0, 7).unwrap(), b"BBBBBBB");
    fs.sync().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", b, 2 * block, 4).unwrap(), b"same");
    fs.audit().unwrap();
}

#[test]
fn managed_file_clone_full_payload_space_is_safe() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 16);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let block = fs.block_size();
    let mut off = 0u64;
    let payload = vec![1; block as usize];
    while fs.write_at("live", a, off, &payload, &layout).is_ok() {
        off += block;
    }
    assert!(off >= block);
    fs.sync().unwrap();
    let free_before_clone = fs.capacity_usage().unwrap()[0].free;
    assert_eq!(
        fs.clone_aligned_range("live", (a, 0), (b, 0), block, &layout)
            .unwrap(),
        Some(block as usize)
    );
    fs.sync().unwrap();
    assert!(fs.capacity_usage().unwrap()[0].free <= free_before_clone);
    assert!(fs.write_at("live", b, 0, &payload, &layout).is_err());
    assert_eq!(fs.read_at("live", a, 0, 3).unwrap(), vec![1; 3]);
    assert_eq!(fs.read_at("live", b, 0, 3).unwrap(), vec![1; 3]);
    fs.unlink("live", 1, b"a").unwrap();
    fs.sync().unwrap();
    assert_eq!(fs.read_at("live", b, 0, 3).unwrap(), vec![1; 3]);
    fs.audit().unwrap();
}

#[test]
fn managed_file_clone_tier_migration_preserves_other_owner() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use crate::control::autopilot::{PlacementPolicy, TierPolicy};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 128);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", a, 0, b"same", &layout).unwrap();
    fs.clone_aligned_range("live", (a, 0), (b, 0), 4, &layout)
        .unwrap();
    fs.write_at("live", b, fs.block_size(), b"tail", &layout)
        .unwrap();
    fs.sync().unwrap();
    let old = fs.file_object("live", b, 0).unwrap().unwrap().id;
    let policy = TierPolicy {
        policies: PlacementPolicy {
            hot_max_bytes: Some(4),
            ..Default::default()
        },
        paths: Default::default(),
    };
    assert_eq!(fs.apply_tier_policy(&policy, &layout).unwrap().migrated, 1);
    let first = fs.file_object("live", a, 0).unwrap().unwrap();
    let second = fs.file_object("live", b, 0).unwrap().unwrap();
    assert_ne!(first.id, old);
    assert_eq!(second.id, old);
    assert_eq!(first.placement.encoding.storage_class, StorageTier::Hot);
    assert_eq!(second.placement.encoding.storage_class, StorageTier::Warm);
    assert_eq!(fs.read_at("live", a, 0, 4).unwrap(), b"same");
    assert_eq!(fs.read_at("live", b, 0, 4).unwrap(), b"same");
    fs.audit().unwrap();
}

#[test]
fn managed_online_dedup_resumes_in_small_steps_after_foreground_change() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout, OnlineDedup};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 256);
    let mut fs =
        ManagedFilesystem::initialize(format_tree(backend, POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let a = fs
        .create("live", 1, b"a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let b = fs
        .create("live", 1, b"b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let block = fs.block_size();
    let data = vec![7; (3 * block) as usize];
    for ino in [a, b] {
        fs.write_at("live", ino, 0, &data, &layout).unwrap();
    }
    fs.sync().unwrap();
    let mut scan = OnlineDedup::default();
    assert_eq!(fs.online_dedup_step(&mut scan, 1).unwrap(), (false, 0));
    assert_eq!(fs.online_dedup_step(&mut scan, 1).unwrap(), (false, block));
    fs.write_at("live", b, block, b"new", &layout).unwrap();
    fs.sync().unwrap();
    let mut shared = 0;
    for _ in 0..10 {
        let (done, bytes) = fs.online_dedup_step(&mut scan, 1).unwrap();
        assert!(bytes <= block);
        shared += bytes;
        if done {
            break;
        }
    }
    assert_eq!(shared, block);
    for at in [0, 2 * block] {
        assert_eq!(
            fs.file_object("live", a, at).unwrap().unwrap().id,
            fs.file_object("live", b, at).unwrap().unwrap().id
        );
    }
    assert_eq!(fs.read_at("live", b, block, 3).unwrap(), b"new");
    assert_eq!(fs.read_at("live", a, block, 3).unwrap(), vec![7; 3]);
    fs.audit().unwrap();
}

#[cfg(feature = "sha256-checksums")]
#[test]
fn managed_digest_upgrade_preserves_old_objects_and_encrypted_recovery() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    let (_dir, backend, arenas, regions) = fixture_managed(3, 128);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 1,
        devices: vec!["disk-0000".into(), "disk-0001".into()],
        compression: Compression::Lz4,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    fs.add_key_epoch("mixed-digest-test").unwrap();
    let old = fs
        .create("live", 1, b"old", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", old, 0, b"old object", &layout).unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let old_object = objects[0].clone();
    assert_eq!(old_object.digest, crate::util::digest_hex(b"old object"));
    fs.set_digest_algorithm("sha256").unwrap();
    let new = fs
        .create("live", 1, b"new", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", new, 0, b"new object", &layout).unwrap();
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    let new_object = objects
        .iter()
        .find(|o| o.digest.starts_with("sha256:"))
        .unwrap()
        .clone();
    assert_eq!(new_object.digest, {
        use sha2::Digest;
        format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(b"new object"))
        )
    });
    assert!(new_object
        .placement
        .encoding
        .shards
        .iter()
        .all(|s| s.sha256.starts_with("sha256:")));
    let Some(ShardLocation::RawExtent(extent)) = &new_object.placement.encoding.shards[0].location
    else {
        panic!("missing shard")
    };
    backend
        .write_at(&extent.disk_id, extent.offset, &[0xff])
        .unwrap();
    backend.flush_device(&extent.disk_id).unwrap();
    assert_eq!(fs.read_at("live", new, 0, 128).unwrap(), b"new object");
    fs.reencode_object(new_object.id, &layout).unwrap();
    fs.reencode_object(old_object.id, &layout).unwrap();
    let (objects, _) = fs.objects_page(None, 16).unwrap();
    assert!(objects
        .iter()
        .any(|o| o.id == old_object.id && o.digest == old_object.digest));
    assert!(objects
        .iter()
        .any(|o| o.id == new_object.id && o.digest == new_object.digest));
    fs.audit().unwrap();
    drop(fs);
    let mut fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    fs.unlock_epoch(1, "mixed-digest-test").unwrap();
    assert_eq!(fs.read_at("saved", old, 0, 128).unwrap(), b"old object");
    assert_eq!(fs.read_at("live", new, 0, 128).unwrap(), b"new object");
    fs.audit().unwrap();
}

#[test]
fn managed_background_drain_rejects_failed_payload_flush() {
    use super::super::objects::{
        ManagedFilesystem, NamespaceKind, ObjectLayout, WriteVerification,
    };
    let (_dir, backend, arenas, regions) = fixture_managed(3, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut fs =
        ManagedFilesystem::initialize(format_tree(faults.clone(), POOL, arenas).unwrap(), regions)
            .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let file = fs
        .create("live", 1, b"payload", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.set_deferred_metadata(true).unwrap();
    fs.set_write_verification(WriteVerification::Background);
    fs.write_at("live", file, 0, b"pending data", &layout)
        .unwrap();
    let before = fs.txid();
    assert!(fs.has_pending_metadata());
    faults.offline.lock().insert("disk-0000".into());
    assert!(fs.flush_pending_metadata().is_err());
    assert_eq!(fs.txid(), before);
}

#[test]
fn deferred_commit_policy_interval_max_transactions_and_persistence() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use crate::types::DeferredCommitPolicy;
    use std::time::Duration;
    let (_dir, backend, arenas, regions) = fixture_managed(1, 1024);
    let mut fs = ManagedFilesystem::initialize(
        format_tree(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    fs.set_deferred_metadata(true).unwrap();
    fs.configure_deferred_commit_policy(DeferredCommitPolicy {
        interval_ms: 60,
        max_transactions: 100,
    })
    .unwrap();
    let file = fs
        .create("live", 1, b"interval", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", file, 0, b"pending", &layout).unwrap();
    let before = fs.txid();
    assert!(fs.has_pending_metadata());
    fs.background_metadata_sync().unwrap();
    assert_eq!(fs.txid(), before, "interval must hold background commit");
    assert!(fs.has_pending_metadata());
    std::thread::sleep(Duration::from_millis(80));
    fs.background_metadata_sync().unwrap();
    fs.flush_pending_metadata().unwrap();
    assert_eq!(fs.txid(), before + 1);

    fs.configure_deferred_commit_policy(DeferredCommitPolicy {
        interval_ms: 1_000_000,
        max_transactions: 2,
    })
    .unwrap();
    let before = fs.txid();
    fs.write_at("live", file, 0, b"one", &layout).unwrap();
    assert_eq!(fs.txid(), before);
    assert!(fs.has_pending_metadata());
    fs.write_at("live", file, 0, b"two", &layout).unwrap();
    assert!(fs.has_pending_metadata());
    fs.flush_pending_metadata().unwrap();
    assert_eq!(fs.txid(), before + 1);

    let policy = DeferredCommitPolicy {
        interval_ms: 1_234,
        max_transactions: 7,
    };
    fs.set_deferred_commit_policy(policy).unwrap();
    assert_eq!(fs.deferred_commit_policy().unwrap(), policy);
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(backend, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.deferred_commit_policy().unwrap(), policy);
}

#[test]
fn deferred_background_sync_accepts_open_txg_writes_while_committing() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use std::time::Duration;
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let first = fs
        .create("live", 1, b"first", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let second = fs
        .create("live", 1, b"second", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", first, 0, b"before sync", &layout)
        .unwrap();
    fs.sync().unwrap();
    let before = fs.txid();
    fs.set_deferred_metadata(true).unwrap();
    fs.configure_deferred_commit_policy(crate::types::DeferredCommitPolicy {
        interval_ms: 0,
        max_transactions: 128,
    })
    .unwrap();
    fs.set_write_verification(super::super::objects::WriteVerification::Background);
    fs.write_at("live", first, 0, b"txg one", &layout).unwrap();
    let (entered, release) = faults.gate_root_write("disk-0000");
    fs.background_metadata_sync().unwrap();
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("background sync did not reach its root write");

    // The syncing TXG is now blocked in root I/O. Both its overlay and the
    // open TXG must be able to accept work without waiting for that commit.
    let syncing_read = fs.read_at("live", first, 0, 7);
    let open_write = fs.write_at("live", second, 0, b"txg two", &layout);
    let open_read = fs.read_at("live", second, 0, 7);
    let open_create = fs.create("live", 1, b"third", NamespaceKind::File, 0o600, 0, 0);
    let txid_during = fs.txid();
    let fenced_during = fs.configuration_fenced();
    release.send(()).unwrap();

    assert_eq!(syncing_read.unwrap(), b"txg one");
    assert!(open_write.is_ok(), "{open_write:?}");
    assert_eq!(open_read.unwrap(), b"txg two");
    assert!(open_create.is_ok(), "{open_create:?}");
    assert_eq!(txid_during, before);
    assert!(!fenced_during);

    fs.sync().unwrap();
    assert_eq!(fs.txid(), before + 2);
    assert_eq!(fs.read_at("live", first, 0, 7).unwrap(), b"txg one");
    assert_eq!(fs.read_at("live", second, 0, 7).unwrap(), b"txg two");
    assert!(fs.lookup("live", 1, b"third").unwrap().is_some());
    fs.audit().unwrap();
    drop(fs);
    let fs = ManagedFilesystem::open(open_tree(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(fs.read_at("live", first, 0, 7).unwrap(), b"txg one");
    assert_eq!(fs.read_at("live", second, 0, 7).unwrap(), b"txg two");
    assert!(fs.lookup("live", 1, b"third").unwrap().is_some());
    fs.audit().unwrap();
}

#[test]
fn deferred_max_transactions_queues_behind_inflight_sync_without_blocking() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use std::time::Duration;
    let (_dir, backend, arenas, regions) = fixture_managed(1, 2048);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 1,
        parity_shards: 0,
        devices: vec!["disk-0000".into()],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let existing = fs
        .create("live", 1, b"existing", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", existing, 0, b"before sync", &layout)
        .unwrap();
    fs.sync().unwrap();
    let before = fs.txid();
    fs.set_deferred_metadata(true).unwrap();
    fs.configure_deferred_commit_policy(crate::types::DeferredCommitPolicy {
        interval_ms: 1_000_000,
        max_transactions: 2,
    })
    .unwrap();
    fs.set_write_verification(super::super::objects::WriteVerification::Background);

    // Two foreground transactions reach max_transactions and start the first
    // async sync; hold it inside its root write.
    let (entered, release) = faults.gate_root_write("disk-0000");
    fs.create("live", 1, b"inflight", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.create("live", 1, b"trigger", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("first background sync did not reach its root write");

    // Two more transactions reach the threshold while the first sync is
    // blocked. Both foreground creates must return without waiting for that
    // sync; the queued TXG is published by background_sync after release
    // even though the interval is far in the future.
    fs.create("live", 1, b"queued-a", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.create("live", 1, b"queued-b", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    assert_eq!(fs.txid(), before, "first sync is still blocked");

    release.send(()).unwrap();
    for _ in 0..200 {
        fs.background_metadata_sync().unwrap();
        if fs.txid() == before + 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        fs.txid(),
        before + 2,
        "queued publish must start without waiting for the commit interval"
    );
    assert!(fs.lookup("live", 1, b"inflight").unwrap().is_some());
    assert!(fs.lookup("live", 1, b"trigger").unwrap().is_some());
    assert!(fs.lookup("live", 1, b"queued-a").unwrap().is_some());
    assert!(fs.lookup("live", 1, b"queued-b").unwrap().is_some());
    fs.sync().unwrap();
    fs.audit().unwrap();
}

#[test]
fn deferred_admission_waits_after_queued_group_fills() {
    use std::time::Duration;
    let (_dir, backend, arenas) = fixture(1, 4096);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.set_deferred(true).unwrap();
    tree.set_deferred_commit_policy(crate::types::DeferredCommitPolicy {
        interval_ms: 100000,
        max_transactions: 2,
    })
    .unwrap();
    let (entered, release) = faults.gate_root_write("disk-0000");
    let key = |i: u8| TypedKey::new(2, &[i]).unwrap();
    let edit = |i| BTreeMap::from([(key(i), Some(vec![i]))]);
    for i in 0..2 {
        tree.commit_foreground(edit(i)).unwrap();
    }
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    for i in 2..4 {
        tree.commit_foreground(edit(i)).unwrap();
    }
    assert_eq!(tree.pending_ops, 2);
    let (ready, started) = std::sync::mpsc::channel();
    let (done, received) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        let t = &mut tree;
        s.spawn(move || {
            ready.send(()).unwrap();
            t.commit_foreground(edit(4)).unwrap();
            done.send(()).unwrap();
        });
        started.recv().unwrap();
        let early = received.recv_timeout(Duration::from_millis(100));
        release.send(()).unwrap();
        assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
        received.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    tree.flush_pending().unwrap();
    drop(tree);
    let reopened = open_tree(faults, POOL, arenas).unwrap();
    for i in 0..5 {
        assert_eq!(reopened.get(key(i)).unwrap(), Some(vec![i]));
    }
}

#[test]
fn managed_degraded_demand_batches_parity_and_recovers_from_bad_parity() {
    use super::super::objects::{ManagedFilesystem, NamespaceKind, ObjectLayout};
    use std::sync::atomic::Ordering;

    let (_dir, backend, arenas, regions) = fixture_managed(6, 4096);
    let fault = Arc::new(FaultBackend::new(backend.clone()));
    let mut fs = ManagedFilesystem::initialize(
        format_tree(fault.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let layout = ObjectLayout {
        data_shards: 4,
        parity_shards: 2,
        devices: (0..6).map(|i| format!("disk-{i:04}")).collect(),
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    let ino = fs
        .create("live", 1, b"striped", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let payload = (0..fs.block_size() as usize * 12)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    fs.write_at("live", ino, 0, &payload, &layout).unwrap();
    fs.sync().unwrap();
    let first = fs.file_block("live", ino, 0).unwrap().unwrap();
    drop(fs);
    let mut fs =
        ManagedFilesystem::open_degraded(open_tree(fault.clone(), POOL, arenas).unwrap()).unwrap();
    fs.set_runtime_metadata_cache(true);
    let read = |fs: &ManagedFilesystem| fs.read_at_demand("live", ino, 0, payload.len());
    for missing in 1..=2 {
        fs.set_available_members(
            first.shards[missing..]
                .iter()
                .map(|s| s.disk_id.clone())
                .collect(),
        );
        assert_eq!(read(&fs).unwrap(), payload);
        fault.read_calls.store(0, Ordering::Relaxed);
        fault.reads.lock().clear();
        assert_eq!(read(&fs).unwrap(), payload);
        // The contiguous stripe fits in one span per surviving input.
        assert_eq!(fault.read_calls.load(Ordering::Relaxed), 4);
        let reads = fault.reads.lock();
        for (slot, shard) in first.shards.iter().enumerate() {
            assert_eq!(
                reads.keys().any(|(id, _)| id == &shard.disk_id),
                (missing..missing + 4).contains(&slot)
            );
        }
    }
    let Some(ShardLocation::RawExtent(parity)) = &first.shards[4].location else {
        panic!("expected raw extent")
    };
    flip_stored_bit(&*backend, &parity.disk_id, parity.offset);
    assert!(read(&fs).is_err());
    // With just one missing member the second parity shard is a spare.
    fs.set_available_members(
        first.shards[1..]
            .iter()
            .map(|s| s.disk_id.clone())
            .collect(),
    );
    assert_eq!(read(&fs).unwrap(), payload);
}
