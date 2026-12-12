use super::*;

#[test]
fn certified_compound_keys_fast_reader_and_bounded_range() {
    use super::typed::{decode_record, encode_record, Domain};
    let (_dir, backend, arenas) = fixture(3, 8192);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let mut changes = TypedChanges::new();
    for ino in 1u64..=20_000 {
        changes.insert(
            Domain::Inode.inode_prefix(ino),
            Some(encode_record(&ino).unwrap()),
        );
    }
    for name in [b"a".as_slice(), b"a\xff", b"b", b"\xff"] {
        changes.insert(
            Domain::Dirent.inode_name(1, name).unwrap(),
            Some(encode_record(&name.to_vec()).unwrap()),
        );
    }
    tree.commit(&changes).unwrap();
    let key = Domain::Inode.inode_prefix(10_001);
    let edit = tree
        .commit(&TypedChanges::from([(
            key.clone(),
            Some(encode_record(&99u64).unwrap()),
        )]))
        .unwrap();
    assert!(edit.members.values().all(|io| io.pages_written < 16));
    let digest = tree.root_hash();
    drop(tree);
    assert!(PagedMetadata::open(faults.clone(), POOL, arenas.clone()).is_err());
    faults.reads.lock().clear();
    faults
        .read_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let reader = CertifiedReader::<TypedKey>::open(faults.clone(), POOL, arenas.clone()).unwrap();
    let open_reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    assert!(open_reads <= 18, "open scanned metadata: {open_reads}");
    assert_eq!(reader.root_hash(), digest);
    assert_eq!(
        decode_record::<u64>(&reader.get(key).unwrap().unwrap()).unwrap(),
        99
    );
    let prefix = Domain::Dirent.inode_prefix(1);
    let mut query = ScanWindow {
        start: Bound::Included(prefix.clone()),
        end: Bound::Excluded(prefix.prefix_end().unwrap()),
        max_records: 2,
        max_bytes: 4096,
        order: ScanOrder::Ascending,
    };
    let first = reader.scan(&query).unwrap();
    assert!(first.more);
    assert_eq!(first.records.len(), 2);
    query.start = Bound::Excluded(first.records.last().unwrap().0.clone());
    let second = reader.scan(&query).unwrap();
    assert!(!second.more);
    assert_eq!(second.records.len(), 2);
    assert_eq!(
        decode_record::<Vec<u8>>(&second.records[1].1).unwrap(),
        b"\xff"
    );
    query.max_bytes = 1;
    assert!(reader.scan(&query).is_err());
    let total_reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        total_reads < 80,
        "point/range queries scanned the image: {total_reads}"
    );
    eprintln!("V3 20k inodes / 3 members: certified reader opens in {open_reads} read calls; open + point/range queries {total_reads}");
    drop(reader);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.root_hash(), digest);
}

#[test]
fn certified_certified_reader_does_not_fall_back_after_certified_corruption() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let key = TypedKey::new(1, b"test").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(b"old".to_vec()))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(b"new".to_vec()))]))
        .unwrap();
    // Damage the current root on all replicas while preserving certificates.
    for member in &tree.members {
        let root = member.roots[member.root_slot(tree.current).unwrap()]
            .unwrap()
            .tree
            .unwrap();
        backend
            .write_at(
                &member.arena.disk_id,
                root.page * PAGE_SIZE as u64 + 20,
                &[0xff],
            )
            .unwrap();
        backend.flush_device(&member.arena.disk_id).unwrap();
    }
    drop(tree);
    assert!(matches!(
        CertifiedReader::<TypedKey>::open(backend, POOL, arenas),
        Err(ArgosError::CorruptedMetadata(_))
    ));
}

#[test]
fn certified_certified_reader_requires_recovery_for_new_prepared_quorum() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let key = TypedKey::new(1, b"test").unwrap();
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(b"old".to_vec()))]))
        .unwrap();
    *faults.failures.lock() = arenas
        .iter()
        .map(|arena| (arena.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(matches!(
        tree.commit(&TypedChanges::from([(key.clone(), Some(b"new".to_vec()))])),
        Err(ArgosError::IndeterminateCommit(_))
    ));
    drop(tree);
    faults.failures.lock().clear();
    assert!(matches!(
        CertifiedReader::<TypedKey>::open(faults.clone(), POOL, arenas.clone()),
        Err(ArgosError::JournalReplayRequired(_))
    ));
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap().unwrap(), b"new");
}

#[test]
fn certified_variable_length_keys_survive_splits_merges_and_reopen() {
    let (_dir, backend, arenas) = fixture(1, 4096);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let mut expected = BTreeMap::new();
    for i in 0..600u64 {
        let mut name = i.to_be_bytes().to_vec();
        name.extend(vec![i as u8; if i % 3 == 0 { 1000 } else { 2 }]);
        let key = TypedKey::new(7, &name).unwrap();
        expected.insert(key.clone(), vec![i as u8; if i % 2 == 0 { 768 } else { 3 }]);
    }
    tree.commit(
        &expected
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
    )
    .unwrap();
    for _ in 0..3 {
        let changes = expected
            .keys()
            .step_by(3)
            .map(|key| (key.clone(), None))
            .collect::<TypedChanges>();
        for key in changes.keys() {
            expected.remove(key);
        }
        tree.commit(&changes).unwrap();
    }
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.records().unwrap(), expected);
}

#[test]
fn certified_batch_updates_many_records_with_shared_paths() {
    let (_dir, backend, arenas) = fixture(3, 8192);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let make = |i: u64| TypedKey::new(31, &i.to_be_bytes()).unwrap();
    let mut expected = (0..512)
        .map(|i| (make(i), vec![i as u8; 128]))
        .collect::<BTreeMap<_, _>>();
    tree.commit(
        &expected
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
    )
    .unwrap();
    let mut changes = TypedChanges::new();
    for i in 10..170 {
        changes.insert(make(i), None);
        expected.remove(&make(i));
    }
    for i in 250..750 {
        let value = vec![i as u8; if i % 37 == 0 { 8192 } else { 128 }];
        changes.insert(make(i), Some(value.clone()));
        expected.insert(make(i), value);
    }
    let report = tree.commit(&changes).unwrap();
    assert_eq!(tree.records().unwrap(), expected);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.root_hash(), report.root_hash);
    assert_eq!(tree.records().unwrap(), expected);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_record_float_roundtrip_regression() {
    use super::typed::{decode_record, encode_record};
    // Exact crashing fuzz input, including its record envelope.
    for (record, expected) in [
        (
            b"ARV3\x02\x00\x00\x00\x08\x00\x00\x008368E-69",
            8.368e-66_f64,
        ),
        (
            b"ARV3\x02\x00\x00\x00\x08\x00\x00\x0054220e24",
            5.422e28_f64,
        ),
    ] {
        let value: serde_json::Value = decode_record(record).unwrap();
        let round: serde_json::Value = decode_record(&encode_record(&value).unwrap()).unwrap();
        assert_eq!(value, round);
        assert_eq!(value.as_f64().unwrap().to_bits(), expected.to_bits());
    }
}

#[test]
fn certified_record_envelope_and_atomic_parent_index() {
    use super::typed::{decode_record, encode_record, Domain};
    let (_dir, backend, arenas) = fixture(1, 128);
    let mut tree = TypedMetadata::format(backend, POOL, arenas).unwrap();
    let dirent = Domain::Dirent.inode_name(1, b"file").unwrap();
    let old = Domain::parent(2, 1, b"file").unwrap();
    let new = Domain::parent(3, 1, b"file").unwrap();
    tree.commit(&TypedChanges::from([
        (dirent.clone(), Some(encode_record(&2u64).unwrap())),
        (old.clone(), Some(encode_record(&()).unwrap())),
    ]))
    .unwrap();
    tree.commit(&TypedChanges::from([
        (dirent.clone(), Some(encode_record(&3u64).unwrap())),
        (old.clone(), None),
        (new.clone(), Some(encode_record(&()).unwrap())),
    ]))
    .unwrap();
    assert!(tree.get(old).unwrap().is_none());
    assert!(tree.get(new).unwrap().is_some());
    assert_eq!(
        decode_record::<u64>(&tree.get(dirent).unwrap().unwrap()).unwrap(),
        3
    );
    let mut record = encode_record(&vec![42; 4096]).unwrap();
    assert_eq!(decode_record::<Vec<i32>>(&record).unwrap(), vec![42; 4096]);
    record[4] = 255;
    assert!(matches!(
        decode_record::<Vec<i32>>(&record),
        Err(ArgosError::IncompatibleFormat(_))
    ));
}

