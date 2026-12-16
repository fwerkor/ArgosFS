use super::*;

#[test]
fn certified_variable_length_keys_survive_splits_merges_and_reopen() {
    let (_dir, backend, arenas) = fixture(1, 4096);
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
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
    let tree = open_tree(backend, POOL, arenas).unwrap();
    let actual: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 7)
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn certified_batch_updates_many_records_with_shared_paths() {
    let (_dir, backend, arenas) = fixture(3, 8192);
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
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
    let actual: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 31)
        .collect();
    assert_eq!(actual, expected);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = open_tree(backend, POOL, arenas).unwrap();
    assert_eq!(tree.root_hash(), report.root_hash);
    let actual: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 31)
        .collect();
    assert_eq!(actual, expected);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn certified_record_float_roundtrip_regression() {
    use super::typed::{decode_record, encode_record};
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
    let (_dir, backend, arenas) = fixture(1, 512);
    let mut tree = format_standalone(backend, POOL, arenas).unwrap();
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
fn certified_record_cache_is_bounded_and_reuses_positive_and_negative_lookups() {
    use super::typed::RecordRead;
    let (_dir, backend, arenas) = fixture(1, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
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
fn certified_runtime_cache_retains_unchanged_keys_and_invalidates_mutations() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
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
    assert_eq!(tree.get(b.clone()).unwrap(), Some(b"unchanged".to_vec()));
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
    let tree = open_tree(faults, POOL, arenas).unwrap();
    assert_eq!(tree.point_cache_info().entries, 0);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_overlay_scan_publication_and_failure() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(3, 512);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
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
    let tree = open_tree(faults, POOL, arenas).unwrap();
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
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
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
    let tree = open_tree(backend, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap(), None);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn deferred_seek_matches_three_layer_ordered_model() {
    use super::typed::Domain;
    let (_dir, backend, arenas) = fixture(1, 512);
    let mut tree = format_standalone(backend, POOL, arenas).unwrap();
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
fn metadata_digest_upgrade_preserves_snapshots_and_mixed_blocks() {
    let (_dir, backend, arenas) = fixture(3, 2048);
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
    let a = TypedKey::new(1, b"a").unwrap();
    let b = TypedKey::new(2, b"b").unwrap();
    tree.commit(&TypedChanges::from([(a.clone(), Some(b"blake3".to_vec()))]))
        .unwrap();
    let snap = tree.create_snapshot("pre-sha256").unwrap();
    tree.set_digest_algorithm("sha256").unwrap();
    assert_ne!(
        tree.features().unwrap().incompat & MetadataFeatures::SHA256_CAPABILITY,
        0
    );
    assert_ne!(
        tree.features().unwrap().compat & MetadataFeatures::PREFER_SHA256,
        0
    );
    tree.commit(&TypedChanges::from([(b.clone(), Some(b"sha256".to_vec()))]))
        .unwrap();
    drop(tree);
    let tree = open_tree(backend, POOL, arenas).unwrap();
    assert_eq!(
        tree.get(a.clone()).unwrap().as_deref(),
        Some(b"blake3".as_slice())
    );
    assert_eq!(tree.get(b).unwrap().as_deref(), Some(b"sha256".as_slice()));
    assert_eq!(tree.snapshot_info("pre-sha256").unwrap(), Some(snap));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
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

#[test]
fn metadata_commit_parallelizes_wide_plan_batches_and_reopens() {
    use crate::storage::raw::paged_metadata::block_tree::{
        parallel_encode_stats, reset_parallel_encode_stats,
    };
    reset_parallel_encode_stats();
    let (_dir, backend, arenas) = fixture(2, 4096);
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
    let changes = (0..600u64)
        .map(|i| {
            (
                TypedKey::new(30, &i.to_be_bytes()).unwrap(),
                Some(vec![i as u8; 512]),
            )
        })
        .collect::<TypedChanges>();
    let report = tree.commit(&changes).unwrap();
    let (parallel_batches, parallel_nodes) = parallel_encode_stats();
    assert!(
        parallel_batches > 0 && parallel_nodes >= 4,
        "expected wide commit to use parallel encode batches, got {parallel_batches} batches and {parallel_nodes} nodes"
    );
    let actual: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 30)
        .collect();
    assert_eq!(actual.len(), 600);
    for i in [0u64, 1, 255, 256, 599] {
        let key = TypedKey::new(30, &i.to_be_bytes()).unwrap();
        assert_eq!(actual.get(&key), Some(&vec![i as u8; 512]));
    }
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = open_tree(backend, POOL, arenas).unwrap();
    assert_eq!(tree.root_hash(), report.root_hash);
    let reopened: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 30)
        .collect();
    assert_eq!(reopened, actual);
}

#[test]
fn metadata_blocks_rotate_shard_devices_across_the_pool() {
    let (_dir, backend, arenas) = fixture(5, 4096);
    let mut tree = format_standalone(backend.clone(), POOL, arenas.clone()).unwrap();
    let mut changes = TypedChanges::new();
    for i in 0..4096u64 {
        let key = TypedKey::new(7, &i.to_be_bytes()).unwrap();
        let value = vec![i as u8; 256];
        changes.insert(key, Some(value));
    }
    tree.commit(&changes).unwrap();
    let layouts = tree.block_tree().live_block_layouts().unwrap();
    assert!(
        layouts.len() > 1,
        "metadata blocks should use more than one shard rotation"
    );
    let mut data_devices = BTreeSet::new();
    let mut parity_devices = BTreeSet::new();
    for (k, m, devices) in &layouts {
        assert_eq!((*k, *m), (3, 2));
        assert_eq!(devices.len(), 5);
        for (slot, disk) in devices.iter().enumerate() {
            if slot < *k as usize {
                data_devices.insert(disk.clone());
            } else {
                parity_devices.insert(disk.clone());
            }
        }
    }
    assert!(!data_devices.is_empty());
    assert!(!parity_devices.is_empty());
    let all_devices = data_devices
        .union(&parity_devices)
        .cloned()
        .collect::<BTreeSet<_>>();
    assert_eq!(all_devices.len(), 5);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
    drop(tree);
    let tree = open_tree(backend, POOL, arenas).unwrap();
    let actual: BTreeMap<_, _> = tree
        .records()
        .unwrap()
        .into_iter()
        .filter(|(k, _)| k.domain() == 7)
        .collect();
    assert_eq!(actual.len(), 4096);
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}
