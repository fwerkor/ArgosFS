use argosfs::{
    storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind},
    types::BackendKind,
    ArgosFs,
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
fn managed_pool_header_catalog_legacy_fence_and_degraded_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "managed").unwrap();
    let uuid = pool.pool_uuid;
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", id, 0, b"persistent object", &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
    drop(pool);
    assert!(ArgosFs::open_loop(&paths, false).is_err());
    assert!(ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "overwrite").is_err());
    let reversed = paths.iter().rev().cloned().collect::<Vec<_>>();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &reversed, false).unwrap();
    assert_eq!(pool.pool_uuid, uuid);
    assert_eq!(
        pool.fs.read_at("saved", id, 0, 100).unwrap(),
        b"persistent object"
    );
    pool.fs.audit().unwrap();
    drop(pool);
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[1..], false).is_err());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert_eq!(pool.available, vec!["disk-0001", "disk-0002"]);
    assert_eq!(
        pool.fs.read_at("saved", id, 0, 100).unwrap(),
        b"persistent object"
    );
    drop(pool);
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[1..2], true).is_err());
    // A second pool cannot masquerade as a member of the first.
    let other = tempfile::tempdir().unwrap();
    let other_paths = images(&other, 1);
    drop(ManagedPool::format(BackendKind::LoopBlock, &other_paths, 1, 0, "other").unwrap());
    assert!(ManagedPool::open(
        BackendKind::LoopBlock,
        &[paths[0].clone(), other_paths[0].clone()],
        true
    )
    .is_err());
}

#[test]
fn managed_cli_creates_and_reopens_pool_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 1);
    let path = paths[0].to_str().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let output = run(&[
        "managed-v3",
        "mkfs",
        "--images",
        path,
        "--data-shards",
        "1",
        "--parity-shards",
        "0",
    ]);
    assert!(output.contains("managed-v3-experimental"));
    run(&["managed-v3", "snapshot", "--images", path, "saved"]);
    run(&["managed-v3", "clone", "--images", path, "saved", "clone"]);
    run(&["managed-v3", "rollback", "--images", path, "clone"]);
    run(&["managed-v3", "audit", "--images", path]);
    assert!(run(&["managed-v3", "info", "--images", path]).contains("pool_uuid"));
}

