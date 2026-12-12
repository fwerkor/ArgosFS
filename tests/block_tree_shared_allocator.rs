use argosfs::{
    storage::raw::{
        managed_pool::ManagedPool,
        paged_metadata::objects::{NamespaceKind, ObjectLayout},
    },
    types::{BackendKind, Compression, StorageTier},
};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn images(dir: &tempfile::TempDir, prefix: &str, count: usize, size_mb: u64) -> Vec<PathBuf> {
    (0..count)
        .map(|i| {
            let path = dir.path().join(format!("{prefix}-{i}.img"));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(size_mb * 1024 * 1024)
                .unwrap();
            path
        })
        .collect()
}

fn blank_image(dir: &tempfile::TempDir, name: &str, size_mb: u64) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::File::create(&path)
        .unwrap()
        .set_len(size_mb * 1024 * 1024)
        .unwrap();
    path
}

fn corrupt_region(path: &Path, offset: u64, len: usize) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).unwrap();
    for b in &mut buf {
        *b ^= 0xff;
    }
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(&buf).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn block_tree_shared_allocation_basic_and_degraded_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "bt", 5, 64);
    let mut pool =
        ManagedPool::format_with_block_size(BackendKind::LoopBlock, &paths, 3, 2, "bt-pool", 65536)
            .unwrap();

    // Almost 100% of every 64 MiB disk is unified DataRegion (no fixed
    // capacity/12 metadata arena or AllocationMap reserve).
    let usage = pool.fs.capacity_usage().unwrap();
    assert_eq!(usage.len(), 5);
    for u in &usage {
        assert!(
            u.capacity > 54 * 1024 * 1024,
            "expected >54 MiB shared space on 64 MiB image, got {}",
            u.capacity
        );
        assert!(
            u.free < u.capacity,
            "metadata blocks should consume shared free space"
        );
    }

    // Create 60 files (including multi-block files) to exercise B-tree splits,
    // shared data + metadata allocation, and exhaustive audit_free.
    let mut expected = Vec::new();
    for i in 0..60u64 {
        let name = format!("file-{i:03}");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data: Vec<u8> = (0..(4096 + (i as usize * 137)))
            .map(|b| ((b + i as usize) % 251) as u8)
            .collect();
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        expected.push((ino, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();

    let uuid = pool.pool_uuid;
    drop(pool);

    // Reopen in reversed path order and verify every file + audit.
    let reversed: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &reversed, false).unwrap();
    assert_eq!(pool.pool_uuid, uuid);
    for (ino, data) in &expected {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }
    pool.fs.audit().unwrap();
    drop(pool);

    // Degraded reopen with m = 2 members missing: BOTH metadata and data
    // reconstruct cleanly from parity!
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..3], true).unwrap();
    assert_eq!(pool.available.len(), 3);
    for (ino, data) in &expected {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }
}