#[test]
fn managed_writable_cold_open_is_bounded_and_allocation_audit_matches() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 8192);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let changes = (1..=50_000u64)
        .map(|ino| {
            (
                Domain::Inode.inode_prefix(ino),
                Some(vec![(ino % 251) as u8; 64]),
            )
        })
        .collect();
    tree.commit(&changes).unwrap();
    let key = Domain::Inode.inode_prefix(17_000);
    tree.commit(&TypedChanges::from([(
        key.clone(),
        Some(b"first".to_vec()),
    )]))
    .unwrap();
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    faults
        .read_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    let open_reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        open_reads <= 24,
        "writable mount read {open_reads} requests"
    );
    let report = tree
        .commit(&TypedChanges::from([(
            key.clone(),
            Some(b"second".to_vec()),
        )]))
        .unwrap();
    let total_reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        total_reads - open_reads < 250,
        "writable edit scanned the image"
    );
    assert!(report.members.values().all(|io| io.pages_written <= 24));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    eprintln!("V3 50k records, 3 members: writable open {open_reads} requests, edit {} requests, per-member IO {:?}",total_reads - open_reads, report.members);
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap().unwrap(), b"second");
}

#[test]
fn certified_reference_counts_reclaim_after_random_edits_and_reopens() {
    let (_dir, backend, arenas) = fixture(1, 192);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let mut oracle = BTreeMap::new();
    let mut rng = 11u64;
    for round in 0..120 {
        let mut changes = TypedChanges::new();
        for _ in 0..4 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = TypedKey::new(4, &((rng >> 20) % 100).to_be_bytes()).unwrap();
            let val = if rng.is_multiple_of(3) {
                None
            } else {
                Some(vec![
                    round as u8;
                    if rng.is_multiple_of(13) { 7000 } else { 96 }
                ])
            };
            changes.insert(key, val);
        }
        for (key, value) in &changes {
            if let Some(value) = value {
                oracle.insert(key.clone(), value.clone());
            } else {
                oracle.remove(key);
            }
        }
        tree.commit(&changes).unwrap();
        assert!(
            tree.audit_allocators().values().all(Result::is_ok),
            "round {round}"
        );
        if round % 7 == 0 {
            drop(tree);
            tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
            assert_eq!(tree.records().unwrap(), oracle);
        }
    }
    assert_eq!(tree.records().unwrap(), oracle);
    tree.commit(&oracle.keys().map(|key| (key.clone(), None)).collect())
        .unwrap();
    tree.commit(&TypedChanges::new()).unwrap();
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    assert!(tree.records().unwrap().is_empty());
}