#[test]
fn managed_migration_preserves_sparse_data_hardlinks_and_attributes() {
    use argosfs::types::VolumeConfig;
    use std::ffi::OsStr;
    let source_dir = tempfile::tempdir().unwrap();
    let source_paths = vec![source_dir.path().join("source.img")];
    let config = VolumeConfig {
        k: 1,
        m: 0,
        l2_cache_bytes: 0,
        ..Default::default()
    };
    let source =
        ArgosFs::create_loop(&source_paths, config, 128 * 1024 * 1024, "source", false).unwrap();
    let sub = source.mkdir("/sub", 0o755).unwrap();
    let id = source.create_file_path("/sub/file", 0o640).unwrap();
    source.write_inode_range(id, 0, b"first").unwrap();
    source
        .write_inode_range(id, 4 * 1024 * 1024 + 3, b"tail")
        .unwrap();
    source.link_at(id, 1, OsStr::new("alias")).unwrap();
    source.symlink_path("sub/file", "/symlink").unwrap();
    source.setxattr_inode(id, "user.tag", b"metadata").unwrap();
    source.mark_clean_unmount().unwrap();
    drop(source);
    let target_dir = tempfile::tempdir().unwrap();
    let target_paths = images(&target_dir, 1);
    let mut target =
        ManagedPool::format(BackendKind::LoopBlock, &target_paths, 1, 0, "target").unwrap();
    // A live source handle prevents migration before staging creation.
    let source = ArgosFs::open_loop(&source_paths, false).unwrap();
    assert_eq!(source.read_inode(id, 0, 5, false).unwrap(), b"first");
    assert_eq!(
        source.read_inode(id, 4 * 1024 * 1024, 7, false).unwrap(),
        b"\0\0\0tail"
    );
    assert!(target
        .migrate_from(BackendKind::LoopBlock, &source_paths, "stage")
        .is_err());
    drop(source);
    let report = target
        .migrate_from(BackendKind::LoopBlock, &source_paths, "stage")
        .unwrap();
    assert_eq!(report.inodes, 4);
    assert!(report.verified_bytes < report.logical_bytes);
    let sub_id = target.fs.lookup("live", 1, b"sub").unwrap().unwrap();
    let file = target.fs.lookup("live", sub_id, b"file").unwrap().unwrap();
    assert_eq!(target.fs.lookup("live", 1, b"alias").unwrap(), Some(file));
    assert_eq!(target.fs.stat("live", file).unwrap().nlink(), 2);
    assert_eq!(target.fs.read_at("live", file, 0, 5).unwrap(), b"first");
    assert_eq!(
        target.fs.read_at("live", file, 4 * 1024 * 1024, 7).unwrap(),
        b"\0\0\0tail"
    );
    assert_eq!(
        target.fs.read_at("live", file, 1024 * 1024, 128).unwrap(),
        vec![0; 128]
    );
    assert_eq!(
        target.fs.getxattr("live", file, "user.tag").unwrap(),
        b"metadata"
    );
    let sym = target.fs.lookup("live", 1, b"symlink").unwrap().unwrap();
    assert_eq!(target.fs.readlink("live", sym).unwrap(), b"sub/file");
    assert_eq!(target.fs.stat("live", file).unwrap().mode, 0o640);
    target.fs.audit().unwrap();
    drop(target);
    let target = ManagedPool::open(BackendKind::LoopBlock, &target_paths, false).unwrap();
    assert_eq!(target.fs.lookup("stage", 1, b"alias").unwrap(), Some(file));
    target.fs.audit().unwrap();
    let source = ArgosFs::open_loop(&source_paths, false).unwrap();
    assert_eq!(source.resolve_path("/sub/file", true).unwrap(), id);
    assert_eq!(source.resolve_path("/alias", true).unwrap(), id);
    assert_eq!(source.resolve_path("/sub", true).unwrap(), sub);
}

#[test]
fn managed_migration_preserves_and_enforces_quota() {
    use argosfs::types::VolumeConfig;
    let source_dir = tempfile::tempdir().unwrap();
    let source_paths = vec![source_dir.path().join("source.img")];
    let source = ArgosFs::create_loop(
        &source_paths,
        VolumeConfig {
            k: 1,
            m: 0,
            l2_cache_bytes: 0,
            ..Default::default()
        },
        64 * 1024 * 1024,
        "source",
        false,
    )
    .unwrap();
    source.mkdir("/quota", 0o755).unwrap();
    source.set_directory_quota("/quota", 4096).unwrap();
    source.mark_clean_unmount().unwrap();
    drop(source);
    let target_dir = tempfile::tempdir().unwrap();
    let target_paths = images(&target_dir, 1);
    let mut target =
        ManagedPool::format(BackendKind::LoopBlock, &target_paths, 1, 0, "target").unwrap();
    target
        .migrate_from(BackendKind::LoopBlock, &source_paths, "stage")
        .unwrap();
    let dir = target.fs.lookup("live", 1, b"quota").unwrap().unwrap();
    assert_eq!(
        target.fs.directory_quota("live", dir).unwrap(),
        (Some(4096), 0)
    );
    let file = target
        .fs
        .create("live", dir, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    assert!(target
        .fs
        .write_at("live", file, 0, &vec![1; 4097], &target.layout)
        .is_err());
    target
        .fs
        .write_at("live", file, 0, &vec![1; 4096], &target.layout)
        .unwrap();
    assert_eq!(
        target.fs.directory_quota("live", dir).unwrap(),
        (Some(4096), 4096)
    );
    target.fs.audit().unwrap();
}

#[test]
fn managed_pool_corrupt_catalog_and_wrong_device_type_fail_closed() {
    use argosfs::raw_format::{RawSuperblock, PRIMARY_SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE};
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 1);
    assert!(ManagedPool::format(BackendKind::RawBlock, &paths, 1, 0, "invalid").is_err());
    drop(ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "managed").unwrap());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&paths[0])
        .unwrap();
    let mut bytes = [0; SUPERBLOCK_SIZE];
    file.read_exact_at(&mut bytes, PRIMARY_SUPERBLOCK_OFFSET)
        .unwrap();
    let header = RawSuperblock::decode(&bytes).unwrap();
    file.write_all_at(b"BAD", header.allocator.offset).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
    assert!(ArgosFs::open_loop(&paths, false).is_err());
}