#[test]
fn block_tree_snapshots_and_shared_reclamation() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "snap", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "snap-pool",
        65536,
    )
    .unwrap();

    let ino = pool
        .fs
        .create("live", 1, b"data.bin", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    let v1 = vec![0x11u8; 128 * 1024];
    pool.fs.write_at("live", ino, 0, &v1, &pool.layout).unwrap();
    pool.fs.sync().unwrap();

    // Create BOTH a VIEW snapshot and a MetadataTree SNAPSHOT_DOMAIN snapshot.
    pool.fs.fork_view("live", "view-snap-1", false).unwrap();
    let ms1 = pool.fs.metadata_create_snapshot("meta-snap-1").unwrap();
    assert!(pool
        .fs
        .metadata_snapshot_info("meta-snap-1")
        .unwrap()
        .is_some());

    // Overwrite data multiple times to generate COW data + metadata blocks.
    let v2 = vec![0x22u8; 128 * 1024];
    pool.fs.write_at("live", ino, 0, &v2, &pool.layout).unwrap();
    let ms2 = pool.fs.metadata_create_snapshot("meta-snap-2").unwrap();
    assert!(ms2.txid > ms1.txid);

    let v3 = vec![0x33u8; 128 * 1024];
    pool.fs.write_at("live", ino, 0, &v3, &pool.layout).unwrap();
    pool.fs.fork_view("live", "view-snap-2", false).unwrap();

    // Overwrite 10 more times to exercise deadlist & retirement accounting.
    for round in 4u8..14u8 {
        let buf = vec![round; 64 * 1024];
        pool.fs
            .write_at("live", ino, 0, &buf, &pool.layout)
            .unwrap();
    }
    pool.fs.audit().unwrap();

    // Verify historical VIEW snapshots retain their exact bytes.
    assert_eq!(
        pool.fs.read_at("view-snap-1", ino, 0, v1.len()).unwrap(),
        v1
    );
    assert_eq!(
        pool.fs.read_at("view-snap-2", ino, 0, v3.len()).unwrap(),
        v3
    );

    let free_while_pinned: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();

    // Delete snapshots out-of-order (meta-snap-2 before meta-snap-1) to test
    // ZFS deadlist cascading across snapshots!
    pool.fs.metadata_delete_snapshot("meta-snap-2").unwrap();
    pool.fs.audit().unwrap();
    pool.fs.metadata_delete_snapshot("meta-snap-1").unwrap();
    pool.fs.delete_view("view-snap-1").unwrap();
    pool.fs.delete_view("view-snap-2").unwrap();
    pool.fs.audit().unwrap();

    // Reclaim both retired data placements AND retired metadata blocks.
    pool.reclaim_metadata_mounted().unwrap();
    // Second rotate+reclaim clears the last recovery-root barrier.
    pool.reclaim_metadata_mounted().unwrap();
    pool.fs.audit().unwrap();

    let free_after_reclaim: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();
    assert!(
        free_after_reclaim > free_while_pinned,
        "reclamation should return freed data+metadata extents to shared FREE space ({free_after_reclaim} vs {free_while_pinned})"
    );
}