#[test]
fn certified_crash_boundaries_recover_exact_allocator_and_repair_returned_member() {
    let (_dir, backend, arenas) = fixture(3, 192);
    let faults = Arc::new(FaultBackend::new(backend));
    let key = TypedKey::new(1, b"data").unwrap();
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12_000]))]))
        .unwrap();
    for (phase, expected) in [(Phase::Body, 1), (Phase::Root, 1), (Phase::Certificate, 2)] {
        *faults.failures.lock() =
            BTreeMap::from([("disk-0001".into(), phase), ("disk-0002".into(), phase)]);
        assert!(tree
            .commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12_000]))]))
            .is_err());
        drop(tree);
        faults.failures.lock().clear();
        tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
        assert_eq!(
            tree.get(key.clone()).unwrap().unwrap(),
            vec![expected; 12_000]
        );
        // The torn alternate slot must not cause reuse of any live page.
        tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12_000]))]))
            .unwrap();
        tree.repair_stale().unwrap();
        // Two more publications age out any damaged/stale alternate roots.
        tree.commit(&TypedChanges::new()).unwrap();
        tree.commit(&TypedChanges::new()).unwrap();
        let audit = tree.audit_allocators();
        assert!(audit.values().all(Result::is_ok), "{phase:?}: {audit:?}");
    }
    faults.offline.lock().insert("disk-0002".into());
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![3; 12_000]))]))
        .unwrap();
    drop(tree);
    faults.offline.lock().clear();
    tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    let repaired = tree.repair_stale().unwrap();
    assert!(
        repaired.values().all(|result| result.is_ok()),
        "{repaired:?}"
    );
    assert_eq!(tree.get(key).unwrap().unwrap(), vec![3; 12_000]);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_stale_repair_reuses_verified_graph_when_space_is_tight() {
    let (_dir, backend, arenas) = fixture(3, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let large = TypedKey::new(1, b"large").unwrap();
    let small = TypedKey::new(1, b"small").unwrap();
    let value = vec![0x5a; 1024 * 1024];
    tree.commit(&TypedChanges::from([(large.clone(), Some(value.clone()))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(small.clone(), Some(vec![1]))]))
        .unwrap();
    faults.offline.lock().insert("disk-0002".into());
    tree.commit(&TypedChanges::from([(small.clone(), Some(vec![2]))]))
        .unwrap();
    let identity = tree.current;
    drop(tree);
    faults.offline.lock().clear();
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    let repaired = tree.repair_stale().unwrap();
    let io = repaired["disk-0002"].as_ref().unwrap();
    assert!(io.pages_written < 32, "{io:?}");
    assert_eq!(tree.current, identity);
    assert_eq!(tree.get(large.clone()).unwrap(), Some(value.clone()));
    assert_eq!(tree.get(small.clone()).unwrap(), Some(vec![2]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.current, identity);
    assert_eq!(tree.get(large).unwrap(), Some(value));
    assert_eq!(tree.get(small).unwrap(), Some(vec![2]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_repair_preserves_distinct_identical_overflow_chains() {
    let (_dir, backend, arenas) = fixture(3, 512);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let first = TypedKey::new(1, b"first").unwrap();
    let second = TypedKey::new(1, b"second").unwrap();
    let third = TypedKey::new(1, b"third").unwrap();
    let value = vec![0x42; 24_000];
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([
        (first.clone(), Some(value.clone())),
        (second.clone(), Some(value.clone())),
    ]))
    .unwrap();
    faults.offline.lock().insert("disk-0002".into());
    tree.commit(&TypedChanges::from([(third.clone(), Some(value.clone()))]))
        .unwrap();
    let identity = tree.current;
    drop(tree);
    faults.offline.lock().clear();
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    let report = tree.repair_stale().unwrap();
    assert!(report.values().all(|result| result.is_ok()), "{report:?}");
    let audit = tree.audit_allocators();
    assert!(audit.values().all(Result::is_ok), "{audit:?}");
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.current, identity);
    for key in [first, second, third] {
        assert_eq!(tree.get(key).unwrap(), Some(value.clone()));
    }
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_open_accepts_member_evidence_with_damaged_bodies() {
    let (_dir, backend, arenas) = fixture(5, 512);
    let key = TypedKey::new(1, b"value").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    let identity = tree.current;
    let damaged = tree
        .members
        .iter()
        .take(3)
        .flat_map(|member| {
            member
                .roots
                .iter()
                .flatten()
                .filter_map(|root| root.tree)
                .map(|ptr| (member.arena.disk_id.clone(), ptr.page))
        })
        .collect::<BTreeSet<_>>();
    drop(tree);
    for (disk, page) in damaged {
        let at = page * PAGE_SIZE as u64 + 20;
        let mut byte = [0];
        backend.read_at(&disk, at, &mut byte).unwrap();
        byte[0] ^= 0xff;
        backend.write_at(&disk, at, &byte).unwrap();
        backend.flush_device(&disk).unwrap();
    }
    let mut tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    assert_eq!(tree.replica_health().current, 2);
    let report = tree.repair_stale().unwrap();
    assert!(report.values().all(|result| result.is_ok()), "{report:?}");
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    assert_eq!(tree.get(key.clone()).unwrap(), Some(vec![2; 12000]));
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![3; 12000]))]))
        .unwrap();
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap(), Some(vec![3; 12000]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_recovery_rebuilds_damaged_replicas_before_mutation() {
    let (_dir, backend, arenas) = fixture(5, 512);
    let faults = Arc::new(FaultBackend::new(backend.clone()));
    let key = TypedKey::new(1, b"data").unwrap();
    let next = TypedKey::new(1, b"next").unwrap();
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    faults
        .offline
        .lock()
        .extend(["disk-0003".to_owned(), "disk-0004".to_owned()]);
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![3; 12000]))]))
        .unwrap();
    let identity = tree.current;
    drop(tree);
    faults.offline.lock().clear();
    let tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    let mut damaged = BTreeSet::new();
    for member in &tree.members {
        match member.arena.disk_id.as_str() {
            "disk-0000" | "disk-0001" => {
                let root = member.roots[member.root_slot(identity).unwrap()].unwrap();
                damaged.insert((member.arena.disk_id.clone(), root.tree.unwrap().page));
            }
            "disk-0003" | "disk-0004" => {
                // Keep valid-looking catalog heads and certificates while
                // corrupting descendants of both retained roots.
                for root in member.roots.iter().flatten() {
                    let ptr = root.tree.unwrap();
                    let bytes = member.arena.read(&*backend, ptr.page).unwrap();
                    let node = super::wire::Node::<TypedKey>::decode(&bytes, ptr.hash).unwrap();
                    damaged.extend(
                        node.children()
                            .into_iter()
                            .map(|child| (member.arena.disk_id.clone(), child.page)),
                    );
                }
            }
            _ => {}
        }
    }
    drop(tree);
    for (disk, page) in damaged {
        let at = page * PAGE_SIZE as u64 + 20;
        let mut byte = [0];
        backend.read_at(&disk, at, &mut byte).unwrap();
        byte[0] ^= 0xff;
        backend.write_at(&disk, at, &byte).unwrap();
        backend.flush_device(&disk).unwrap();
    }
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    assert_eq!(tree.replica_health().current, 1);
    // The first mutation must restore a writable quorum from the certified
    // generation, not roll back or depend on the damaged previous graphs.
    tree.commit(&TypedChanges::from([(next.clone(), Some(vec![42]))]))
        .unwrap();
    assert_eq!(tree.txid(), identity.0 + 1);
    assert_eq!(tree.get(key.clone()).unwrap(), Some(vec![3; 12000]));
    assert_eq!(tree.get(next.clone()).unwrap(), Some(vec![42]));
    let audit = tree.audit_allocators();
    assert!(audit.values().all(Result::is_ok), "{audit:?}");
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap(), Some(vec![3; 12000]));
    assert_eq!(tree.get(next).unwrap(), Some(vec![42]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_damaged_body_member_is_repaired_before_mutation() {
    let (_dir, backend, arenas) = fixture(4, 512);
    let key = TypedKey::new(1, b"data").unwrap();
    let next = TypedKey::new(1, b"next").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    let identity = tree.current;
    let damaged = tree
        .members
        .iter()
        .find(|member| member.arena.disk_id == "disk-0000")
        .map(|member| {
            let slot = member.root_slot(identity).unwrap();
            let root = member.roots[slot].unwrap();
            let bytes = member
                .arena
                .read(&*backend, root.tree.unwrap().page)
                .unwrap();
            let node =
                super::wire::Node::<TypedKey>::decode(&bytes, root.tree.unwrap().hash).unwrap();
            node.children()
                .into_iter()
                .map(|child| child.page)
                .collect::<Vec<_>>()
        })
        .unwrap();
    assert!(!damaged.is_empty(), "fixture needs a multi-level tree");
    drop(tree);
    let disk = "disk-0000".to_owned();
    for page in damaged {
        let at = page * PAGE_SIZE as u64 + 20;
        let mut byte = [0];
        backend.read_at(&disk, at, &mut byte).unwrap();
        byte[0] ^= 0xff;
        backend.write_at(&disk, at, &byte).unwrap();
        backend.flush_device(&disk).unwrap();
    }
    // Drop the other retained root on a different member. Its certificate
    // remains readable, so the damaged body plus this missing root still look
    // like a shallow writable quorum of three even though only two replicas
    // can actually prepare a transaction.
    let missing = arenas
        .iter()
        .find(|arena| arena.disk_id == "disk-0003")
        .unwrap();
    backend
        .write_at(&missing.disk_id, missing.offset, &vec![0; 2 * PAGE_SIZE])
        .unwrap();
    backend.flush_device(&missing.disk_id).unwrap();
    let mut tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    // The damaged member still exposes a shallow root and certificate, so the
    // first mutation must rebuild it from the healthy quorum rather than
    // treating the certificate as proof of a readable replica.
    tree.commit(&TypedChanges::from([(next.clone(), Some(vec![42]))]))
        .unwrap();
    assert_eq!(tree.txid(), identity.0 + 1);
    assert_eq!(tree.get(key.clone()).unwrap(), Some(vec![2; 12000]));
    assert_eq!(tree.get(next.clone()).unwrap(), Some(vec![42]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_damaged_allocator_member_is_rebuilt_before_mutation() {
    let (_dir, backend, arenas) = fixture(4, 512);
    let key = TypedKey::new(1, b"data").unwrap();
    let next = TypedKey::new(1, b"next").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    let identity = tree.current;
    drop(tree);
    let disk = arenas
        .iter()
        .find(|arena| arena.disk_id == "disk-0000")
        .unwrap();
    let (data, _) = disk.views::<TypedKey>(&*backend).unwrap();
    // Destroy the reserved physical allocator area while leaving the logical
    // roots and certificates intact.
    backend
        .write_at(
            &disk.disk_id,
            disk.offset + data.length,
            &vec![0; (disk.length - data.length) as usize],
        )
        .unwrap();
    backend.flush_device(&disk.disk_id).unwrap();
    let missing = arenas
        .iter()
        .find(|arena| arena.disk_id == "disk-0003")
        .unwrap();
    backend
        .write_at(&missing.disk_id, missing.offset, &vec![0; 2 * PAGE_SIZE])
        .unwrap();
    backend.flush_device(&missing.disk_id).unwrap();
    let mut tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    tree.commit(&TypedChanges::from([(next.clone(), Some(vec![42]))]))
        .unwrap();
    assert_eq!(tree.txid(), identity.0 + 1);
    assert_eq!(tree.get(key.clone()).unwrap(), Some(vec![2; 12000]));
    assert_eq!(tree.get(next.clone()).unwrap(), Some(vec![42]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_repair_rebuilds_source_before_unrooted_replicas() {
    let (_dir, backend, arenas) = fixture(5, 512);
    let key = TypedKey::new(1, b"data").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    let identity = tree.current;
    let source = tree
        .members
        .iter()
        .find(|member| member.arena.disk_id == "disk-0004")
        .unwrap();
    let slot = source.root_slot(identity).unwrap();
    let source_arena = source.arena.clone();
    let source_other = source_arena.offset + ((1 - slot) as u64) * PAGE_SIZE as u64;
    drop(tree);

    // Leave the latest root only on the last configured member. Remove that
    // member's alternate retained root too, so it is readable but not yet
    // allocator-paired. The other members keep their certificates as member
    // evidence but lose both logical roots.
    for arena in &arenas {
        if arena.disk_id != source_arena.disk_id {
            backend
                .write_at(&arena.disk_id, arena.offset, &vec![0; 2 * PAGE_SIZE])
                .unwrap();
            backend.flush_device(&arena.disk_id).unwrap();
        }
    }
    backend
        .write_at(&source_arena.disk_id, source_other, &vec![0; PAGE_SIZE])
        .unwrap();
    backend.flush_device(&source_arena.disk_id).unwrap();

    let mut tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    let source = tree
        .members
        .iter()
        .find(|member| member.arena.disk_id == "disk-0004")
        .unwrap();
    assert!(!source.paired(slot), "fixture must start unpaired");
    assert!(source.allocator_healthy());

    // Repairs must establish a verified source before trying members that
    // need one, regardless of configured member order.
    let report = tree.repair_stale().unwrap();
    assert!(report.values().all(|result| result.is_ok()), "{report:?}");
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    assert_eq!(tree.get(key).unwrap(), Some(vec![2; 12000]));
}

#[test]
fn certified_corrupt_allocator_does_not_permit_unsafe_writes() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let key = TypedKey::new(1, b"data").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 4096]))]))
        .unwrap();
    drop(tree);
    for arena in &arenas {
        let (data, _) = arena.views::<TypedKey>(&*backend).unwrap();
        // Destroy the reserved physical allocator area, not the logical tree.
        backend
            .write_at(
                &arena.disk_id,
                arena.offset + data.length,
                &vec![0; (arena.length - data.length) as usize],
            )
            .unwrap();
        backend.flush_device(&arena.disk_id).unwrap();
    }
    let mut tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key.clone()).unwrap().unwrap(), vec![1; 4096]);
    // With no verified healthy peer, the allocator cannot be rebuilt. The
    // handle must fall back to read-only instead of publishing against an
    // untrusted physical map.
    let err = tree
        .commit(&TypedChanges::from([(key.clone(), Some(vec![2; 4096]))]))
        .unwrap_err();
    assert!(matches!(err, ArgosError::ReadonlyRequired(_)), "{err:?}");
    assert!(tree.replica_health().readonly.is_some());
    tree.set_deferred(true).unwrap();
    assert!(matches!(
        tree.commit_foreground(TypedChanges::from([(key.clone(), Some(vec![3; 4096]))])),
        Err(ArgosError::ReadonlyRequired(_))
    ));
    assert!(!tree.has_pending());
    assert!(!tree.replica_health().fenced);
    assert_eq!(tree.get(key).unwrap().unwrap(), vec![1; 4096]);
}