#[test]
fn managed_topology_add_evacuate_remove_and_reopen_retired_members() {
    use argosfs::storage::raw::paged_metadata::objects::ObjectLayout;
    let dir = tempfile::tempdir().unwrap();
    let paths = (0..4)
        .map(|i| {
            let p = dir.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(96 * 1024 * 1024)
                .unwrap();
            p
        })
        .collect::<Vec<_>>();
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "topology").unwrap();
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", file, 0, b"historic", &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs
        .write_at("live", file, 0, b"current!", &pool.layout)
        .unwrap();
    let uuid = pool.pool_uuid;
    let pool = pool.reconfigure(&paths[3..], &[], 2, 2, None).unwrap();
    assert_eq!(pool.metadata_epoch(), 1);
    assert_eq!(pool.available.len(), 4);
    assert_eq!(pool.pool_uuid, uuid);
    assert_eq!(pool.fs.read_at("saved", file, 0, 100).unwrap(), b"historic");
    drop(pool);
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let remaining = ObjectLayout {
        devices: vec!["disk-0001".into(), "disk-0002".into(), "disk-0003".into()],
        data_shards: 2,
        parity_shards: 1,
        ..pool.layout.clone()
    };
    pool.fs.start_evacuation("disk-0000", remaining).unwrap();
    for _ in 0..128 {
        if pool.fs.evacuation_step(16).unwrap().complete {
            break;
        }
    }
    assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
    let pool = pool
        .reconfigure(&[], &["disk-0000".into()], 2, 1, None)
        .unwrap();
    assert_eq!(pool.metadata_epoch(), 2);
    assert_eq!(pool.available, vec!["disk-0001", "disk-0002", "disk-0003"]);
    assert!(pool.fs.evacuation_progress().unwrap().is_none());
    assert_eq!(pool.fs.read_at("saved", file, 0, 100).unwrap(), b"historic");
    assert_eq!(pool.fs.read_at("live", file, 0, 100).unwrap(), b"current!");
    pool.fs.audit().unwrap();
    drop(pool);
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..1], true).is_err());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.available.len(), 3);
    assert_eq!(pool.metadata_epoch(), 2);
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], false)
        .unwrap()
        .grow_metadata(8 * 1024 * 1024)
        .unwrap();
    assert_eq!(pool.metadata_epoch(), 3);
    assert_eq!(pool.fs.read_at("saved", file, 0, 100).unwrap(), b"historic");
    pool.fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.metadata_epoch(), 3);
    assert_eq!(pool.available.len(), 3);
}

#[test]
fn managed_topology_refuses_member_with_owned_data() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "topology").unwrap();
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", file, 0, b"still owned", &pool.layout)
        .unwrap();
    let txid = pool.fs.txid();
    assert!(pool
        .reconfigure(&[], &["disk-0000".into()], 1, 1, None)
        .is_err());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.metadata_epoch(), 0);
    assert_eq!(pool.fs.txid(), txid);
    assert_eq!(
        pool.fs.read_at("live", file, 0, 100).unwrap(),
        b"still owned"
    );
}

