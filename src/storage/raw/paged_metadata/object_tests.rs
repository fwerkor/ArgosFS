use super::super::objects::{BlockKey, ObjectGraph};
use super::*;
use crate::types::{Compression, FileBlock, PhysicalExtent, Shard, ShardLocation, StorageTier};
use sha2::{Digest, Sha256};

fn encoding(data: &[u8], disk: &str, offset: u64, generation: u64) -> FileBlock {
    let digest = hex::encode(Sha256::digest(data));
    FileBlock {
        layout_id: "single".into(),
        stripe_id: format!("s{generation:016x}"),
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
            location: Some(ShardLocation::RawExtent(PhysicalExtent {
                disk_id: disk.into(),
                offset,
                length: 4096,
                generation,
                flags: 0,
            })),
            relpath: Default::default(),
            sha256: digest,
            checksum_block_size: 0,
            subblock_sha256: Vec::new(),
            size: data.len(),
        }],
        storage_class: StorageTier::Warm,
    }
}

fn block(index: u64) -> BlockKey {
    BlockKey {
        inode: 2,
        offset: index * 4096,
    }
}
fn settle(graph: &mut ObjectGraph) {
    for _ in 0..512 {
        graph.rotate().unwrap();
        graph.collect_nodes(128).unwrap();
        if graph.audit().unwrap().retired_edges == 0 {
            return;
        }
    }
    panic!("logical retirement did not converge");
}

#[test]
fn object_graph_shared_roots_relocation_and_bounded_retirement() {
    let (_dir, backend, arenas) = fixture(1, 4096);
    let mut graph = ObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
    )
    .unwrap();
    let data = vec![7; 4096];
    let first = graph
        .write_new(
            "live",
            block(0),
            encoding(&data, "disk-0000", 1 << 30, 1),
            |_| Ok(data.clone()),
        )
        .unwrap();
    for i in 1..40 {
        graph.share_object("live", block(i), first).unwrap();
    }
    settle(&mut graph);
    assert_eq!(graph.object_references(first).unwrap(), Some(40));
    let base = graph.audit().unwrap();
    assert!(base.logical_nodes >= 3);
    let before = graph.txid();
    graph.fork_view("live", "snapshot", false).unwrap();
    graph.fork_view("snapshot", "clone", true).unwrap();
    let historical_digest = graph.view_digest("snapshot").unwrap();
    assert_eq!(graph.txid(), before + 2);
    assert_eq!(graph.object_references(first).unwrap(), Some(40));
    assert_eq!(graph.audit().unwrap().logical_nodes, base.logical_nodes);
    let second = vec![9; 4096];
    assert!(graph
        .write_new(
            "snapshot",
            block(0),
            encoding(&second, "disk-0000", (1 << 30) + 4096, 2),
            |_| Ok(second.clone())
        )
        .is_err());
    let replacement = graph
        .write_new(
            "clone",
            block(0),
            encoding(&second, "disk-0000", (1 << 30) + 4096, 2),
            |_| Ok(second.clone()),
        )
        .unwrap();
    assert_ne!(first, replacement);
    assert_eq!(
        graph.resolve("snapshot", block(0)).unwrap().unwrap().id,
        first
    );
    assert_eq!(
        graph.resolve("clone", block(0)).unwrap().unwrap().id,
        replacement
    );
    assert!(graph
        .share_object(
            "clone",
            BlockKey {
                inode: 2,
                offset: 1
            },
            first
        )
        .is_err());
    assert!(graph
        .relocate(
            first,
            1,
            encoding(&data, "disk-0000", (1 << 30) + 2048, 3),
            |_| Ok(data.clone())
        )
        .is_err());
    assert!(graph
        .relocate(
            first,
            1,
            encoding(&second, "disk-0001", 1 << 30, 3),
            |_| Ok(second.clone())
        )
        .is_err());
    graph
        .relocate(first, 1, encoding(&data, "disk-0001", 1 << 30, 3), |_| {
            Ok(data.clone())
        })
        .unwrap();
    assert!(graph
        .relocate(first, 1, encoding(&data, "disk-0002", 1 << 30, 4), |_| Ok(
            data.clone()
        ))
        .is_err());
    assert_eq!(graph.view_digest("snapshot").unwrap(), historical_digest);
    let (old, more) = graph.member_placements("disk-0000", None, 1).unwrap();
    assert!(more);
    assert_eq!(old[0].object, first);
    assert_eq!(old[0].revision, 1);
    let (next, more) = graph
        .member_placements("disk-0000", Some(old[0].extent.offset), 1)
        .unwrap();
    assert_eq!(next[0].object, replacement);
    assert!(!more);
    assert_eq!(
        graph.member_placements("disk-0001", None, 16).unwrap().0[0].revision,
        2
    );
    for view in ["live", "snapshot", "clone"] {
        let resolved = graph.resolve(view, block(1)).unwrap().unwrap();
        assert_eq!(resolved.id, first);
        assert_eq!(resolved.placement.revision, 2);
        assert_eq!(resolved.placement.encoding.shards[0].disk_id, "disk-0001");
    }
    assert_eq!(graph.retired_placements(None, 1).unwrap().0.len(), 1);
    graph.delete_view("snapshot").unwrap();
    assert!(graph.resolve("snapshot", block(0)).is_err());
    graph.rollback_blocks("live", "clone").unwrap();
    assert_eq!(
        graph.resolve("live", block(0)).unwrap().unwrap().id,
        replacement
    );
    graph.delete_view("clone").unwrap();
    drop(graph);
    let mut graph = ObjectGraph::open(TypedMetadata::open(backend, POOL, arenas).unwrap()).unwrap();
    settle(&mut graph);
    assert_eq!(graph.object_references(first).unwrap(), Some(39));
    assert_eq!(graph.object_references(replacement).unwrap(), Some(1));
    for i in 0..40 {
        graph.unmap("live", block(i)).unwrap();
    }
    settle(&mut graph);
    let final_audit = graph.audit().unwrap();
    assert_eq!(final_audit.logical_nodes, 0);
    assert_eq!(final_audit.objects, 0);
    assert_eq!(final_audit.retired_placements, 3);
    assert_eq!(final_audit.owned_extents, 3);
    // Even now, extents remain owned until a future raw allocator GC
    // transaction establishes the placement/reader/recovery barriers.
    assert!(graph
        .write_new(
            "live",
            block(0),
            encoding(&data, "disk-0000", 1 << 30, 5),
            |_| Ok(data.clone())
        )
        .is_err());
}