#[test]
fn certified_deferred_readonly_preserves_reads_and_rejects_new_edits() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let key = TypedKey::new(1, b"data").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 4096]))]))
        .unwrap();
    drop(tree);
    for arena in &arenas {
        let (data, _) = arena.views::<TypedKey>(&*backend).unwrap();
        backend
            .write_at(
                &arena.disk_id,
                arena.offset + data.length,
                &vec![0; (arena.length - data.length) as usize],
            )
            .unwrap();
        backend.flush_device(&arena.disk_id).unwrap();
    }
    let mut tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    tree.set_deferred(true).unwrap();
    // A shallow mount has not yet discovered the broken allocators.
    tree.commit_foreground(TypedChanges::from([(key.clone(), Some(vec![2; 4096]))]))
        .unwrap();
    assert!(tree.has_pending());
    let err = tree.flush_pending().unwrap_err();
    assert!(matches!(err, ArgosError::ReadonlyRequired(_)), "{err:?}");
    assert!(tree.replica_health().readonly.is_some());
    assert!(!tree.replica_health().fenced);
    // An acknowledged but unsynced edit must remain visible and dirty.
    assert!(tree.has_pending());
    assert_eq!(tree.get(key.clone()).unwrap().unwrap(), vec![2; 4096]);
    let err = tree
        .commit_foreground(TypedChanges::from([(key.clone(), Some(vec![3; 4096]))]))
        .unwrap_err();
    assert!(matches!(err, ArgosError::ReadonlyRequired(_)), "{err:?}");
    assert_eq!(tree.get(key.clone()).unwrap().unwrap(), vec![2; 4096]);
    assert!(matches!(
        tree.flush_pending(),
        Err(ArgosError::ReadonlyRequired(_))
    ));
    assert!(!tree.replica_health().fenced);
    assert_eq!(tree.get_durable(key).unwrap().unwrap(), vec![1; 4096]);
}

#[test]
fn certified_recovery_checks_allocator_descendants_before_reusing_replica() {
    let (_dir, backend, arenas) = fixture(4, 4096);
    let key = TypedKey::new(1, b"data").unwrap();
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![1; 12000]))]))
        .unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![2; 12000]))]))
        .unwrap();
    let identity = tree.current;
    drop(tree);

    // Destroy allocator leaf pages without touching their authenticated
    // parent or the logical tree. The shallow mount must still succeed.
    let arena = &arenas[0];
    let (data, _) = arena.views::<TypedKey>(&*backend).unwrap();
    let mut damaged = 0;
    for at in (arena.offset + data.length..arena.offset + arena.length).step_by(PAGE_SIZE) {
        let mut head = [0; 10];
        backend.read_at(&arena.disk_id, at, &mut head).unwrap();
        if &head[..8] == b"ARGAL003" && head[8] == 0 {
            backend
                .write_at(&arena.disk_id, at, &[0; PAGE_SIZE])
                .unwrap();
            damaged += 1;
        }
    }
    assert!(damaged > 0);
    backend.flush_device(&arena.disk_id).unwrap();
    let mut tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.current, identity);
    assert!(
        tree.members[0].allocator_healthy(),
        "fixture must keep allocator heads intact"
    );
    let report = tree.repair_stale().unwrap();
    assert!(
        report.get("disk-0000").is_some_and(|result| result.is_ok()),
        "{report:?}"
    );
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    assert_eq!(tree.get(key).unwrap().unwrap(), vec![2; 12000]);
}

#[test]
fn certified_feature_negotiation_is_bound_to_latest_certified_root() {
    for (ro, incompatible) in [(true, false), (false, true)] {
        let (_dir, backend, arenas) = fixture(3, 128);
        let key = TypedKey::new(1, b"key").unwrap();
        let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
        tree.commit(&TypedChanges::from([(key.clone(), Some(b"old".to_vec()))]))
            .unwrap();
        tree.commit(&TypedChanges::from([(key.clone(), Some(b"new".to_vec()))]))
            .unwrap();
        for member in &tree.members {
            let slot = member.root_slot(tree.current).unwrap();
            let mut root = member.roots[slot].unwrap();
            let features = &mut root.physical.as_mut().unwrap().features;
            if ro {
                features.ro_compat |= 1 << 40;
            }
            if incompatible {
                features.incompat |= 1 << 40;
            }
            let identity = member_identity(tree.namespace, &member.arena.disk_id);
            for (index, certificate) in [(slot, false), (slot + 2, true)] {
                member
                    .arena
                    .write(
                        &*backend,
                        index as u64,
                        &root.encode::<TypedKey>(identity, member.arena.pages(), certificate),
                    )
                    .unwrap();
            }
            backend.flush_device(&member.arena.disk_id).unwrap();
        }
        drop(tree);
        if ro {
            assert!(matches!(
                TypedMetadata::open(backend.clone(), POOL, arenas.clone()),
                Err(ArgosError::ReadonlyRequired(_))
            ));
            let reader = CertifiedReader::<TypedKey>::open(backend, POOL, arenas).unwrap();
            assert_eq!(reader.get(key).unwrap().unwrap(), b"new");
        } else {
            assert!(matches!(
                TypedMetadata::open(backend.clone(), POOL, arenas.clone()),
                Err(ArgosError::IncompatibleFormat(_))
            ));
            assert!(matches!(
                CertifiedReader::<TypedKey>::open(backend, POOL, arenas),
                Err(ArgosError::IncompatibleFormat(_))
            ));
        }
    }
}

#[test]
fn certified_record_cache_is_bounded_and_reuses_positive_and_negative_lookups() {
    use super::typed::RecordRead;
    let (_dir, backend, arenas) = fixture(1, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let key = TypedKey::new(1, b"hot").unwrap();
    let absent = TypedKey::new(1, b"missing").unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![7; 512]))]))
        .unwrap();
    let cache = RecordCache::new(&tree, 4096);
    assert_eq!(
        cache.get_record(key.clone()).unwrap().unwrap(),
        vec![7; 512]
    );
    assert!(cache.get_record(absent.clone()).unwrap().is_none());
    let reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..50 {
        assert!(cache.get_record(key.clone()).unwrap().is_some());
        assert!(cache.get_record(absent.clone()).unwrap().is_none());
    }
    assert_eq!(
        faults.read_calls.load(std::sync::atomic::Ordering::Relaxed),
        reads
    );
    for i in 0..100u64 {
        assert!(cache
            .get_record(TypedKey::new(2, &i.to_be_bytes()).unwrap())
            .unwrap()
            .is_none());
    }
    let info = cache.info();
    assert!(info.charged_bytes <= 4096 && info.entries < 32 && info.hits == 100);
}

