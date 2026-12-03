//! Plaintext-to-encrypted conversion and per-tier placement policy.
use super::super::objects::{ManagedFilesystem, ManagedObjectGraph, NamespaceKind, ObjectLayout};
use super::managed_object_tests::{fixture_managed, key, put};
use super::*;
use crate::types::{Compression, StorageTier};

fn layout_for(devices: &[&str], k: usize, m: usize) -> ObjectLayout {
    ObjectLayout {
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
    let (_dir, backend, arenas, regions) = fixture_managed(2, 64);
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap(),
        regions.clone(),
    )
    .unwrap();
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
    drop(graph);
    // Resume on a reopened handle; the durable cursor must not restart.
    let mut graph =
        ManagedObjectGraph::open(TypedMetadata::open(backend, POOL, arenas).unwrap()).unwrap();
    assert!(graph.scrub_progress().unwrap().is_some_and(|p| !p.complete));
    // The key registry survives reopen but the passphrase does not, so the
    // sweep must refuse to continue until the epoch is unlocked again.
    graph.unlock_epoch(1, "convert-passphrase").unwrap();
    let report = graph.convert_with_layout(1, layout).unwrap();
    assert_eq!(report.epoch, 1);
    assert_eq!(report.failures, 0);
    // The resumed sweep continues the same durable counters: every object was
    // rewritten exactly once across both passes.
    assert_eq!(report.rekeyed, 6);
    assert_eq!(report.scanned, 6);
    assert!(graph.scrub_progress().unwrap().unwrap().complete);
    for (i, payload) in payloads.iter().enumerate() {
        assert_eq!(
            graph.read_plain("live", key(i as u64)).unwrap().unwrap(),
            *payload
        );
    }
    graph.audit().unwrap();
}

#[test]
fn plaintext_conversion_is_required_before_any_new_plaintext_write() {
    let (_dir, backend, arenas, regions) = fixture_managed(1, 32);
    let mut graph = ManagedObjectGraph::initialize(
        TypedMetadata::format(backend, POOL, arenas).unwrap(),
        regions,
    )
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
    assert_eq!(graph.read_plain("live", key(0)).unwrap().unwrap(), data);
    // The external plaintext template path (a caller-supplied encoding) stays
    // refused once encrypted; the native codec encrypts transparently.
    let txid = graph.txid();
    assert!(put(&mut graph, "live", 1, b"new plaintext", "disk-0000").is_err());
    assert_eq!(graph.txid(), txid);
    graph.audit().unwrap();
}

#[test]
fn tier_policy_reencodes_objects_and_reports_per_tier_usage() {
    use crate::control::autopilot::{PlacementPolicy, TierPolicy};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 256);
    let mut fs = ManagedFilesystem::initialize(
        TypedMetadata::format(backend, POOL, arenas).unwrap(),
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
    let small = fs
        .create("live", 1, b"small", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", small, 0, b"tiny", &layout).unwrap();
    let large = fs
        .create("live", 1, b"large", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", large, 0, &vec![7u8; 200_000], &layout)
        .unwrap();
    fs.audit().unwrap();
    // Everything starts on Warm: the root directory and both files.
    let before = fs.tier_usage().unwrap();
    assert_eq!(before[&StorageTier::Warm].inodes, 3);
    assert!(before[&StorageTier::Warm].logical_bytes >= 200_000);

    let policy = TierPolicy {
        policies: PlacementPolicy {
            hot_max_bytes: Some(1024),
            cold_after_seconds: None,
            ..PlacementPolicy::default()
        },
        paths: Default::default(),
    };
    let report = fs.apply_tier_policy(&policy, &layout).unwrap();
    assert_eq!(
        report.migrated, 1,
        "only the small file is within the hot cap"
    );
    let after = fs.tier_usage().unwrap();
    assert_eq!(after[&StorageTier::Hot].inodes, 1);
    // Root directory plus the large file stay Warm.
    assert_eq!(after[&StorageTier::Warm].inodes, 2);
    // The promoted file still reads back through its re-encoded object.
    assert_eq!(fs.read_at("live", small, 0, 16).unwrap(), b"tiny");
    assert_eq!(fs.read_at("live", large, 0, 8).unwrap(), &[7u8; 8]);
    fs.audit().unwrap();
}

#[test]
fn tier_policy_demotes_idle_candidates_to_cold() {
    use crate::control::autopilot::{PlacementPolicy, TierPolicy};
    let (_dir, backend, arenas, regions) = fixture_managed(1, 64);
    let mut fs = ManagedFilesystem::initialize(
        TypedMetadata::format(backend, POOL, arenas).unwrap(),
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
        .create("live", 1, b"cold", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    fs.write_at("live", id, 0, b"payload", &layout).unwrap();
    // A zero idle window makes every file a cold candidate immediately.
    let policy = TierPolicy {
        policies: PlacementPolicy {
            cold_after_seconds: Some(0),
            ..PlacementPolicy::default()
        },
        paths: Default::default(),
    };
    let report = fs.apply_tier_policy(&policy, &layout).unwrap();
    assert_eq!(report.migrated, 1);
    assert_eq!(
        fs.stat("live", id).unwrap().storage_class,
        StorageTier::Cold
    );
    assert_eq!(fs.read_at("live", id, 0, 16).unwrap(), b"payload");
    // Applying it again is a no-op: the tier already matches.
    assert_eq!(fs.apply_tier_policy(&policy, &layout).unwrap().migrated, 0);
    fs.audit().unwrap();
}