#[test]
fn object_graph_lost_certificate_and_gc_resume() {
    let (_dir, backend, arenas) = fixture(3, 1024);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut graph = ObjectGraph::initialize(
        TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap(),
    )
    .unwrap();
    let data = vec![3; 4096];
    let id = graph
        .write_new(
            "live",
            block(0),
            encoding(&data, "disk-0000", 1 << 30, 1),
            |_| Ok(data.clone()),
        )
        .unwrap();
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(matches!(
        graph.fork_view("live", "saved", false),
        Err(ArgosError::IndeterminateCommit(_))
    ));
    drop(graph);
    faults.failures.lock().clear();
    let mut graph =
        ObjectGraph::open(TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap())
            .unwrap();
    assert_eq!(graph.resolve("saved", block(0)).unwrap().unwrap().id, id);
    graph.unmap("live", block(0)).unwrap();
    graph.delete_view("saved").unwrap();
    graph.rotate().unwrap();
    let before = graph.audit().unwrap().retired_edges;
    assert!(before >= 2);
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(matches!(
        graph.collect_nodes(1),
        Err(ArgosError::IndeterminateCommit(_))
    ));
    drop(graph);
    faults.failures.lock().clear();
    let mut graph = ObjectGraph::open(TypedMetadata::open(faults, POOL, arenas).unwrap()).unwrap();
    assert_eq!(graph.audit().unwrap().retired_edges, before - 1);
    settle(&mut graph);
    assert_eq!(graph.audit().unwrap().objects, 0);
    assert_eq!(graph.retired_placements(None, 5).unwrap().0.len(), 1);
}