#[test]
#[ignore = "large V3 standalone metadata engine cold-open regression"]
fn certified_294k_records_writable_mount_is_path_bounded() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(1, 32768);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let changes = (1..=294_000u64)
        .map(|ino| {
            (
                Domain::Inode.inode_prefix(ino),
                Some(vec![(ino % 251) as u8; 128]),
            )
        })
        .collect();
    let start = std::time::Instant::now();
    let initial = tree.commit(&changes).unwrap();
    let build = start.elapsed();
    drop(changes);
    drop(tree);
    faults
        .read_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let start = std::time::Instant::now();
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas).unwrap();
    let elapsed = start.elapsed();
    let reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    let key = Domain::Inode.inode_prefix(147_000);
    let edited = tree
        .commit(&TypedChanges::from([(
            key.clone(),
            Some(b"changed".to_vec()),
        )]))
        .unwrap();
    assert_eq!(tree.get(key).unwrap().unwrap(), b"changed");
    assert!(reads <= 8);
    assert!(edited.members["disk-0000"].pages_written <= 24);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    eprintln!("V3 294k records: initial {} pages ({build:?}), writable open {reads} read requests ({elapsed:?}), edit {:?}",initial.members["disk-0000"].pages_written,edited.members["disk-0000"]);
}

#[test]
#[ignore = "million-record V3 standalone metadata engine cold-open regression"]
fn certified_million_records_writable_mount_is_path_bounded() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(1, 131072);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let changes = (1..=1_000_000u64)
        .map(|ino| {
            (
                Domain::Inode.inode_prefix(ino),
                Some(vec![(ino % 251) as u8; 128]),
            )
        })
        .collect();
    let start = std::time::Instant::now();
    let initial = tree.commit(&changes).unwrap();
    let build = start.elapsed();
    drop(changes);
    drop(tree);
    faults
        .read_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let start = std::time::Instant::now();
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas).unwrap();
    let elapsed = start.elapsed();
    let reads = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    let key = Domain::Inode.inode_prefix(500_000);
    let edited = tree
        .commit(&TypedChanges::from([(
            key.clone(),
            Some(b"changed".to_vec()),
        )]))
        .unwrap();
    assert_eq!(tree.get(key).unwrap().unwrap(), b"changed");
    assert!(reads <= 8);
    assert!(edited.members["disk-0000"].pages_written <= 24);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    eprintln!("V3 1M records: initial {} pages ({build:?}), writable open {reads} read requests ({elapsed:?}), edit {:?}",initial.members["disk-0000"].pages_written,edited.members["disk-0000"]);
}

#[test]
fn certified_catalog_independent_domains_and_atomic_cross_domain_updates() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 4096);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let keys = [
        Domain::Inode.inode_prefix(1),
        Domain::Dirent.inode_name(1, b"x").unwrap(),
        Domain::Block.inode_offset(2, 0),
        TypedKey::new(65535, b"extension").unwrap(),
    ];
    tree.commit(
        &keys
            .iter()
            .cloned()
            .map(|key| (key, Some(vec![1; 128])))
            .collect(),
    )
    .unwrap();
    let catalog = |tree: &TypedMetadata| {
        let member = &tree.members[0];
        let slot = member.root_slot(tree.current).unwrap();
        let root = member.roots[slot].unwrap().tree.unwrap();
        let mut bytes = [0; PAGE_SIZE];
        backend
            .read_at(
                &member.arena.disk_id,
                member.arena.offset + root.page * PAGE_SIZE as u64,
                &mut bytes,
            )
            .unwrap();
        match wire::Node::<TypedKey>::decode(&bytes, root.hash).unwrap() {
            wire::Node::Catalog(roots) => roots.into_iter().collect::<BTreeMap<_, _>>(),
            _ => panic!("missing catalog"),
        }
    };
    let before = catalog(&tree);
    assert_eq!(before.len(), 4);
    tree.commit(&TypedChanges::from([
        (keys[0].clone(), Some(b"updated".to_vec())),
        (keys[2].clone(), None),
    ]))
    .unwrap();
    let after = catalog(&tree);
    assert_eq!(after.len(), 3);
    assert_ne!(after[&keys[0].domain()], before[&keys[0].domain()]);
    assert_eq!(after[&keys[1].domain()], before[&keys[1].domain()]);
    assert_eq!(after[&keys[3].domain()], before[&keys[3].domain()]);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(keys[0].clone()).unwrap().unwrap(), b"updated");
    assert!(tree.get(keys[2].clone()).unwrap().is_none());
    assert!(tree.get(keys[3].clone()).unwrap().is_some());
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_runtime_cache_retains_unchanged_keys_and_invalidates_mutations() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 256);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let a = Domain::Inode.inode_prefix(1);
    let b = Domain::Inode.inode_prefix(2);
    let c = Domain::Inode.inode_prefix(3);
    tree.commit(&TypedChanges::from([
        (a.clone(), Some(b"original".to_vec())),
        (b.clone(), Some(b"unchanged".to_vec())),
    ]))
    .unwrap();
    tree.set_point_cache_budget(4096);
    assert_eq!(tree.get(a.clone()).unwrap(), Some(b"original".to_vec()));
    assert_eq!(tree.get(b.clone()).unwrap(), Some(b"unchanged".to_vec()));
    assert_eq!(tree.get(c.clone()).unwrap(), None);
    let read_calls = || faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
    let before = read_calls();
    assert_eq!(tree.get(b.clone()).unwrap(), Some(b"unchanged".to_vec()));
    assert_eq!(read_calls(), before);
    tree.commit(&TypedChanges::from([
        (a.clone(), None),
        (c.clone(), Some(b"created".to_vec())),
    ]))
    .unwrap();
    let before = read_calls();
    assert_eq!(tree.get(b.clone()).unwrap(), Some(b"unchanged".to_vec()));
    assert_eq!(read_calls(), before);
    assert_eq!(tree.get(a.clone()).unwrap(), None);
    assert_eq!(tree.get(c.clone()).unwrap(), Some(b"created".to_vec()));
    assert!(tree.point_cache_info().charged_bytes <= 4096);
    // Certificate failures must never expose even a cached positive hit.
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(tree
        .commit(&TypedChanges::from([(b.clone(), Some(b"maybe".to_vec()))]))
        .is_err());
    assert!(tree.get(b).is_err());
    faults.failures.lock().clear();
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.point_cache_info().entries, 0);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_repair_current_root_with_abandoned_alternate_preserves_identity() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 256);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let key = Domain::Inode.inode_prefix(7);
    tree.commit(&TypedChanges::from([(
        key.clone(),
        Some(b"committed".to_vec()),
    )]))
    .unwrap();
    let identity = tree.current;
    let slot = tree.members[0].root_slot(identity).unwrap();
    // Persist a valid newer root on just one voter, but never certify it.
    let plan = tree.members[0]
        .prepare(
            &*backend,
            slot,
            identity.0 + 1,
            &TypedChanges::from([(key.clone(), Some(b"abandoned".to_vec()))]),
            None,
            false,
        )
        .unwrap();
    tree.members[0].write_body(&*backend, &plan).unwrap();
    tree.members[0]
        .publish(&*backend, tree.namespace, plan)
        .unwrap();
    drop(tree);
    let mut tree = TypedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.current, identity);
    assert!(tree.audit_allocators()["disk-0000"].is_err());
    let reports = tree.repair_stale().unwrap();
    assert!(reports["disk-0000"].is_ok());
    assert_eq!(tree.current, identity);
    assert_eq!(tree.get(key.clone()).unwrap().unwrap(), b"committed");
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let mut tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.current, identity);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    tree.commit(&TypedChanges::from([(key.clone(), Some(b"next".to_vec()))]))
        .unwrap();
    assert_eq!(tree.get(key).unwrap().unwrap(), b"next");
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_overlay_scan_publication_and_failure() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let k = |i| Domain::Inode.inode_prefix(i);
    tree.commit(&TypedChanges::from([
        (k(1), Some(vec![1])),
        (k(3), Some(vec![3])),
        (k(5), Some(vec![5])),
    ]))
    .unwrap();
    let before = tree.txid();
    let hash = tree.root_hash();
    tree.set_point_cache_budget(4096);
    tree.set_deferred(true).unwrap();
    tree.commit_foreground(TypedChanges::from([
        (k(1), None),
        (k(2), Some(vec![2])),
        (k(3), Some(vec![33])),
        (k(4), Some(vec![4])),
    ]))
    .unwrap();
    assert_eq!(tree.txid(), before);
    assert_eq!(tree.root_hash(), hash);
    assert_eq!(tree.get(k(1)).unwrap(), None);
    assert_eq!(tree.get(k(3)).unwrap(), Some(vec![33]));
    assert_eq!(tree.get_durable(k(3)).unwrap(), Some(vec![3]));
    let mut w = ScanWindow {
        start: Bound::Included(k(1)),
        end: Bound::Included(k(5)),
        max_records: 2,
        max_bytes: 4096,
        order: ScanOrder::Ascending,
    };
    let page = tree.scan(&w).unwrap();
    assert_eq!(page.records, vec![(k(2), vec![2]), (k(3), vec![33])]);
    assert!(page.more);
    w.order = ScanOrder::Descending;
    assert_eq!(
        tree.scan(&w).unwrap().records,
        vec![(k(5), vec![5]), (k(4), vec![4])]
    );
    tree.commit_foreground(TypedChanges::from([(k(2), None), (k(6), Some(vec![6]))]))
        .unwrap();
    assert_eq!(tree.get(k(2)).unwrap(), None);
    tree.flush_pending().unwrap();
    assert_eq!(tree.txid(), before + 1);
    assert_eq!(tree.get(k(3)).unwrap(), Some(vec![33]));
    assert_eq!(tree.get(k(1)).unwrap(), None);
    tree.commit_foreground(TypedChanges::from([(k(3), Some(vec![99]))]))
        .unwrap();
    *faults.failures.lock() = arenas
        .iter()
        .map(|a| (a.disk_id.clone(), Phase::Certificate))
        .collect();
    assert!(tree.flush_pending().is_err());
    assert!(tree.get(k(3)).is_err());
    faults.failures.lock().clear();
    drop(tree);
    let tree = TypedMetadata::open(faults, POOL, arenas).unwrap();
    assert!(matches!(
        tree.get(k(3)).unwrap().as_deref(),
        Some([33]) | Some([99])
    ));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_verified_cache_tracks_edits_and_reused_pages() {
    use super::typed::{decode_record, encode_record, Domain};
    use std::cell::Cell;
    let (_dir, backend, arenas) = fixture(1, 512);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.set_point_cache_budget(16 * 1024);
    tree.set_deferred(true).unwrap();
    let key = Domain::Inode.inode_prefix(1);
    let calls = Cell::new(0);
    let load = |bytes: &[u8]| -> Result<u64> {
        calls.set(calls.get() + 1);
        decode_record(bytes)
    };
    for epoch in 0..20u64 {
        tree.commit_foreground(TypedChanges::from([(
            key.clone(),
            Some(encode_record(&epoch).unwrap()),
        )]))
        .unwrap();
        let before = calls.get();
        assert_eq!(tree.cached_verified(key.clone(), load).unwrap(), epoch);
        assert_eq!(tree.cached_verified(key.clone(), load).unwrap(), epoch);
        assert_eq!(calls.get(), before + 1);
        tree.flush_pending().unwrap();
        assert_eq!(tree.cached_verified(key.clone(), load).unwrap(), epoch);
        assert_eq!(
            calls.get(),
            before + 1,
            "certification must retain verified overlay values"
        );
        assert!(tree.audit_allocators().values().all(Result::is_ok));
    }
    tree.commit_foreground(TypedChanges::from([(key.clone(), None)]))
        .unwrap();
    assert!(tree.cached_verified(key.clone(), load).is_err());
    tree.flush_pending().unwrap();
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap(), None);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_seek_matches_three_layer_ordered_model() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(1, 512);
    let mut tree = TypedMetadata::format(backend, POOL, arenas).unwrap();
    let key = |n| Domain::Inode.inode_prefix(n);
    let mut model = BTreeMap::new();
    let mut base = TypedChanges::new();
    for n in (0..64).step_by(2) {
        base.insert(key(n), Some(vec![n as u8]));
        model.insert(key(n), vec![n as u8]);
    }
    tree.commit(&base).unwrap();
    tree.set_deferred(true).unwrap();
    let mut pending = TypedChanges::new();
    for n in 0..64 {
        if n % 5 == 0 {
            pending.insert(key(n), None);
            model.remove(&key(n));
        } else if n % 3 == 0 {
            pending.insert(key(n), Some(vec![100 + n as u8]));
            model.insert(key(n), vec![100 + n as u8]);
        }
    }
    tree.commit_foreground(pending).unwrap();
    let mut local = TypedChanges::new();
    for n in 0..64 {
        if n % 7 == 0 {
            local.insert(key(n), None);
            model.remove(&key(n));
        } else if n % 4 == 0 {
            local.insert(key(n), Some(vec![180 + n as u8]));
            model.insert(key(n), vec![180 + n as u8]);
        }
    }
    for start in (0..64).step_by(3) {
        for end in start..64 {
            for order in [ScanOrder::Ascending, ScanOrder::Descending] {
                for inclusive in [true, false] {
                    let window = ScanWindow {
                        start: if inclusive {
                            Bound::Included(key(start))
                        } else {
                            Bound::Excluded(key(start))
                        },
                        end: Bound::Included(key(end)),
                        max_records: 1,
                        max_bytes: 4096,
                        order,
                    };
                    let mut matches = model.iter().filter(|(k, _)| {
                        (if inclusive {
                            **k >= key(start)
                        } else {
                            **k > key(start)
                        }) && **k <= key(end)
                    });
                    let expected = if order == ScanOrder::Ascending {
                        matches.next()
                    } else {
                        matches.next_back()
                    };
                    assert_eq!(
                        tree.seek_with_overlay(&window, &local).unwrap(),
                        expected.map(|(k, v)| (k.clone(), v.clone()))
                    );
                }
            }
        }
    }
}