#[test]
fn managed_missing_member_replacement_preserves_encrypted_history_and_fences_return() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 4);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "replace").unwrap();
    assert_eq!(pool.fs.add_key_epoch("replacement test key").unwrap(), 1);
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o640, 0, 0)
        .unwrap();
    let history = vec![19u8; 65539];
    let current = (0..90000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    pool.fs
        .write_at("live", file, 0, &history, &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs
        .write_at("live", file, 0, &current, &pool.layout)
        .unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..3], true).unwrap();
    // Exact ciphertext reconstruction needs no unlocked plaintext key.
    let (mut pool, report) = pool.replace_missing("disk-0000", paths[3].clone()).unwrap();
    assert!(report.objects >= 2);
    assert!(report.bytes > 0);
    assert_eq!(pool.metadata_epoch(), 1);
    assert_eq!(pool.available.len(), 3);
    pool.fs.unlock_epoch(1, "replacement test key").unwrap();
    assert_eq!(
        pool.fs.read_at("live", file, 0, current.len()).unwrap(),
        current
    );
    assert_eq!(
        pool.fs.read_at("saved", file, 0, history.len()).unwrap(),
        history
    );
    pool.fs.audit().unwrap();
    drop(pool);
    let active = vec![paths[3].clone(), paths[1].clone(), paths[2].clone()];
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
    pool.fs.unlock_epoch(1, "replacement test key").unwrap();
    pool.fs
        .write_at("live", file, 0, b"after replacement", &pool.layout)
        .unwrap();
    pool.fs.audit().unwrap();
    drop(pool);
    // The old disk at the same logical ID is not a valid current voter.
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..3], false).is_err());
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..1], true).is_err());
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..3], true).unwrap();
    assert_eq!(pool.available, vec!["disk-0001", "disk-0002"]);
    pool.fs.unlock_epoch(1, "replacement test key").unwrap();
    assert_eq!(
        pool.fs.read_at("live", file, 0, 17).unwrap(),
        b"after replacement"
    );
    drop(pool);
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &active, false)
        .unwrap()
        .grow_metadata(8 * 1024 * 1024)
        .unwrap();
    assert_eq!(pool.metadata_epoch(), 2);
    pool.fs.unlock_epoch(1, "replacement test key").unwrap();
    assert_eq!(
        pool.fs.read_at("saved", file, 0, history.len()).unwrap(),
        history
    );
    pool.fs.audit().unwrap();
}

#[test]
fn managed_missing_member_replacement_refuses_unrecoverable_object() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 4);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 3, 0, "no-parity").unwrap();
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", file, 0, b"unrecoverable", &pool.layout)
        .unwrap();
    let txid = pool.fs.txid();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..3], true).unwrap();
    assert!(pool.replace_missing("disk-0000", paths[3].clone()).is_err());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..3], false).unwrap();
    assert_eq!(pool.metadata_epoch(), 0);
    assert_eq!(pool.fs.txid(), txid);
    assert_eq!(
        pool.fs.read_at("live", file, 0, 100).unwrap(),
        b"unrecoverable"
    );
    pool.fs.audit().unwrap();
}