#[test]
fn object_graph_reads_verified_bytes_from_new_physical_location() {
    let dir = tempfile::tempdir().unwrap();
    let paths = (0..2)
        .map(|i| dir.path().join(format!("{i}.img")))
        .collect::<Vec<_>>();
    let arena_len = 8 * 1024 * 1024u64;
    for path in &paths {
        File::create(path)
            .unwrap()
            .set_len(arena_len + 8192)
            .unwrap();
    }
    let backend = Arc::new(FileBlockBackend::open_loop(&paths, true).unwrap());
    let arenas = (0..2)
        .map(|i| Arena {
            disk_id: format!("disk-{i:04}"),
            offset: 0,
            length: arena_len,
        })
        .collect::<Vec<_>>();
    let mut graph = ObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
    )
    .unwrap();
    let bytes = (0..4096).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let decode = |encoding: &FileBlock| -> Result<Vec<u8>> {
        let Some(ShardLocation::RawExtent(extent)) = &encoding.shards[0].location else {
            panic!("missing extent");
        };
        let mut data = vec![0; encoding.raw_size];
        backend.read_at(&extent.disk_id, extent.offset, &mut data)?;
        Ok(data)
    };
    backend
        .write_at(&"disk-0000".into(), arena_len, &bytes)
        .unwrap();
    backend.flush_device(&"disk-0000".into()).unwrap();
    let id = graph
        .write_new(
            "live",
            block(0),
            encoding(&bytes, "disk-0000", arena_len, 1),
            decode,
        )
        .unwrap();
    graph.fork_view("live", "saved", false).unwrap();
    backend
        .write_at(&"disk-0001".into(), arena_len, &bytes)
        .unwrap();
    backend.flush_device(&"disk-0001".into()).unwrap();
    graph
        .relocate(id, 1, encoding(&bytes, "disk-0001", arena_len, 2), decode)
        .unwrap();
    // Read the historical view through current placement, not old device.
    drop(graph);
    let graph =
        ObjectGraph::open(TypedMetadata::open(backend.clone(), POOL, arenas).unwrap()).unwrap();
    let object = graph.resolve("saved", block(0)).unwrap().unwrap();
    assert_eq!(object.id, id);
    assert_eq!(object.placement.revision, 2);
    assert_eq!(
        graph
            .read_verified("saved", block(0), decode)
            .unwrap()
            .unwrap(),
        bytes
    );
    assert!(graph
        .read_verified("saved", block(0), |_| Ok(vec![0; 4096]))
        .is_err());
    assert_eq!(graph.audit().unwrap().retired_placements, 1);
}

#[test]
fn object_graph_differential_views_after_random_edits_and_reopen() {
    let (_dir, backend, arenas) = fixture(1, 4096);
    let mut graph = ObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
    )
    .unwrap();
    let data = vec![42; 4096];
    let first = graph
        .write_new(
            "live",
            block(0),
            encoding(&data, "disk-0000", 1 << 30, 1),
            |_| Ok(data.clone()),
        )
        .unwrap();
    let mut model = BTreeMap::from([("live".to_string(), BTreeMap::from([(0u64, first)]))]);
    let mut random = 0x83d29abc6597u64;
    let mut serial = 1u64;
    for step in 0..96 {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        let pos = (random >> 24) % 56;
        let names = model.keys().cloned().collect::<Vec<_>>();
        let selected = names[(random as usize) % names.len()].clone();
        match random % 7 {
            0 if model.len() < 6 => {
                let name = format!("view-{serial}");
                serial += 1;
                graph.fork_view(&selected, &name, true).unwrap();
                model.insert(name, model[&selected].clone());
            }
            1 if selected != "live" => {
                graph.delete_view(&selected).unwrap();
                model.remove(&selected);
            }
            2 => {
                graph.rollback_blocks("live", &selected).unwrap();
                model.insert("live".into(), model[&selected].clone());
            }
            3 => {
                graph.unmap(&selected, block(pos)).unwrap();
                model.get_mut(&selected).unwrap().remove(&pos);
            }
            _ => {
                // Introduce distinct object generations as well as shared IDs.
                let current = vec![(step + 1) as u8; 4096];
                let id = graph
                    .write_new(
                        &selected,
                        block(pos),
                        encoding(
                            &current,
                            "disk-0000",
                            (1 << 30) + 4096 * (step + 1),
                            step + 2,
                        ),
                        |_| Ok(current.clone()),
                    )
                    .unwrap();
                model.get_mut(&selected).unwrap().insert(pos, id);
            }
        }
        graph.collect_nodes(8).unwrap();
        if step % 12 == 11 {
            graph.audit().unwrap();
            drop(graph);
            graph = ObjectGraph::open(
                TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap(),
            )
            .unwrap();
            for (name, expected) in &model {
                for pos in 0..56 {
                    assert_eq!(
                        graph.lookup(name, block(pos)).unwrap().map(|m| m.object),
                        expected.get(&pos).copied()
                    );
                }
            }
        }
    }
    settle(&mut graph);
    graph.audit().unwrap();
}