#[test]
fn block_tree_scrub_repairs_corrupt_metadata_and_data_shards() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "scrub", 5, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        3,
        2,
        "scrub-pool",
        65536,
    )
    .unwrap();

    let mut files = Vec::new();
    for i in 0..12u64 {
        let name = format!("obj-{i}");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data = vec![(i as u8).wrapping_add(1); 65536];
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        files.push((ino, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();

    // Locate the physical shared DataRegion bounds on disk-0001..disk-0003
    // from their raw superblocks.
    let read_data_region = |path: &Path| -> (u64, u64) {
        let mut f = std::fs::File::open(path).unwrap();
        let mut sb_bytes = [0u8; 4096];
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.read_exact(&mut sb_bytes).unwrap();
        let sb = argosfs::storage::raw::format::RawSuperblock::decode(&sb_bytes).unwrap();
        (sb.data.offset, sb.data.offset + sb.data.length)
    };
    let (d1_start, d1_end) = read_data_region(&paths[1]);
    let (d2_start, d2_end) = read_data_region(&paths[2]);
    let (_, d3_end) = read_data_region(&paths[3]);
    drop(pool);

    // Corrupt BOTH data extents (low end) AND metadata extents (high end) on
    // disk-0001 and disk-0002 (2 corrupt disks <= m = 2 parity!).
    corrupt_region(&paths[1], d1_start, 512 * 1024);
    corrupt_region(&paths[1], d1_end - 2 * 1024 * 1024, 2 * 1024 * 1024);
    corrupt_region(&paths[2], d2_start, 512 * 1024);
    corrupt_region(&paths[2], d2_end - 2 * 1024 * 1024, 2 * 1024 * 1024);

    // Reopen: reads STILL succeed transparently via RS parity reconstruction!
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    for (ino, data) in &files {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }

    // Run unified scrub with repair (repairs BOTH metadata blocks AND data objects!).
    let repair_layout = pool.layout.clone();
    pool.fs.start_scrub(Some(repair_layout)).unwrap();
    let mut progress;
    loop {
        let (p, _) = pool.fs.scrub_step(16).unwrap();
        progress = p;
        if progress.complete {
            break;
        }
    }
    assert_eq!(progress.failed, 0);
    assert_eq!(progress.meta_failed, 0);
    assert!(progress.meta_scanned > 0);
    assert!(
        progress.meta_damaged > 0 && progress.meta_repaired > 0,
        "expected scrub to detect and repair damaged metadata blocks: {progress:?}"
    );
    assert!(
        progress.damaged > 0 && progress.repaired > 0,
        "expected scrub to detect and repair damaged data objects: {progress:?}"
    );

    // Also test in-place metadata shard repair (repair_original = true) after
    // corrupting a single metadata shard!
    pool.fs.sync().unwrap();
    drop(pool);
    // Corrupt the high end of disk-0003's shared DataRegion where metadata
    // blocks live (1 disk <= m=2).
    corrupt_region(&paths[3], d3_end - 2 * 1024 * 1024, 2 * 1024 * 1024);

    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let meta_report = pool.fs.scrub_metadata(None, true).unwrap();
    assert_eq!(meta_report.failed, 0);
    assert!(
        meta_report.damaged > 0 && meta_report.repaired == meta_report.damaged,
        "in-place metadata shard scrub repair should heal every damaged block: {meta_report:?}"
    );
    // Immediate second metadata scrub must be 100% clean!
    let clean = pool.fs.scrub_metadata(None, false).unwrap();
    assert_eq!(clean.damaged, 0);
    assert_eq!(clean.failed, 0);
    pool.fs.audit().unwrap();
}

#[test]
fn block_tree_slot_preserving_present_and_missing_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = images(&dir, "rep", 5, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        3,
        2,
        "rep-pool",
        65536,
    )
    .unwrap();

    let mut files = Vec::new();
    for i in 0..10u64 {
        let name = format!("f-{i}");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data = vec![(i as u8) + 0x40; 32 * 1024];
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        files.push((ino, data));
    }
    pool.fs.fork_view("live", "before-replace", false).unwrap();
    pool.fs.sync().unwrap();

    // 1. Present-member slot-preserving replacement (disk-0001).
    let blank_1 = blank_image(&dir, "blank-1.img", 64);
    let (pool, rep1) = pool.replace_present("disk-0001", blank_1.clone()).unwrap();
    assert!(rep1.bytes > 0);
    assert_eq!(pool.layout.data_shards, 3);
    assert_eq!(pool.layout.parity_shards, 2);
    paths[1] = blank_1;
    pool.fs.audit().unwrap();
    drop(pool);

    // 2. Missing-member slot-preserving replacement (disk-0003 missing).
    let surviving: Vec<PathBuf> = paths
        .iter()
        .enumerate()
        .filter_map(|(i, p)| (i != 3).then_some(p.clone()))
        .collect();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &surviving, true).unwrap();
    let blank_3 = blank_image(&dir, "blank-3.img", 64);
    let (mut pool, rep3) = pool.replace_missing("disk-0003", blank_3.clone()).unwrap();
    assert!(rep3.bytes > 0);
    paths[3] = blank_3;

    // Verify all files + snapshots + clean scrub + audit on the fully rebuilt pool!
    for (ino, data) in &files {
        assert_eq!(
            pool.fs
                .read_at("before-replace", *ino, 0, data.len())
                .unwrap(),
            *data
        );
    }
    let meta_clean = pool.fs.scrub_metadata(None, false).unwrap();
    assert_eq!(meta_clean.damaged, 0);
    assert_eq!(meta_clean.failed, 0);
    pool.fs.audit().unwrap();
    drop(pool);

    let reopened = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    for (ino, data) in &files {
        assert_eq!(
            reopened.fs.read_at("live", *ino, 0, data.len()).unwrap(),
            *data
        );
    }
    reopened.fs.audit().unwrap();
}