#[test]
fn managed_multi_member_replacement_preserves_history_and_rejects_incomplete_set() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 7);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..5], 3, 2, "multi-replace").unwrap();
    pool.fs.add_key_epoch("multi key").unwrap();
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let historical = vec![31; 65539];
    let current = (0..80000).map(|i| (i % 233) as u8).collect::<Vec<_>>();
    pool.fs
        .write_at("live", file, 0, &historical, &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs
        .write_at("live", file, 0, &current, &pool.layout)
        .unwrap();
    let txid = pool.fs.txid();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[2..5], true).unwrap();
    assert!(pool.replace_missing("disk-0000", paths[5].clone()).is_err());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[2..5], true).unwrap();
    assert_eq!(pool.fs.txid(), txid);
    let (mut pool, report) = pool
        .replace_missing_members(vec![
            ("disk-0000".into(), paths[5].clone()),
            ("disk-0001".into(), paths[6].clone()),
        ])
        .unwrap();
    assert!(report.objects >= 4);
    assert_eq!(pool.metadata_epoch(), 1);
    pool.fs.unlock_epoch(1, "multi key").unwrap();
    assert_eq!(
        pool.fs.read_at("live", file, 0, current.len()).unwrap(),
        current
    );
    assert_eq!(
        pool.fs.read_at("saved", file, 0, historical.len()).unwrap(),
        historical
    );
    pool.fs.audit().unwrap();
    drop(pool);
    assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..5], false).is_err());
    let active = paths[2..].to_vec();
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
    pool.fs.unlock_epoch(1, "multi key").unwrap();
    pool.fs
        .write_at("live", file, 0, b"after", &pool.layout)
        .unwrap();
    assert_eq!(pool.fs.read_at("live", file, 0, 5).unwrap(), b"after");
    pool.fs.audit().unwrap();
}

#[test]
#[ignore = "large actual inode and directory-entry workload"]
fn managed_large_actual_namespace_cold_open_and_snapshot() {
    use std::time::Instant;
    let count = std::env::var("ARGOSFS_MANAGED_NAMESPACE_FILES")
        .ok()
        .map(|s| s.parse::<usize>().unwrap())
        .unwrap_or(10_000);
    assert!((128..=1_000_000).contains(&count));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("namespace.img");
    // Sparse image; arena sizing follows the actual managed geometry.
    let capacity = (count as u64 * 65536).max(256 * 1024 * 1024);
    std::fs::File::create(&path)
        .unwrap()
        .set_len(capacity)
        .unwrap();
    let paths = vec![path];
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "namespace-scale").unwrap();
    let start = Instant::now();
    let dir = pool
        .fs
        .create("live", 1, b"files", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    for first in (0..count).step_by(128) {
        let names = (first..(first + 128).min(count))
            .map(|i| format!("file-{i:08}").into_bytes())
            .collect::<Vec<_>>();
        pool.fs
            .create_empty_files("live", dir, &names, 0o600, 0, 0)
            .unwrap();
        pool.fs.rotate().unwrap();
        pool.fs.collect_nodes(128).unwrap();
        if first % 1024 == 0 {
            eprintln!(
                "actual namespace: {} / {count} files",
                (first + names.len()).min(count)
            );
        }
    }
    let build = start.elapsed();
    let start = Instant::now();
    pool.fs.fork_view("live", "saved", false).unwrap();
    let snapshot = start.elapsed();
    drop(pool);
    let start = Instant::now();
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let cold = start.elapsed();
    let start = Instant::now();
    let name = format!("file-{:08}", count / 2);
    let id = pool
        .fs
        .lookup("live", dir, name.as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(pool.fs.stat("live", id).unwrap().kind, NamespaceKind::File);
    let lookup = start.elapsed();
    let start = Instant::now();
    let (entries, more) = pool
        .fs
        .readdir_at("live", dir, (count - 16) as u64, 16)
        .unwrap();
    assert_eq!(entries.len(), 16);
    assert!(!more);
    assert_eq!(
        entries.last().unwrap().0,
        format!("file-{:08}", count - 1).into_bytes()
    );
    let seek = start.elapsed();
    pool.fs
        .rename("live", dir, name.as_bytes(), dir, b"renamed")
        .unwrap();
    assert_eq!(
        pool.fs.lookup("saved", dir, name.as_bytes()).unwrap(),
        Some(id)
    );
    assert_eq!(pool.fs.lookup("live", dir, b"renamed").unwrap(), Some(id));
    let report = pool.fs.audit().unwrap();
    eprintln!("actual namespace {count} files: build={build:?}, snapshot={snapshot:?}, cold_open={cold:?}, lookup={lookup:?}, tail_seek={seek:?}, namespace_nodes={}, retired_edges={}",report.namespace_nodes,report.retired_edges);
}
