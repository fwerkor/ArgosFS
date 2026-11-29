use super::super::objects::{BlockKey, DataRegion, ManagedObjectGraph, ObjectGraph};
use super::*;
use crate::types::{Compression, FileBlock, Shard, ShardLocation, StorageTier};
use sha2::{Digest, Sha256};

const ARENA_LEN: u64 = 16 * 1024 * 1024;
const BLOCK: u64 = 4096;

fn fixture_managed(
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
    for path in &paths {
        File::create(path)
            .unwrap()
            .set_len(ARENA_LEN + blocks * BLOCK)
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
            end: ARENA_LEN + blocks * BLOCK,
            block_size: BLOCK,
        })
        .collect();
    (dir, backend, arenas, regions)
}

fn key(index: u64) -> BlockKey {
    BlockKey {
        inode: 1,
        offset: index * BLOCK,
    }
}

fn template(data: &[u8], disk: &str) -> FileBlock {
    let digest = hex::encode(Sha256::digest(data));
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

fn decode(_: &FileBlock, shards: &[Vec<u8>]) -> Result<Vec<u8>> {
    Ok(shards[0].clone())
}

fn put(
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
fn read(graph: &ManagedObjectGraph, view: &str, index: u64) -> Vec<u8> {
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
fn settle(graph: &mut ManagedObjectGraph) {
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
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let full = graph.audit().unwrap().free_bytes;
    assert_eq!(full, 8 * u128::from(BLOCK));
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
    assert_eq!(graph.collect_placements(1).unwrap(), 0);
    assert_eq!(
        graph.audit().unwrap().free_bytes,
        full - 3 * u128::from(BLOCK)
    );
    graph.rotate().unwrap();
    assert_eq!(graph.collect_placements(1).unwrap(), 1);
    let reused_id = put(&mut graph, "live", 1, &second, "disk-0000").unwrap();
    assert_ne!(id, reused_id);
    let reused = extent(&graph, "live", 1);
    assert_eq!(reused.offset, original.offset);
    assert_ne!(reused.generation, original.generation);
    assert_eq!(read(&graph, "snapshot", 0), first);
    drop(graph);
    // The old uncontrolled allocator API is forbidden on a managed graph.
    assert!(
        ObjectGraph::open(TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap())
            .is_err()
    );
    let mut graph =
        ManagedObjectGraph::open(TypedMetadata::open(backend, POOL, arenas).unwrap()).unwrap();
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
    assert_eq!(audit.free_bytes, full);
    assert_eq!(audit.free_extents, 2);
}

#[test]
fn managed_objects_certificate_failure_recovery_keeps_allocator_and_payload_atomic() {
    let (_dir, backend, arenas, regions) = fixture_managed(3, 4);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap(),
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
    let mut graph = ManagedObjectGraph::open(
        TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap(),
    )
    .unwrap();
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
    assert_eq!(graph.collect_placements(1).unwrap(), 1);
    drop(graph);
    let mut graph =
        ManagedObjectGraph::open(TypedMetadata::open(faults, POOL, arenas).unwrap()).unwrap();
    put(&mut graph, "live", 0, &data, "disk-0000").unwrap();
    assert_eq!(extent(&graph, "live", 0).offset, allocated.offset);
    assert_ne!(extent(&graph, "live", 0).generation, allocated.generation);
    graph.audit().unwrap();
}

#[test]
fn managed_objects_allocation_failures_do_not_publish_or_overwrite() {
    let (_dir, backend, arenas, regions) = fixture_managed(1, 1);
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let data = vec![1; BLOCK as usize];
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
    assert!(graph
        .write_new(
            "live",
            key(0),
            template(&data, "disk-0000"),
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
    assert!(ManagedObjectGraph::initialize(
        TypedMetadata::format(backend, POOL, arenas).unwrap(),
        regions
    )
    .is_err());
}

#[test]
fn managed_native_rs_reconstructs_snapshot_only_object_and_reencodes_layout() {
    use super::super::objects::ObjectLayout;
    let (_dir, backend, arenas, regions) = fixture_managed(4, 32);
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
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
        ManagedObjectGraph::open(TypedMetadata::open(backend.clone(), POOL, arenas).unwrap())
            .unwrap();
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
    assert_eq!(report.free_extents, 4);
    assert_eq!(report.free_bytes, 4 * 32 * u128::from(BLOCK));
}

#[test]
fn managed_retirement_waits_for_repaired_members_actual_alternate_root() {
    let (_dir, backend, arenas, regions) = fixture_managed(3, 8);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap(),
        regions,
    )
    .unwrap();
    let data = vec![5; BLOCK as usize];
    let id = put(&mut graph, "live", 0, &data, "disk-0000").unwrap();
    let old = extent(&graph, "live", 0);
    // Go offline only after the data barrier, leaving a stale metadata
    // generation on member 2 while the current placement moves elsewhere.
    graph
        .relocate(
            id,
            1,
            template(&data, "disk-0001"),
            std::slice::from_ref(&data),
            |_, shards| {
                faults.offline.lock().insert("disk-0002".into());
                Ok(shards[0].clone())
            },
        )
        .unwrap();
    graph.rotate().unwrap();
    drop(graph);
    faults.offline.lock().clear();
    let mut graph =
        ManagedObjectGraph::open(TypedMetadata::open(faults, POOL, arenas).unwrap()).unwrap();
    assert!(graph
        .repair_metadata_members()
        .unwrap()
        .values()
        .all(std::result::Result::is_ok));
    assert_eq!(graph.collect_placements(1).unwrap(), 0);
    assert_eq!(graph.audit().unwrap().owned_extents, 2);
    graph.rotate().unwrap();
    assert_eq!(graph.collect_placements(1).unwrap(), 1);
    put(&mut graph, "live", 1, &data, "disk-0000").unwrap();
    assert_eq!(extent(&graph, "live", 1).offset, old.offset);
    assert_eq!(read(&graph, "live", 0), data);
    graph.audit().unwrap();
}