#[test]
fn block_tree_coexisting_layouts_add_reshape_evacuate_remove() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = images(&dir, "topo", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "topo-pool",
        65536,
    )
    .unwrap();

    // Write enough files across multiple directories to create multiple metadata
    // leaf blocks under initial layout 2+1.
    let mut files = Vec::new();
    for i in 0..20u64 {
        let name = format!("initial-{i:03}");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data = vec![(i as u8) + 1; 16 * 1024];
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        files.push((ino, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();

    // 1. Add a 4th member (2+1 -> 2+2) WITHOUT rewriting existing metadata!
    let extra = blank_image(&dir, "topo-extra.img", 64);
    let mut pool = pool
        .reconfigure(std::slice::from_ref(&extra), &[], 2, 2)
        .unwrap();
    paths.push(extra);
    assert_eq!(pool.layout.data_shards, 2);
    assert_eq!(pool.layout.parity_shards, 2);
    assert_eq!(pool.available.len(), 4);

    // Immediately after add, existing metadata blocks keep their original 2+1
    // layout (zero full rewrite!).
    let layouts_after_add = pool.fs.live_metadata_block_layouts().unwrap();
    assert!(
        layouts_after_add.iter().any(|(k, m, _)| *k == 2 && *m == 1),
        "existing metadata blocks should stay in 2+1 without full rewrite: {layouts_after_add:?}"
    );

    // Create a snapshot + write a new file: untouched snapshot/domain blocks
    // stay 2+1 while newly written COW metadata blocks use 2+2!
    pool.fs.metadata_create_snapshot("pre-2plus2").unwrap();
    let ino_new = pool
        .fs
        .create("live", 1, b"after-add", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    let data_new = vec![0x99u8; 32 * 1024];
    pool.fs
        .write_at("live", ino_new, 0, &data_new, &pool.layout)
        .unwrap();
    files.push((ino_new, data_new));
    pool.fs.audit().unwrap();

    // Verify that DIFFERENT EC layouts coexist natively in the same metadata tree!
    let layouts = pool.fs.live_metadata_block_layouts().unwrap();
    assert!(
        layouts.iter().any(|(k, m, _)| *k == 2 && *m == 1)
            && layouts.iter().any(|(k, m, _)| *k == 2 && *m == 2),
        "expected coexisting (2+1) and (2+2) metadata block layouts without full rewrite, got: {layouts:?}"
    );
    // Delete the metadata snapshot before evacuating disk-0000.
    pool.fs.metadata_delete_snapshot("pre-2plus2").unwrap();

    // 2. Reshape k/m (2+2 -> 3+1) without rewriting metadata!
    let mut pool = pool.reconfigure(&[], &[], 3, 1).unwrap();
    assert_eq!(pool.layout.data_shards, 3);
    assert_eq!(pool.layout.parity_shards, 1);
    pool.fs.audit().unwrap();

    // 3. Evacuate disk-0000 (BOTH data AND metadata blocks!) and remove it!
    let evac_layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec![
            "disk-0001".to_string(),
            "disk-0002".to_string(),
            "disk-0003".to_string(),
        ],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    pool.fs.start_evacuation("disk-0000", evac_layout).unwrap();
    for _ in 0..64 {
        let p = pool.fs.evacuation_step(32).unwrap();
        if p.complete {
            break;
        }
    }
    assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
    let d0_usage = pool
        .fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .find(|u| u.disk_id == "disk-0000")
        .unwrap();
    assert_eq!(
        d0_usage.free, d0_usage.capacity,
        "evacuated member must have zero data and metadata extents remaining"
    );

    let pool = pool
        .reconfigure(&[], &["disk-0000".to_string()], 2, 1)
        .unwrap();
    pool.fs.audit().unwrap();
    drop(pool);

    // Reopen the 3 remaining members WITHOUT disk-0000 and verify every file!
    let remaining = &paths[1..];
    let reopened = ManagedPool::open(BackendKind::LoopBlock, remaining, false).unwrap();
    assert_eq!(reopened.available.len(), 3);
    for (ino, data) in &files {
        assert_eq!(
            reopened.fs.read_at("live", *ino, 0, data.len()).unwrap(),
            *data
        );
    }
    reopened.fs.audit().unwrap();
}

#[test]
fn block_tree_degraded_writes_and_member_return() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "deg", 5, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        3,
        2,
        "deg-pool",
        65536,
    )
    .unwrap();
    let ino1 = pool
        .fs
        .create("live", 1, b"before", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", ino1, 0, b"before degraded", &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    drop(pool);

    // Open degraded without disk-0004 and perform writes with an explicit 3+1 layout.
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..4], true).unwrap();
    let degraded_layout = ObjectLayout {
        data_shards: 3,
        parity_shards: 1,
        devices: pool.available.clone(),
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    pool.fs.set_metadata_write_layout(&degraded_layout).unwrap();
    let ino2 = pool
        .fs
        .create("live", 1, b"during", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", ino2, 0, b"written while degraded", &degraded_layout)
        .unwrap();
    pool.fs.sync().unwrap();
    drop(pool);

    // Bring disk-0004 back online and reopen the full 5-member pool!
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.available.len(), 5);
    assert_eq!(
        pool.fs.read_at("live", ino1, 0, 64).unwrap(),
        b"before degraded"
    );
    assert_eq!(
        pool.fs.read_at("live", ino2, 0, 64).unwrap(),
        b"written while degraded"
    );
    pool.fs.repair_metadata_members().unwrap();
    pool.fs.audit().unwrap();
}

#[test]
fn block_tree_cli_mkfs_snapshot_scrub_audit() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "cli", 3, 64);
    let joined = paths
        .iter()
        .map(|p| p.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let out = run(&[
        "managed",
        "mkfs",
        "--images",
        &joined,
        "--data-shards",
        "2",
        "--parity-shards",
        "1",
        "--block-tree",
    ]);
    assert!(out.contains(r#""format":"block-tree""#));
    run(&["managed", "snapshot", "--images", &joined, "s1"]);
    run(&["managed", "audit", "--images", &joined]);
    run(&["managed", "start-scrub", "--images", &joined]);
    run(&["managed", "scrub-step", "--images", &joined]);
    assert!(run(&["managed", "info", "--images", &joined]).contains("pool_uuid"));
}

#[test]
fn block_tree_encrypted_pool_reopen_scrub_and_replace() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = images(&dir, "enc", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "enc-pool",
        65536,
    )
    .unwrap();
    let epoch = pool
        .fs
        .add_key_epoch("correct horse battery staple")
        .unwrap();
    let ino = pool
        .fs
        .create("live", 1, b"secret.txt", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let secret = b"top secret erasure-coded block-tree payload";
    pool.fs
        .write_at("live", ino, 0, secret, &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();
    drop(pool);

    // Reopen, unlock, verify readback, replace missing member without key,
    // reopen & verify again!
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert!(pool.fs.read_at("live", ino, 0, secret.len()).is_err());
    pool.fs
        .unlock_epoch(epoch, "correct horse battery staple")
        .unwrap();
    assert_eq!(
        pool.fs.read_at("live", ino, 0, secret.len()).unwrap(),
        secret
    );
    drop(pool);

    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..2], true).unwrap();
    let blank = blank_image(&dir, "enc-rep.img", 64);
    let (mut pool, _) = pool.replace_missing("disk-0002", blank.clone()).unwrap();
    paths[2] = blank;
    pool.fs
        .unlock_epoch(epoch, "correct horse battery staple")
        .unwrap();
    assert_eq!(
        pool.fs.read_at("live", ino, 0, secret.len()).unwrap(),
        secret
    );
    pool.fs.audit().unwrap();
}

#[test]
fn block_tree_multi_level_btree_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "def", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "def-pool",
        65536,
    )
    .unwrap();

    // Create 120 files to force multi-level B-tree branch splits across both
    // namespace and object domains.
    let mut inodes = Vec::new();
    for i in 0..120u64 {
        let name = format!("item-{i:04}-padding-to-grow-leaf-nodes");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data = format!("payload-{i:04}").into_bytes();
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        inodes.push((name, ino, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();

    // Delete 80 of them and reclaim space back into shared FREE!
    for (name, _, _) in &inodes[..80] {
        pool.fs.unlink("live", 1, name.as_bytes()).unwrap();
    }
    pool.fs.sync().unwrap();
    pool.reclaim_metadata_mounted().unwrap();
    pool.reclaim_metadata_mounted().unwrap();
    pool.fs.audit().unwrap();

    for (_, ino, data) in &inodes[80..] {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }
}

#[test]
fn block_tree_grow_members_expands_shared_space() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "grow", 3, 64);
    let pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "grow-pool",
        65536,
    )
    .unwrap();
    let cap_before = pool.fs.capacity_usage().unwrap()[0].capacity;
    drop(pool);

    for p in &paths {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_len(80 * 1024 * 1024)
            .unwrap();
    }

    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let added = pool.grow_members_mounted().unwrap();
    assert_eq!(added, 3 * 16 * 1024 * 1024);
    let cap_after = pool.fs.capacity_usage().unwrap()[0].capacity;
    assert_eq!(cap_after, cap_before + 16 * 1024 * 1024);
    pool.fs.audit().unwrap();
    drop(pool);

    let reopened = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    reopened.fs.audit().unwrap();
}