#[test]
fn binary_record_rejects_wrong_version_trailing_and_truncated_bytes() {
    use super::typed::{decode_record, encode_binary_record};
    let value = (u128::MAX, vec![0u8, 1, 250, 255], Some(91u64));
    let record = encode_binary_record(&value).unwrap();
    assert_eq!(
        decode_record::<(u128, Vec<u8>, Option<u64>)>(&record).unwrap(),
        value
    );
    let mut malformed = record.clone();
    malformed[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(decode_record::<(u128, Vec<u8>, Option<u64>)>(&malformed).is_err());
    let mut malformed = record.clone();
    malformed.push(0);
    let len = (malformed.len() - 12) as u32;
    malformed[8..12].copy_from_slice(&len.to_le_bytes());
    assert!(decode_record::<(u128, Vec<u8>, Option<u64>)>(&malformed).is_err());
    assert!(decode_record::<(u128, Vec<u8>, Option<u64>)>(&record[..record.len() - 1]).is_err());
}

#[test]
fn certified_partial_arena_exhaustion_is_enospc_and_recovers() {
    use super::typed::Domain;
    let (_dir, backend, mut arenas) = fixture(3, 1024);
    for arena in &mut arenas[..2] {
        arena.length = 128 * PAGE_SIZE as u64;
    }
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let key = |n| Domain::Inode.inode_prefix(n);
    let value = vec![0x5a; 1500];
    let mut n = 1;
    loop {
        let before = tree.txid();
        match tree.commit(&TypedChanges::from([(key(n), Some(value.clone()))])) {
            Ok(_) => n += 1,
            Err(error) => {
                assert!(matches!(error, ArgosError::DiskFull { .. }), "{error:?}");
                assert_eq!(tree.txid(), before);
                break;
            }
        }
        assert!(n < 1000);
    }
    let health = tree.replica_health();
    assert!(!health.fenced);
    assert_eq!(health.current, 3);
    assert_eq!(health.last_member_errors.len(), 2);
    assert_eq!(tree.get(key(n)).unwrap(), None);
    for old in 1..9 {
        tree.commit(&TypedChanges::from([(key(old), None)]))
            .unwrap();
    }
    tree.commit(&TypedChanges::from([(key(n), Some(value.clone()))]))
        .unwrap();
    assert_eq!(tree.replica_health().certified, 3);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key(n)).unwrap(), Some(value));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_capacity_rejection_preserves_acknowledged_overlay() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 512);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let key = |n| Domain::Inode.inode_prefix(n);
    tree.commit(&TypedChanges::from([(key(1), Some(vec![1]))]))
        .unwrap();
    tree.set_deferred(true).unwrap();
    let generation = tree.txid();
    tree.commit_foreground(TypedChanges::from([(key(2), Some(vec![2]))]))
        .unwrap();
    assert_eq!(tree.txid(), generation);
    let error = tree
        .commit_foreground(TypedChanges::from([
            (key(2), Some(vec![99])),
            (key(3), Some(vec![0x55; 3 * 1024 * 1024])),
        ]))
        .unwrap_err();
    assert!(matches!(error, ArgosError::DiskFull { .. }), "{error:?}");
    assert!(!tree.replica_health().fenced);
    assert_eq!(tree.txid(), generation);
    assert_eq!(tree.get(key(2)).unwrap(), Some(vec![2]));
    assert_eq!(tree.get(key(3)).unwrap(), None);
    tree.flush_pending().unwrap();
    assert_eq!(tree.txid(), generation + 1);
    tree.commit_foreground(TypedChanges::from([(key(4), Some(vec![4]))]))
        .unwrap();
    tree.flush_pending().unwrap();
    drop(tree);
    let tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key(2)).unwrap(), Some(vec![2]));
    assert_eq!(tree.get(key(3)).unwrap(), None);
    assert_eq!(tree.get(key(4)).unwrap(), Some(vec![4]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_background_enospc_retains_pending_work() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 256);
    let mut tree = TypedMetadata::format(backend, POOL, arenas).unwrap();
    let key = |n| Domain::Inode.inode_prefix(n);
    tree.commit(&TypedChanges::from([(key(1), Some(vec![1]))]))
        .unwrap();
    tree.set_deferred(true).unwrap();
    // Simulate a batch that exceeds the pressure estimate. A known prepare
    // failure must preserve the visible workset rather than fence/discard it.
    tree.stage_foreground(
        ForegroundChanges {
            reclaim: false,
            changes: TypedChanges::from([
                (key(2), Some(vec![2])),
                (key(3), Some(vec![7; 2 * 1024 * 1024])),
            ]),
            discarded: BTreeSet::new(),
            verified: DecodedCache::default(),
            inodes: BTreeMap::new(),
            entries: BTreeMap::new(),
            mappings: BTreeMap::new(),
            materialize_inodes: None,
        },
        Vec::new(),
    )
    .unwrap();
    let error = tree.flush_pending().unwrap_err();
    assert!(matches!(error, ArgosError::DiskFull { .. }), "{error:?}");
    assert!(!tree.replica_health().fenced);
    assert!(tree.has_pending());
    assert_eq!(tree.get(key(2)).unwrap(), Some(vec![2]));
    assert_eq!(tree.get(key(3)).unwrap().unwrap().len(), 2 * 1024 * 1024);
    tree.commit_foreground(TypedChanges::from([(key(3), None)]))
        .unwrap();
    tree.flush_pending().unwrap();
    assert_eq!(tree.get_durable(key(2)).unwrap(), Some(vec![2]));
    assert_eq!(tree.get_durable(key(3)).unwrap(), None);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_entry_workset_undo_restores_accepted_names() {
    let (_dir, backend, arenas) = fixture(3, 512);
    let mut tree = TypedMetadata::format(backend, POOL, arenas).unwrap();
    tree.set_deferred(true).unwrap();
    let old = ("live".to_owned(), 1, b"accepted".to_vec());
    let new = ("live".to_owned(), 1, b"rejected".to_vec());
    let other = ("live".to_owned(), 1, b"retained".to_vec());
    let mapping_key = (
        "live".to_owned(),
        objects::BlockKey {
            inode: 2,
            offset: 0,
        },
    );
    let digest = crate::util::digest(b"pending");
    let mapping = objects::DataBlock {
        object: 42,
        revision: 1,
        storage_class: crate::types::StorageTier::Warm,
        ptr: super::block_tree::ptr::BlockPtr {
            block_id: 42,
            birth_txid: 1,
            k: 1,
            m: 0,
            logical_size: 512,
            physical_size: 512,
            shard_size: 512,
            compression: crate::types::Compression::None,
            digest_alg: super::block_tree::ptr::BlockDigestAlg::Blake3,
            key_epoch: 0,
            nonce: Vec::new(),
            payload_digest: digest,
            logical_digest: digest,
            shards: vec![super::block_tree::ptr::ShardPtr {
                slot: 0,
                disk_id: "disk-0000".into(),
                offset: 4096,
                length: 4096,
                digest,
            }],
        },
        external_layout: None,
    };
    let initial = ForegroundChanges {
        reclaim: false,
        changes: TypedChanges::new(),
        discarded: BTreeSet::new(),
        verified: DecodedCache::default(),
        inodes: BTreeMap::new(),
        entries: BTreeMap::from([(old.clone(), Some(2)), (other.clone(), Some(3))]),
        mappings: BTreeMap::from([(mapping_key.clone(), Some(mapping.clone()))]),
        materialize_inodes: None,
    };
    tree.stage_foreground(initial, Vec::new()).unwrap();
    let bytes = tree.pending_entry_bytes;
    let ops = tree.pending_ops;
    let update = ForegroundChanges {
        reclaim: false,
        changes: TypedChanges::new(),
        discarded: BTreeSet::new(),
        verified: DecodedCache::default(),
        inodes: BTreeMap::new(),
        entries: BTreeMap::from([(old.clone(), None), (new.clone(), Some(4))]),
        mappings: BTreeMap::from([(mapping_key.clone(), None)]),
        materialize_inodes: None,
    };
    let undo = tree.pending_undo(&update);
    tree.stage_foreground(update, Vec::new()).unwrap();
    assert!(!tree.pending_entries.contains_key(&old));
    assert_eq!(tree.pending_entries.get(&new), Some(&4));
    assert!(!tree.pending_mappings.contains_key(&mapping_key));
    tree.restore_pending(undo);
    assert_eq!(tree.pending_mappings.get(&mapping_key), Some(&mapping));
    assert_eq!(tree.pending_entries.get(&old), Some(&2));
    assert_eq!(tree.pending_entries.get(&other), Some(&3));
    assert!(!tree.pending_entries.contains_key(&new));
    assert_eq!(tree.pending_entry_bytes, bytes);
    assert_eq!(tree.pending_ops, ops);
}

#[test]
fn record_schema_evolves_independently_and_keeps_golden_bytes() {
    use super::typed::{
        decode_record, decode_record_schema, encode_binary_record, encode_binary_record_schema,
        encode_record_schema, record_schema,
    };
    let old = encode_binary_record(&(7u64, true)).unwrap();
    assert_eq!(&old, b"ARV3\x02\x00\x02\x00\x02\x00\x00\x00\x07\x01");
    let new = encode_binary_record_schema(3, &(7u64, true, 99u64)).unwrap();
    let convert = |bytes: &[u8]| -> crate::error::Result<(u64, bool, u64)> {
        match record_schema(bytes)? {
            2 => {
                let (a, b) = decode_record_schema::<(u64, bool)>(2, bytes)?;
                Ok((a, b, 0))
            }
            3 => decode_record_schema(3, bytes),
            version => Err(ArgosError::IncompatibleFormat(format!(
                "unsupported test schema {version}"
            ))),
        }
    };
    assert_eq!(convert(&old).unwrap(), (7, true, 0));
    assert_eq!(convert(&new).unwrap(), (7, true, 99));
    assert!(decode_record::<(u64, bool)>(&new).is_err());
    assert_eq!(
        decode_record_schema::<u64>(4, &encode_record_schema(4, &42u64).unwrap()).unwrap(),
        42
    );
    assert!(convert(&encode_binary_record_schema(4, &0u64).unwrap()).is_err());
}

#[cfg(feature = "sha256-checksums")]
#[test]
fn metadata_digest_upgrade_preserves_snapshots_and_mixed_pages() {
    use super::wire::PageDigest;
    let (_dir, backend, arenas) = fixture(3, 2048);
    let mut tree = TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let a = TypedKey::new(1, b"a").unwrap();
    let b = TypedKey::new(2, b"b").unwrap();
    tree.commit(&TypedChanges::from([(a.clone(), Some(vec![7; 8192]))]))
        .unwrap();
    tree.create_snapshot("before").unwrap();
    let old = tree.root_hash();
    tree.set_digest_algorithm("sha256").unwrap();
    assert_ne!(old, tree.root_hash());
    let upgraded = tree.txid();
    tree.set_digest_algorithm("sha256").unwrap();
    assert_eq!(upgraded, tree.txid());
    tree.commit(&TypedChanges::from([(b.clone(), Some(vec![8; 8192]))]))
        .unwrap();
    let member = &tree.members[0];
    let root = member.roots[member.root_slot(tree.current).unwrap()].unwrap();
    let page = member
        .arena
        .read(&*backend, root.tree.unwrap().page)
        .unwrap();
    assert_eq!(
        PageDigest::from_page::<TypedKey>(&page).unwrap(),
        PageDigest::Sha256
    );
    let capabilities = tree.features().unwrap().incompat;
    tree.set_digest_algorithm("blake3").unwrap();
    assert_eq!(tree.features().unwrap().incompat, capabilities);
    let c = TypedKey::new(3, b"back").unwrap();
    tree.commit(&TypedChanges::from([(c.clone(), Some(vec![9; 8192]))]))
        .unwrap();
    let member = &tree.members[0];
    let root = member.roots[member.root_slot(tree.current).unwrap()].unwrap();
    let page = member
        .arena
        .read(&*backend, root.tree.unwrap().page)
        .unwrap();
    assert_eq!(
        PageDigest::from_page::<TypedKey>(&page).unwrap(),
        PageDigest::Blake3
    );
    let digest = tree.root_hash();
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let reader = CertifiedReader::<TypedKey>::open(backend.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(reader.get(a.clone()).unwrap().unwrap(), vec![7; 8192]);
    assert_eq!(reader.get(b.clone()).unwrap().unwrap(), vec![8; 8192]);
    drop(reader);
    let mut tree = TypedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.root_hash(), digest);
    assert_eq!(tree.get(a).unwrap().unwrap(), vec![7; 8192]);
    assert_eq!(tree.get(b).unwrap().unwrap(), vec![8; 8192]);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    tree.delete_snapshot("before").unwrap();
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn staged_transfer_body_failure_preserves_source_and_requires_quorum() {
    for failed in [1, 2] {
        let (_dir, backend, all) = fixture(3, 4096);
        let faults = Arc::new(FaultBackend::new(backend));
        let source_arenas: Vec<_> = all
            .iter()
            .map(|a| Arena {
                length: a.length / 2,
                ..a.clone()
            })
            .collect();
        let target_arenas: Vec<_> = all
            .iter()
            .map(|a| Arena {
                offset: a.length / 2,
                length: a.length / 2,
                ..a.clone()
            })
            .collect();
        let key = TypedKey::new(1, b"transfer").unwrap();
        let value = vec![7; 8192];
        let mut source =
            TypedMetadata::format(faults.clone(), POOL, source_arenas.clone()).unwrap();
        source
            .commit(&TypedChanges::from([(key.clone(), Some(value.clone()))]))
            .unwrap();
        let snapshot = source.create_snapshot("before-transfer").unwrap();
        let identity = source.root_hash();
        let mut target =
            TypedMetadata::format(faults.clone(), POOL, target_arenas.clone()).unwrap();
        let empty_identity = target.root_hash();
        *faults.failures.lock() = (0..failed)
            .map(|i| (format!("disk-{i:04}"), Phase::Body))
            .collect();
        let result = target.transfer_from(&mut source);
        faults.failures.lock().clear();
        if failed == 1 {
            let report = result.unwrap();
            assert_eq!(report.members.len(), 2);
            assert_eq!(report.failures.len(), 1);
            assert!(report.members.values().all(|io| io.pages_written > 1));
            assert_eq!(target.root_hash(), identity);
            assert_eq!(
                target.snapshot_info("before-transfer").unwrap(),
                Some(snapshot)
            );
            assert_eq!(target.get(key.clone()).unwrap(), Some(value.clone()));
        } else {
            assert!(result.is_err());
            assert_eq!(target.root_hash(), empty_identity);
        }
        drop(target);
        drop(source);
        let target = TypedMetadata::open(faults.clone(), POOL, target_arenas).unwrap();
        assert_eq!(
            target.root_hash(),
            if failed == 1 {
                identity
            } else {
                empty_identity
            }
        );
        let source = TypedMetadata::open(faults, POOL, source_arenas).unwrap();
        assert_eq!(source.root_hash(), identity);
        assert_eq!(source.get(key).unwrap(), Some(value));
        assert!(source.audit_allocators().values().all(Result::is_ok));
    }
}

#[cfg(feature = "sha256-checksums")]
#[test]
fn metadata_digest_upgrade_transfers_mixed_graph_and_features() {
    let (_dir, backend, all) = fixture(3, 4096);
    let source_arenas: Vec<_> = all
        .iter()
        .map(|a| Arena {
            length: a.length / 2,
            ..a.clone()
        })
        .collect();
    let target_arenas: Vec<_> = all
        .iter()
        .map(|a| Arena {
            offset: a.length / 2,
            length: a.length / 2,
            ..a.clone()
        })
        .collect();
    let mut source = TypedMetadata::format(backend.clone(), POOL, source_arenas).unwrap();
    let a = TypedKey::new(1, b"old").unwrap();
    let b = TypedKey::new(2, b"new").unwrap();
    source
        .commit(&TypedChanges::from([(a.clone(), Some(vec![1; 8192]))]))
        .unwrap();
    let snapshot = source.create_snapshot("old").unwrap();
    source.set_digest_algorithm("sha256").unwrap();
    source
        .commit(&TypedChanges::from([(b.clone(), Some(vec![2; 8192]))]))
        .unwrap();
    let identity = source.root_hash();
    let mut target = TypedMetadata::format(backend.clone(), POOL, target_arenas.clone()).unwrap();
    target.transfer_from(&mut source).unwrap();
    assert_eq!(target.root_hash(), identity);
    assert_eq!(target.features().unwrap(), source.features().unwrap());
    assert_eq!(target.snapshot_info("old").unwrap(), Some(snapshot));
    assert_eq!(target.get(a.clone()).unwrap(), Some(vec![1; 8192]));
    assert_eq!(target.get(b.clone()).unwrap(), Some(vec![2; 8192]));
    assert!(target.audit_allocators().values().all(Result::is_ok));
    drop(target);
    let target = TypedMetadata::open(backend, POOL, target_arenas).unwrap();
    assert_eq!(target.root_hash(), identity);
    assert_eq!(target.features().unwrap(), source.features().unwrap());
}

#[cfg(feature = "sha256-checksums")]
#[test]
fn metadata_digest_upgrade_failure_preserves_certified_state() {
    let (_dir, backend, arenas) = fixture(3, 1024);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let key = TypedKey::new(1, b"value").unwrap();
    tree.commit(&TypedChanges::from([(key.clone(), Some(vec![3; 8192]))]))
        .unwrap();
    let old = tree.features().unwrap();
    let old_hash = tree.root_hash();
    *faults.failures.lock() = BTreeMap::from([
        ("disk-0001".into(), Phase::Root),
        ("disk-0002".into(), Phase::Root),
    ]);
    assert!(tree.set_digest_algorithm("sha256").is_err());
    faults.failures.lock().clear();
    drop(tree);
    let mut tree = TypedMetadata::open(faults.clone(), POOL, arenas).unwrap();
    assert_eq!(tree.features().unwrap(), old);
    assert_eq!(tree.root_hash(), old_hash);
    assert_eq!(tree.get(key.clone()).unwrap(), Some(vec![3; 8192]));
    tree.set_digest_algorithm("sha256").unwrap();
    assert_eq!(tree.get(key).unwrap(), Some(vec![3; 8192]));
}

#[cfg(not(feature = "sha256-checksums"))]
#[test]
fn default_build_rejects_alternate_digest_capability() {
    let mut features = MetadataFeatures::default();
    features.incompat |= MetadataFeatures::SHA256_CAPABILITY;
    assert!(matches!(
        features.validate(true),
        Err(ArgosError::IncompatibleFormat(_))
    ));
    assert!(matches!(
        features.validate(false),
        Err(ArgosError::IncompatibleFormat(_))
    ));
}
