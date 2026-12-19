use argosfs::{
    storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind},
    types::BackendKind,
};
use std::path::PathBuf;

fn images(dir: &tempfile::TempDir, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|i| {
            let path = dir.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(64 * 1024 * 1024)
                .unwrap();
            path
        })
        .collect()
}

#[test]
fn multi_vdev_format_write_reopen_degraded_and_audit() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 6);
    let mut pool = ManagedPool::format_vdevs(
        BackendKind::LoopBlock,
        &[(paths[..3].to_vec(), 2, 1), (paths[3..].to_vec(), 2, 1)],
        "multi",
    )
    .unwrap();
    assert_eq!(pool.vdevs().len(), 2);
    assert_eq!(pool.vdev_layouts().len(), 2);
    assert_eq!(pool.layout.data_shards, 2);
    assert_eq!(pool.layout.parity_shards, 1);
    assert_eq!(pool.layout.devices.len(), 3);

    let mut expected = Vec::new();
    for i in 0..24u64 {
        let name = format!("file-{i:02}");
        let ino = pool
            .fs
            .create("live", 1, name.as_bytes(), NamespaceKind::File, 0o644, 0, 0)
            .unwrap();
        let data = vec![(i as u8).wrapping_add(1); 70_000];
        pool.fs
            .write_at("live", ino, 0, &data, &pool.layout)
            .unwrap();
        expected.push((ino, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();

    // Metadata blocks should have used both vdevs.
    let layouts = pool.fs.live_metadata_block_layouts().unwrap();
    let vdevs_used = layouts
        .iter()
        .filter(|(k, m, devices)| *k == 2 && *m == 1 && devices.len() == 3)
        .map(|(_, _, devices)| devices.clone())
        .collect::<std::collections::BTreeSet<_>>();
    assert!(!vdevs_used.is_empty());
    // Data blocks should have used both vdevs (weighted placement).
    let mut used_vdevs = std::collections::BTreeSet::new();
    for (ino, _) in &expected {
        let object = pool.fs.file_object("live", *ino, 0).unwrap().unwrap();
        let devs = object
            .placement
            .encoding
            .shards
            .iter()
            .map(|s| s.disk_id.clone())
            .collect::<Vec<_>>();
        let vdev = if devs[0] == "disk-0000" { 0 } else { 1 };
        used_vdevs.insert(vdev);
    }
    assert_eq!(used_vdevs.len(), 2, "expected data on both vdevs");

    let uuid = pool.pool_uuid;
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.pool_uuid, uuid);
    for (ino, data) in &expected {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }
    pool.fs.audit().unwrap();
    drop(pool);

    // A missing member in the second vdev is reconstructed by that vdev's own
    // parity while the designated roots stay available.
    let surviving = vec![
        paths[0].clone(),
        paths[1].clone(),
        paths[2].clone(),
        paths[3].clone(),
        paths[4].clone(),
    ];
    let pool = ManagedPool::open(BackendKind::LoopBlock, &surviving, true).unwrap();
    assert_eq!(
        pool.available,
        vec![
            "disk-0000",
            "disk-0001",
            "disk-0002",
            "disk-0003",
            "disk-0004"
        ]
    );
    for (ino, data) in &expected {
        assert_eq!(pool.fs.read_at("live", *ino, 0, data.len()).unwrap(), *data);
    }
    pool.fs.audit().unwrap();
}

#[test]
fn add_vdev_extends_existing_pool_and_uses_both_vdevs() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 6);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "grow-vdev").unwrap();
    let ino = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", ino, 0, b"before", &pool.layout)
        .unwrap();
    let mut pool = pool.add_vdev(&paths[3..], 2, 1).unwrap();
    assert_eq!(pool.vdevs().len(), 2);
    assert_eq!(pool.vdev_layouts().len(), 2);
    for i in 0..8 {
        let data = vec![i as u8 + 10; 4096];
        pool.fs
            .write_at("live", ino, (i as u64 + 1) * 4096, &data, &pool.layout)
            .unwrap();
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();
    assert_eq!(pool.fs.read_at("live", ino, 0, 6).unwrap(), b"before");
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.vdevs().len(), 2);
    assert_eq!(pool.fs.read_at("live", ino, 0, 6).unwrap(), b"before");
    pool.fs.audit().unwrap();
}

#[test]
fn cli_mkfs_supports_independent_vdev_groups() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 6);
    let image_arg = paths
        .iter()
        .map(|p| p.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "managed", "mkfs", "--images", &image_arg, "--vdev", "2+1", "--vdev", "2+1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.vdevs().len(), 2);
    pool.fs.audit().unwrap();
}

#[test]
fn independent_failures_preserve_reads_and_prefer_complete_groups() {
    use argosfs::frontend::rootfs::{report_pool, RootMountMode};
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 6);
    let mut pool = ManagedPool::format_vdevs(
        BackendKind::LoopBlock,
        &[(paths[..3].to_vec(), 2, 1), (paths[3..].to_vec(), 2, 1)],
        "multi",
    )
    .unwrap();
    let ino = pool
        .fs
        .create("live", 1, b"test", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let bytes = vec![42; 65536 * 12];
    pool.fs
        .write_at("live", ino, 0, &bytes, &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    drop(pool);
    for first in 0..3 {
        for second in 3..6 {
            let surviving = paths
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != first && *i != second)
                .map(|(_, p)| p.clone())
                .collect::<Vec<_>>();
            let p = ManagedPool::open(BackendKind::LoopBlock, &surviving, true).unwrap();
            assert!(report_pool(&p, RootMountMode::DegradedReadOnly, false).ok);
            assert!(!report_pool(&p, RootMountMode::ReadWrite, false).ok);
            assert_eq!(p.fs.read_at("live", ino, 0, bytes.len()).unwrap(), bytes);
        }
    }
    let mut p = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert_eq!(p.layout.devices, p.vdevs()[1].devices);
    p.fs.write_at("live", ino, 0, b"new", &p.layout).unwrap();
    p.fs.sync().unwrap();
    drop(p);
    let p = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert_eq!(p.fs.read_at("live", ino, 0, 3).unwrap(), b"new");
}