#[test]
fn block_tree_evacuation_preserves_view_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "evacsnap", 4, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        2,
        "evac-snap",
        65536,
    )
    .unwrap();
    let ino = pool
        .fs
        .create("live", 1, b"doc", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", ino, 0, b"version-one", &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs
        .write_at("live", ino, 0, b"version-two", &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();

    let evac_layout = ObjectLayout {
        data_shards: 2,
        parity_shards: 1,
        devices: vec![
            "disk-0000".to_string(),
            "disk-0001".to_string(),
            "disk-0002".to_string(),
        ],
        compression: Compression::None,
        compression_level: 0,
        tier: StorageTier::Warm,
    };
    pool.fs.start_evacuation("disk-0003", evac_layout).unwrap();
    for _ in 0..64 {
        let p = pool.fs.evacuation_step(32).unwrap();
        if p.complete {
            break;
        }
    }
    assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
    let pool = pool
        .reconfigure(&[], &["disk-0003".to_string()], 2, 1)
        .unwrap();
    pool.fs.audit().unwrap();
    drop(pool);

    let reopened = ManagedPool::open(BackendKind::LoopBlock, &paths[..3], false).unwrap();
    assert_eq!(
        reopened.fs.read_at("saved", ino, 0, 32).unwrap(),
        b"version-one"
    );
    assert_eq!(
        reopened.fs.read_at("live", ino, 0, 32).unwrap(),
        b"version-two"
    );
    reopened.fs.audit().unwrap();
}

#[test]
fn block_tree_replace_missing_cancels_active_plain_scrub() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = images(&dir, "scrubrep", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "scrub-rep-pool",
        65536,
    )
    .unwrap();

    for i in 0..8u64 {
        let ino = pool
            .fs
            .create(
                "live",
                1,
                format!("f-{i}").as_bytes(),
                NamespaceKind::File,
                0o644,
                0,
                0,
            )
            .unwrap();
        let data = vec![(i as u8).wrapping_add(1); 16384];
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
    }
    pool.fs.sync().unwrap();

    // Start a plain background scrub and advance only 1 step so it stays incomplete.
    pool.fs.start_scrub(None).unwrap();
    let (progress, _) = pool.fs.scrub_step(1).unwrap();
    assert!(!progress.complete);
    drop(pool);

    // Lose disk-0000 while the background scrub is incomplete, then replace it.
    let degraded = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    let replacement = blank_image(&dir, "scrubrep-new0.img", 64);
    let (rebuilt, report) = degraded
        .replace_missing("disk-0000", replacement.clone())
        .unwrap();
    assert!(report.bytes > 0);
    assert!(rebuilt.fs.scrub_progress().unwrap().is_none());
    rebuilt.fs.audit().unwrap();
    drop(rebuilt);

    paths[0] = replacement;
    let reopened = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    reopened.fs.audit().unwrap();
}

#[test]
fn block_tree_bulk_delete_reclaims_all_space_in_few_commits() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "bulkdel", 4, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        2,
        "bulk-del-pool",
        65536,
    )
    .unwrap();
    let free_initial: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();

    // Write 16 MiB across 16 files (256 × 64 KiB data blocks -> multi-level
    // NodeBody tree, ~32 MiB physical on 2+2).
    let mut names = Vec::new();
    for i in 0..16u64 {
        let name = format!("seg-{i:03}.bin");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        // Incompressible-ish data so physical extents consume real space.
        let mut buf = vec![0u8; 1024 * 1024];
        let mut s = 0x9e37_79b9_7f4a_7c15u64.wrapping_add(i.wrapping_mul(1_000_003));
        for chunk in buf.as_chunks_mut::<8>().0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            chunk.copy_from_slice(&s.to_le_bytes());
        }
        pool.fs
            .write_at("live", ino, 0, &buf, &pool.layout)
            .unwrap();
        names.push(name);
    }
    pool.fs.sync().unwrap();
    let free_after_write: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();
    let consumed = free_initial - free_after_write;
    assert!(
        consumed >= 28 * 1024 * 1024,
        "expected >=28 MiB physical usage for 16 MiB on 2+2, got {consumed}"
    );

    // Unlink all 16 files, then drain with `collect_all()` in a small number
    // of commits (regression test for #470 where 32-node / 16-placement steps
    // left GBs unreclaimed).
    for name in &names {
        pool.fs.unlink("live", 1, name.as_bytes()).unwrap();
    }
    pool.fs.sync().unwrap();
    let tx_before_collect = pool.fs.txid();
    let collected = pool.fs.collect_all().unwrap();
    let tx_after_collect = pool.fs.txid();
    assert!(collected > 0);
    assert!(
        tx_after_collect - tx_before_collect <= 12,
        "bulk delete reclamation should converge in <= 12 commits, took {}",
        tx_after_collect - tx_before_collect
    );

    let audit = pool.fs.audit().unwrap();
    assert_eq!(audit.objects, 0);
    assert_eq!(audit.retired_edges, 0);
    assert_eq!(audit.retired_placements, 0);

    let free_after_collect: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();
    assert!(
        free_initial.saturating_sub(free_after_collect) <= 4 * 1024 * 1024,
        "expected nearly all space returned after bulk delete: initial={free_initial} after={free_after_collect}"
    );
}

#[test]
fn block_tree_cli_managed_collect_drains_large_delete_and_auto_reclaims_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, "clicollect", 3, 64);
    let mut pool = ManagedPool::format_with_block_size(
        BackendKind::LoopBlock,
        &paths,
        2,
        1,
        "cli-collect-pool",
        65536,
    )
    .unwrap();
    let free_initial: u64 = pool
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();

    // Write 128 × 64 KiB = 8 MiB across 8 files.
    let mut names = Vec::new();
    for i in 0..8u64 {
        let name = format!("f-{i:02}.dat");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        for (j, b) in buf.iter_mut().enumerate() {
            *b = ((j.wrapping_mul(131) ^ (i as usize * 37)) & 0xff) as u8;
        }
        pool.fs
            .write_at("live", ino, 0, &buf, &pool.layout)
            .unwrap();
        names.push(name);
    }
    pool.fs.sync().unwrap();
    for name in &names {
        pool.fs.unlink("live", 1, name.as_bytes()).unwrap();
    }
    pool.fs.sync().unwrap();
    drop(pool);

    // One single `argosfs managed collect` invocation must drain the entire
    // retired backlog and return space to `df`, not stop after 48 objects.
    let bin = env!("CARGO_BIN_EXE_argosfs");
    let images_arg = paths
        .iter()
        .map(|p| p.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    let output = std::process::Command::new(bin)
        .args(["managed", "collect", "--images", &images_arg])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "managed collect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut reopened = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let audit = reopened.fs.audit().unwrap();
    assert_eq!(audit.objects, 0);
    assert_eq!(audit.retired_edges, 0);
    assert_eq!(audit.retired_placements, 0);
    let free_after: u64 = reopened
        .fs
        .capacity_usage()
        .unwrap()
        .iter()
        .map(|u| u.free)
        .sum();
    assert!(
        free_initial.saturating_sub(free_after) <= 4 * 1024 * 1024,
        "expected managed collect to reclaim deleted space: initial={free_initial} after={free_after}"
    );

    // Also verify automatic BlockTree::plan_commit reclamation of retired data
    // extents during normal writes without calling `collect_placements`.
    let ino = reopened
        .fs
        .create("live", 1, b"reuse", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    let chunk = vec![0x5au8; 256 * 1024];
    reopened
        .fs
        .write_at("live", ino, 0, &chunk, &reopened.layout)
        .unwrap();
    reopened.fs.unlink("live", 1, b"reuse").unwrap();
    reopened.fs.rotate().unwrap();
    reopened.fs.collect_nodes(128).unwrap();
    assert_eq!(reopened.fs.audit().unwrap().retired_placements, 1);
    reopened.fs.rotate().unwrap();
    // Next normal write automatically reclaims the eligible RetiredExtents
    // inside BlockTree::plan_commit!
    let ino2 = reopened
        .fs
        .create("live", 1, b"fresh", NamespaceKind::File, 0o644, 0, 0)
        .unwrap();
    reopened
        .fs
        .write_at("live", ino2, 0, b"hello", &reopened.layout)
        .unwrap();
    reopened.fs.sync().unwrap();
    assert_eq!(reopened.fs.audit().unwrap().retired_placements, 0);
}
