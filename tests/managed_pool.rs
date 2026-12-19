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
        "managed",
        "mkfs",
        "--images",
        path,
        "--data-shards",
        "1",
        "--parity-shards",
        "0",
    ]);
    assert!(output.contains(r#""format":"block-tree""#));
    run(&["managed", "snapshot", "--images", path, "saved"]);
    run(&["managed", "clone", "--images", path, "saved", "clone"]);
    run(&["managed", "rollback", "--images", path, "clone"]);
    run(&["managed", "audit", "--images", path]);
    assert!(run(&["managed", "info", "--images", path]).contains("pool_uuid"));
}

#[test]
fn managed_cli_rejects_legacy_flags_and_formats_block_tree() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let image_arg = paths
        .iter()
        .map(|path| path.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",");
    for flag in ["--ec-metadata", "--arena-size=64MiB", "--block-tree"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args([
                "managed",
                "mkfs",
                "--images",
                &image_arg,
                "--data-shards",
                "2",
                "--parity-shards",
                "1",
                flag,
            ])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{flag} should be rejected");
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "managed",
            "mkfs",
            "--images",
            &image_arg,
            "--data-shards",
            "2",
            "--parity-shards",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"format\":\"block-tree\""), "{stdout}");
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    pool.fs.audit().unwrap();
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
}

#[test]
fn managed_topology_add_evacuate_remove_and_reopen_retired_members() {
    exercise_managed_topology(96 * 1024 * 1024);
}

#[test]
fn managed_topology_at_large_layout_boundary() {
    exercise_managed_topology(128 * 1024 * 1024);
}

fn exercise_managed_topology(capacity: u64) {
    use argosfs::storage::raw::paged_metadata::objects::ObjectLayout;
    let dir = tempfile::tempdir().unwrap();
    let paths = (0..4)
        .map(|i| {
            let p = dir.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(capacity)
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
    let pool = pool.reconfigure(&paths[3..], &[], 2, 2).unwrap();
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
    let pool = pool.reconfigure(&[], &["disk-0000".into()], 2, 1).unwrap();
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
        .reconfigure(&[], &[], 1, 2)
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
    assert!(pool.reconfigure(&[], &["disk-0000".into()], 1, 1).is_err());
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
        .reconfigure(&[], &[], 1, 2)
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
        ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "no-parity").unwrap();
    let file = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let mut no_parity = pool.layout.clone();
    no_parity.data_shards = 3;
    no_parity.parity_shards = 0;
    pool.fs
        .write_at("live", file, 0, b"unrecoverable", &no_parity)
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

#[test]
fn production_cli_formats_imports_exports_and_preflights_managed_pool() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("pool.img");
    let source = dir.path().join("source");
    let output = dir.path().join("output");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("regular"), b"metadata cutover").unwrap();
    std::fs::hard_link(source.join("regular"), source.join("hard")).unwrap();
    symlink("regular", source.join("symlink")).unwrap();
    let image = image.to_str().unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    run(&[
        "mkfs",
        "--images",
        image,
        "--k",
        "1",
        "--m",
        "0",
        "--image-size",
        "96MiB",
        "--compression",
        "zstd",
    ]);
    run(&[
        "import-tree",
        "--images",
        image,
        source.to_str().unwrap(),
        "/",
    ]);
    // Retrying an import must adopt previously published symlinks and hardlinks.
    run(&[
        "import-tree",
        "--images",
        image,
        source.to_str().unwrap(),
        "/",
    ]);
    // A conflict after a staged create must not flush the failed batch.
    let conflicting = dir.path().join("conflicting");
    std::fs::create_dir(&conflicting).unwrap();
    std::fs::write(conflicting.join("a-uncommitted"), b"").unwrap();
    symlink("different", conflicting.join("symlink")).unwrap();
    let failed = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "import-tree",
            "--images",
            image,
            conflicting.to_str().unwrap(),
            "/",
        ])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("import symlink conflicts"));
    {
        let recovered =
            ManagedPool::open(BackendKind::LoopBlock, &[PathBuf::from(image)], false).unwrap();
        assert_eq!(
            recovered.fs.lookup("live", 1, b"a-uncommitted").unwrap(),
            None
        );
        recovered.fs.audit().unwrap();
    }
    run(&["preflight-root", "--images", image, "--mode", "rw"]);
    run(&["inspect-pool", "--images", image]);
    run(&["verify-journal", "--images", image]);
    run(&["export-tree", "--images", image, output.to_str().unwrap()]);
    assert_eq!(
        std::fs::read(output.join("regular")).unwrap(),
        b"metadata cutover"
    );
    assert_eq!(
        std::fs::read_link(output.join("symlink")).unwrap(),
        PathBuf::from("regular")
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        std::fs::metadata(output.join("regular")).unwrap().ino(),
        std::fs::metadata(output.join("hard")).unwrap().ino()
    );
    let pool = ManagedPool::open(BackendKind::LoopBlock, &[PathBuf::from(image)], false).unwrap();
    assert_eq!(pool.layout.compression, argosfs::Compression::Zstd);
    pool.fs.audit().unwrap();
}

#[test]
fn ordered_acl_persists_inherits_and_is_snapshot_scoped() {
    use argosfs::storage::raw::paged_metadata::objects::{FileCreate, NamespaceKind};
    use argosfs::types::{Nfs4Ace, Nfs4AceType, Nfs4Acl};
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("acl.img");
    std::fs::File::create(&image)
        .unwrap()
        .set_len(96 * 1024 * 1024)
        .unwrap();
    let mut pool = ManagedPool::format(
        BackendKind::LoopBlock,
        std::slice::from_ref(&image),
        1,
        0,
        "acl",
    )
    .unwrap();
    let parent = pool
        .fs
        .create(
            "live",
            1,
            b"directory",
            NamespaceKind::Directory,
            0o777,
            1000,
            1001,
        )
        .unwrap();
    let acl = Nfs4Acl {
        entries: vec![
            Nfs4Ace {
                ace_type: Nfs4AceType::Deny,
                principal: "uid:1002".into(),
                flags: vec!["file-inherit".into(), "directory-inherit".into()],
                permissions: vec!["write-data".into()],
            },
            Nfs4Ace {
                ace_type: Nfs4AceType::Allow,
                principal: "EVERYONE@".into(),
                flags: vec!["file-inherit".into(), "directory-inherit".into()],
                permissions: vec!["all".into()],
            },
        ],
    };
    let name = "system.argosfs.nfs4_acl";
    pool.fs
        .setxattr("live", parent, name, &serde_json::to_vec(&acl).unwrap())
        .unwrap();
    let single = pool
        .fs
        .create(
            "live",
            parent,
            b"single",
            NamespaceKind::File,
            0o666,
            1000,
            1001,
        )
        .unwrap();
    let batch = pool
        .fs
        .create_files(
            "live",
            &[FileCreate {
                parent,
                name: b"batch",
                mode: 0o666,
                umask: 0,
                uid: 1000,
                gid: 1001,
            }],
        )
        .unwrap()[0];
    let expected = pool.fs.getxattr("live", single, name).unwrap();
    assert_eq!(pool.fs.getxattr("live", batch, name).unwrap(), expected);
    assert!(pool
        .fs
        .listxattr("live", single)
        .unwrap()
        .contains(&name.into()));
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs.removexattr("live", single, name).unwrap();
    assert!(pool.fs.getxattr("live", single, name).is_err());
    assert_eq!(pool.fs.getxattr("saved", single, name).unwrap(), expected);
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &[image], false).unwrap();
    assert_eq!(pool.fs.getxattr("saved", single, name).unwrap(), expected);
    pool.fs.audit().unwrap();
}

#[test]
fn file_capability_metadata_is_cleared_by_payload_and_owner_changes() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 1);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "capabilities").unwrap();
    let id = pool
        .fs
        .create("live", 1, b"program", NamespaceKind::File, 0o755, 0, 0)
        .unwrap();
    let name = "security.capability";
    let mut cap = vec![0u8; 20];
    cap[..4].copy_from_slice(&0x02000001u32.to_le_bytes());
    cap[4..8].copy_from_slice(&1u32.to_le_bytes());
    pool.fs.setxattr("live", id, name, &cap).unwrap();
    assert_eq!(pool.fs.getxattr("live", id, name).unwrap(), cap);
    pool.fs.fork_view("live", "old", false).unwrap();
    pool.fs
        .write_at("live", id, 0, b"changed", &pool.layout)
        .unwrap();
    assert!(pool.fs.getxattr("live", id, name).is_err());
    assert_eq!(pool.fs.getxattr("old", id, name).unwrap(), cap);
    pool.fs.setxattr("live", id, name, &cap).unwrap();
    pool.fs
        .set_attributes("live", id, None, Some((1000, 1000)), None)
        .unwrap();
    assert!(pool.fs.getxattr("live", id, name).is_err());
    pool.fs.audit().unwrap();
}

#[test]
fn standard_path_commands_use_certified_pool_selector_and_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 1);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "paths").unwrap();
    let a = pool
        .fs
        .create("live", 1, b"a", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    let b = pool
        .fs
        .create("live", a, b"b", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    pool.fs
        .symlink("live", 1, b"absolute", b"/a/b", 0, 0)
        .unwrap();
    pool.fs.symlink("live", a, b"relative", b"b", 0, 0).unwrap();
    pool.fs
        .symlink("live", b, b"cycle", b"cycle", 0, 0)
        .unwrap();
    assert_eq!(
        pool.fs.resolve_path("live", b"/absolute/..", true).unwrap(),
        a
    );
    assert_eq!(
        pool.fs.resolve_path("live", b"/a/relative", true).unwrap(),
        b
    );
    assert!(pool.fs.resolve_path("live", b"/a/b/cycle", true).is_err());
    assert_ne!(
        pool.fs.resolve_path("live", b"/absolute", false).unwrap(),
        b
    );
    drop(pool);
    let config = dir.path().join("pool.json");
    std::fs::write(
        &config,
        serde_json::to_vec(
            &serde_json::json!({"backend":"loop","images":["disk-0.img"],"pool":"paths"}),
        )
        .unwrap(),
    )
    .unwrap();
    let local = dir.path().join("input");
    std::fs::write(&local, b"hello certified paths").unwrap();
    let config = config.to_str().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    run(&["mkdir", config, "/absolute/c"]);
    run(&["put", config, local.to_str().unwrap(), "/absolute/c/file"]);
    run(&[
        "rename",
        config,
        "/absolute/c/file",
        "/a/relative/c/renamed",
    ]);
    assert_eq!(
        run(&["cat", config, "/a/b/c/renamed"]),
        b"hello certified paths"
    );
    run(&["snapshot", config, "saved"]);
    run(&["truncate", config, "/absolute/c/renamed", "5"]);
    assert_eq!(run(&["cat", config, "/a/b/c/renamed"]), b"hello");
    let out = dir.path().join("output");
    run(&["get", config, "/absolute/c/renamed", out.to_str().unwrap()]);
    assert_eq!(std::fs::read(&out).unwrap(), b"hello");
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let id = pool
        .fs
        .resolve_path("saved", b"/a/b/c/renamed", true)
        .unwrap();
    assert_eq!(
        pool.fs.read_at("saved", id, 0, 64).unwrap(),
        b"hello certified paths"
    );
    pool.fs.audit().unwrap();
}

#[test]
fn production_key_provisioning_and_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.img");
    std::fs::File::create(&image)
        .unwrap()
        .set_len(96 * 1024 * 1024)
        .unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "test key file\n").unwrap();
    let selector = dir.path().join("pool.json");
    std::fs::write(&selector, r#"{"backend":"loop","images":["disk.img"]}"#).unwrap();
    drop(
        ManagedPool::format(
            BackendKind::LoopBlock,
            std::slice::from_ref(&image),
            1,
            0,
            "keys",
        )
        .unwrap(),
    );
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&[
        "enable-encryption",
        selector.to_str().unwrap(),
        "--key-file",
        key.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!run(&[
        "preflight-root",
        "--pool-config",
        selector.to_str().unwrap()
    ])
    .status
    .success());
    std::fs::write(
        &selector,
        r#"{"backend":"loop","images":["disk.img"],"key_files":{"1":"key"}}"#,
    )
    .unwrap();
    assert!(run(&[
        "preflight-root",
        "--pool-config",
        selector.to_str().unwrap()
    ])
    .status
    .success());
    let source = dir.path().join("payload");
    std::fs::write(&source, b"encrypted data").unwrap();
    let output = run(&[
        "put",
        selector.to_str().unwrap(),
        source.to_str().unwrap(),
        "/payload",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = run(&["cat", selector.to_str().unwrap(), "/payload"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"encrypted data");
    std::fs::write(&key, "wrong key").unwrap();
    assert!(!run(&[
        "preflight-root",
        "--pool-config",
        selector.to_str().unwrap()
    ])
    .status
    .success());
}

#[test]
fn production_maintenance_and_autopilot_use_the_certified_graph() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let selector = dir.path().join("pool.json");
    std::fs::write(
        &selector,
        r#"{"backend":"loop","images":["disk-0.img","disk-1.img","disk-2.img"]}"#,
    )
    .unwrap();
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "maintenance").unwrap();
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", id, 0, b"history", &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    let txid = pool.fs.txid();
    drop(pool);
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let path = selector.to_str().unwrap();
    let plan = run(&["autopilot", path, "--dry-run"]);
    assert_eq!(plan["decisions"][0]["chosen_action"], "start-scrub");
    assert_eq!(plan["health"]["txid"], txid);
    let plan = run(&["autopilot", path, "--once"]);
    assert_eq!(plan["decisions"][0]["executed"], true);
    let progress = run(&["scrub", path]);
    assert_eq!(progress["complete"], true);
    assert_eq!(progress["failed"], 0);
    assert_eq!(run(&["rebalance", path])["rewritten_objects"], 1);
    assert_eq!(
        run(&["rebalance", path, "--member", "disk-0000"])["rewritten_objects"],
        0
    );
    assert!(run(&["fsck", path, "--repair"])["metadata_audit"].is_object());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.fs.read_at("saved", id, 0, 32).unwrap(), b"history");
    pool.fs.audit().unwrap();
}

#[test]
fn autopilot_applies_tier_policy_and_reports_telemetry() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 2);
    let pool_selector = dir.path().join("pool.json");
    std::fs::write(
        &pool_selector,
        r#"{"backend":"loop","images":["disk-0.img","disk-1.img"]}"#,
    )
    .unwrap();
    let policy = dir.path().join("autopilot.json");
    std::fs::write(
        &policy,
        r#"{
  "mode": "safe",
  "scrub": {"interval_seconds": 86400},
  "placement": {"hot_max_bytes": 16}
}"#,
    )
    .unwrap();
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 0, "tiers").unwrap();
    let small = pool
        .fs
        .create("live", 1, b"small", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", small, 0, b"tiny", &pool.layout)
        .unwrap();
    let large = pool
        .fs
        .create("live", 1, b"large", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", large, 0, &[3u8; 4096], &pool.layout)
        .unwrap();
    pool.fs.audit().unwrap();
    drop(pool);
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let selector = pool_selector.to_str().unwrap();
    let plan = run(&[
        "autopilot",
        selector,
        "--policy",
        policy.to_str().unwrap(),
        "--once",
    ]);
    // An initial scrub is due because the pool has never been scrubbed.
    assert_eq!(plan["decisions"][0]["chosen_action"], "start-scrub");
    assert!(plan["telemetry"]["tiers"].is_object());
    // A second pass reaches the tier policy.
    let plan = run(&[
        "autopilot",
        selector,
        "--policy",
        policy.to_str().unwrap(),
        "--once",
    ]);
    let mut action = plan["decisions"][0]["chosen_action"]
        .as_str()
        .unwrap()
        .to_string();
    // Safe mode advances one object per cycle, so drive the scrub to the end
    // before the tier policy becomes the next action.
    for _ in 0..64 {
        if action == "apply-tier-policy" {
            break;
        }
        assert!(
            action == "resume-scrub" || action == "start-scrub",
            "unexpected plan: {plan}"
        );
        let next = run(&[
            "autopilot",
            selector,
            "--policy",
            policy.to_str().unwrap(),
            "--once",
        ]);
        action = next["decisions"][0]["chosen_action"]
            .as_str()
            .unwrap()
            .to_string();
        if action == "apply-tier-policy" {
            assert_eq!(next["result"]["progress"]["migrated"], 1);
            // The pass that migrated also reports the resulting placement.
            let telemetry = &next["telemetry"]["tiers"];
            assert!(telemetry["hot"]["inodes"].as_u64().unwrap() >= 1);
            break;
        }
    }
    assert_eq!(action, "apply-tier-policy");
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.fs.read_at("live", small, 0, 16).unwrap(), b"tiny");
    assert_eq!(pool.fs.stat("live", small).unwrap().storage_class, {
        argosfs::types::StorageTier::Hot
    });
    pool.fs.audit().unwrap();
}

#[test]
fn host_volume_formats_and_round_trips_through_the_certified_engine() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("volume");
    std::fs::create_dir(&root).unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let root_arg = root.to_str().unwrap();
    // A host volume is formatted by the same BlockTree engine as a block pool.
    let formatted = run(&["mkfs", root_arg, "--disks", "2", "--k", "2", "--m", "0"]);
    let parsed: serde_json::Value = serde_json::from_slice(&formatted).unwrap();
    assert_eq!(parsed["backend"], "host");
    assert_eq!(parsed["format"], "block-tree");
    // Members live inside the volume so the whole tree stays movable.
    for index in 0..2 {
        assert!(root
            .join(format!(".argosfs/host/disk-{index:04}.img"))
            .is_file());
    }
    // The retired directory metadata must never appear.
    assert!(!root.join(".argosfs/meta.json").exists());

    let local = dir.path().join("payload.txt");
    std::fs::write(&local, b"host volume payload").unwrap();
    run(&["put", root_arg, local.to_str().unwrap(), "/doc"]);
    let listed = run(&["ls", root_arg, "/"]);
    assert!(String::from_utf8_lossy(&listed).contains("doc"));
    let read = run(&["cat", root_arg, "/doc"]);
    assert_eq!(read, b"host volume payload");

    // Directory, quota and snapshot operations go through the same engine.
    run(&["mkdir", root_arg, "/dir"]);
    run(&["set-quota", root_arg, "/dir", "1048576"]);
    let quota = run(&["quota", root_arg, "/dir"]);
    let quota: serde_json::Value = serde_json::from_slice(&quota).unwrap();
    assert_eq!(quota["limit_bytes"], 1048576);
    run(&["snapshot", root_arg, "saved"]);
    assert_eq!(run(&["cat", root_arg, "/doc"]), b"host volume payload");

    // A second format attempt must refuse to overwrite the populated volume.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args(["mkfs", root_arg, "--disks", "2", "--k", "2", "--m", "0"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "populated host volume was overwritten"
    );
}

#[test]
fn capos_boot_sequence_scan_replay_fsck_preflight_and_root_mount() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 2);
    let run = |args: &[&str]| -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| -> Vec<u8> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    let images_arg = format!("{},{}", paths[0].display(), paths[1].display());
    ok(&[
        "mkfs",
        "--backend",
        "loop",
        "--images",
        &images_arg,
        "--k",
        "2",
        "--m",
        "0",
    ]);

    // 1. scan reports the certified superblock as valid and clean, which is
    // what the initramfs uses to decide whether replay/fsck are needed.
    let scan = ok(&[
        "scan",
        "--backend",
        "loop",
        "--images",
        &images_arg,
        "--json",
    ]);
    let scan: serde_json::Value = serde_json::from_slice(&scan).unwrap();
    assert_eq!(scan.as_array().unwrap().len(), 2);
    for device in scan.as_array().unwrap() {
        assert_eq!(device["valid"], true);
        assert_eq!(device["clean"], true);
        assert!(device["pool_uuid"].is_string());
    }

    // 2. replay on a certified root is a no-op that reports the metadata
    // source instead of pretending a journal was replayed.
    let replay = ok(&[
        "replay-journal",
        "--backend",
        "loop",
        "--images",
        &images_arg,
    ]);
    let replay: serde_json::Value = serde_json::from_slice(&replay).unwrap();
    assert_eq!(replay["metadata_source"], "certified-root");
    assert_eq!(replay["replayed"], false);
    assert_eq!(replay["invalid_entries"], 0);

    // 3. fsck audits the certified graph.
    let fsck = ok(&["fsck", "--backend", "loop", "--images", &images_arg]);
    let fsck: serde_json::Value = serde_json::from_slice(&fsck).unwrap();
    assert!(fsck["metadata_audit"].is_object());

    // 4. preflight decides mountability.
    let preflight = ok(&[
        "preflight-root",
        "--backend",
        "loop",
        "--images",
        &images_arg,
        "--mode",
        "rw",
        "--json",
    ]);
    let preflight: serde_json::Value = serde_json::from_slice(&preflight).unwrap();
    assert_eq!(preflight["ok"], true);
    assert_eq!(preflight["recommended_mode"], "rw");

    // 5. The mount path the initramfs actually uses: a root mount exposing the
    // owner-only control socket that is then handed to the new root.
    let target = dir.path().join("sysroot");
    std::fs::create_dir(&target).unwrap();
    let control = dir.path().join("control");
    std::fs::create_dir(&control).unwrap();
    std::fs::set_permissions(
        &control,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let socket = control.join("root.sock");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "mount-root",
            "--backend",
            "loop",
            "--images",
            &images_arg,
            "--target",
            target.to_str().unwrap(),
            "--mode",
            "rw",
            "--foreground",
            "--control-socket",
            socket.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut mounted = false;
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if target.join("").exists()
            && std::fs::read_to_string("/proc/mounts")
                .map(|m| m.contains(&format!("{} ", target.display())))
                .unwrap_or(false)
        {
            mounted = true;
            break;
        }
    }
    if !mounted {
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        panic!(
            "root mount did not appear: {}{}",
            String::from_utf8_lossy(&out.stdout),
            stderr
        );
    }
    // `sbin/init` is what the initramfs requires before calling switch_root.
    std::fs::create_dir_all(target.join("sbin")).unwrap();
    std::fs::write(target.join("sbin/init"), b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(
        target.join("sbin/init"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let health = ok(&[
        "managed",
        "control",
        "--socket",
        socket.to_str().unwrap(),
        "health",
    ]);
    let health: serde_json::Value = serde_json::from_slice(&health).unwrap();
    assert_eq!(health["healthy"], true);
    assert_eq!(health["view"], "live");
    // The root monitor must refuse mutations, since its safety does not depend
    // on a reachable original mountpoint after switch_root.
    let refused = run(&[
        "managed",
        "control",
        "--socket",
        socket.to_str().unwrap(),
        "extend-metadata",
        "--bytes",
        "8388608",
    ]);
    assert!(!refused.status.success());
    assert!(std::process::Command::new("fusermount3")
        .arg("-u")
        .arg(&target)
        .status()
        .unwrap()
        .success());
    assert!(child.wait().unwrap().success());
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    // The write performed through the mounted root survives the unmount.
    assert!(pool.fs.resolve_path("live", b"/sbin/init", false).unwrap() > 1);
    pool.fs.audit().unwrap();
}

#[test]
fn host_cli_topology_and_pending_discovery_preserve_data() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("volume");
    let external = dir.path().join("external");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    let input = dir.path().join("input");
    let output = dir.path().join("output");
    std::fs::write(&input, b"host member topology payload").unwrap();
    let root_arg = root.to_str().unwrap();
    let input_arg = input.to_str().unwrap();
    let output_arg = output.to_str().unwrap();
    let external_arg = external.to_str().unwrap();
    let run = |args: &[&str]| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    run(&["mkfs", root_arg, "--disks", "3", "--k", "2", "--m", "1"]);
    run(&["put", root_arg, input_arg, "/file"]);
    let members = root.join(".argosfs/host");
    // Simulate process loss before an image has an initialized catalog.
    std::fs::File::create(members.join(".pending-empty.img"))
        .unwrap()
        .set_len(96 * 1024 * 1024)
        .unwrap();
    let added = run(&[
        "add-disk",
        root_arg,
        "--path",
        external_arg,
        "--capacity-bytes",
        "8GiB",
        "--rebalance",
    ]);
    let id = std::str::from_utf8(&added).unwrap().trim();
    assert_eq!(id, "disk-0003");
    // Simulate a committed epoch whose discovery-name publication was interrupted.
    let pending = members.join(".pending-committed.img");
    std::fs::rename(members.join(format!("{id}.img")), &pending).unwrap();
    run(&["get", root_arg, "/file", output_arg]);
    assert_eq!(
        std::fs::read(&output).unwrap(),
        std::fs::read(&input).unwrap()
    );
    let probes: serde_json::Value =
        serde_json::from_slice(&run(&["probe-disks", root_arg, id])).unwrap();
    assert!(probes[id]["member_capacity"].as_u64().unwrap() >= 8 * 1024 * 1024 * 1024);
    run(&["remove-disk", root_arg, id]);
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_dir(&external).unwrap().count(),
        1,
        "detached image was destroyed"
    );
    std::fs::remove_file(&output).unwrap();
    run(&["get", root_arg, "/file", output_arg]);
    assert_eq!(
        std::fs::read(&output).unwrap(),
        std::fs::read(&input).unwrap()
    );
    run(&["fsck", root_arg]);
}

#[test]
fn certified_member_health_persists_and_is_reset_by_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "health").unwrap();
    let disk = "disk-0002";
    pool.refresh_member_probe(disk).unwrap();
    pool.set_member_health(disk, |h| {
        h.pending_sectors = 19;
        h.io_errors = 12;
        h.smart_status_failed = true;
    })
    .unwrap();
    pool.mark_member_risk(disk, argosfs::types::DiskStatus::Degraded)
        .unwrap();
    assert!(pool
        .mark_member_risk(disk, argosfs::types::DiskStatus::Offline)
        .is_err());
    pool.fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert!(pool.member_at_risk(disk, 0.65).unwrap());
    let report = pool
        .member_health()
        .unwrap()
        .into_iter()
        .find(|d| d.id == disk)
        .unwrap();
    assert_eq!(report.health.pending_sectors, 19);
    assert_eq!(report.health.io_errors, 12);
    assert!(report.predicted_failure);
    assert_eq!(report.status, argosfs::types::DiskStatus::Degraded);
    drop(pool);
    let replacement = dir.path().join("replacement.img");
    std::fs::File::create(&replacement)
        .unwrap()
        .set_len(std::fs::metadata(&paths[2]).unwrap().len())
        .unwrap();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[..2], true).unwrap();
    let (pool, _) = pool.replace_missing(disk, replacement.clone()).unwrap();
    pool.fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(
        BackendKind::LoopBlock,
        &[paths[0].clone(), paths[1].clone(), replacement],
        false,
    )
    .unwrap();
    let report = pool
        .member_health()
        .unwrap()
        .into_iter()
        .find(|d| d.id == disk)
        .unwrap();
    assert_eq!(report.health.pending_sectors, 0);
    assert_eq!(report.status, argosfs::types::DiskStatus::Online);
    assert!(!pool.member_at_risk(disk, 0.65).unwrap());
}

#[test]
fn atomic_whole_file_replacement_retains_quota_links_and_snapshots() {
    use argosfs::storage::raw::paged_metadata::objects::NamespaceKind;
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "replace-file").unwrap();
    let fs = &mut pool.fs;
    let d = fs
        .create("live", 1, b"quota", NamespaceKind::Directory, 0o755, 0, 0)
        .unwrap();
    fs.set_directory_quota("live", d, Some(100_000)).unwrap();
    let old = vec![7; 70_000];
    let new = vec![8; 5_000];
    let id = fs
        .replace_file("live", d, b"file", 0o644, (0, 0), &old, &pool.layout)
        .unwrap();
    fs.link("live", id, d, b"alias").unwrap();
    fs.fork_view("live", "saved", false).unwrap();
    assert!(matches!(
        fs.replace_file(
            "live",
            d,
            b"file",
            0o644,
            (0, 0),
            &vec![9; 110_000],
            &pool.layout
        ),
        Err(argosfs::ArgosError::QuotaExceeded { .. })
    ));
    assert!(fs
        .replace_file(
            "live",
            d,
            b"rejected",
            0o644,
            (0, 0),
            &vec![9; 40_000],
            &pool.layout
        )
        .is_err());
    assert_eq!(fs.lookup("live", d, b"rejected").unwrap(), None);
    assert_eq!(fs.read_at("live", id, 0, old.len()).unwrap(), old);
    assert_eq!(
        fs.replace_file("live", d, b"file", 0o644, (0, 0), &new, &pool.layout)
            .unwrap(),
        id
    );
    assert_eq!(fs.lookup("live", d, b"alias").unwrap(), Some(id));
    assert_eq!(fs.read_at("live", id, 0, old.len()).unwrap(), new);
    assert_eq!(fs.read_at("saved", id, 0, old.len()).unwrap(), old);
    assert!(fs.file_block("live", id, 65536).unwrap().is_none());
    assert_eq!(
        fs.directory_quota("live", d).unwrap(),
        (Some(100_000), 5000)
    );
    fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.fs.read_at("live", id, 0, old.len()).unwrap(), new);
    assert_eq!(pool.fs.read_at("saved", id, 0, old.len()).unwrap(), old);
    pool.fs.audit().unwrap();
}

#[test]
fn tier_migration_preserves_configured_parity_and_compression_on_missing_member() {
    use argosfs::control::autopilot::{PlacementPolicy, TierPolicy};
    use argosfs::types::{Compression, StorageTier};
    let tmp = tempfile::tempdir().unwrap();
    let paths = images(&tmp, 3);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "tier-parity").unwrap();
    pool.fs
        .set_compression_policy(Compression::None, 0)
        .unwrap();
    pool.layout.compression = Compression::None;
    pool.layout.compression_level = 0;
    let id = pool
        .fs
        .create("live", 1, b"hot", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let data: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
    pool.fs
        .write_at("live", id, 0, &data, &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "before", false).unwrap();
    let policy = TierPolicy {
        policies: PlacementPolicy {
            hot_max_bytes: Some(65536),
            ..Default::default()
        },
        paths: Default::default(),
    };
    assert_eq!(
        pool.fs
            .apply_tier_policy(&policy, &pool.layout)
            .unwrap()
            .migrated,
        1
    );
    let block = pool.fs.file_block("live", id, 0).unwrap().unwrap();
    assert_eq!(block.layout_id, "managed-rs-v1:2:1");
    assert_eq!(block.codec, Compression::None);
    assert_eq!(block.shards.len(), 3);
    assert_eq!(block.storage_class, StorageTier::Hot);
    pool.fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert_eq!(pool.fs.read_at("live", id, 0, data.len()).unwrap(), data);
    assert_eq!(pool.fs.read_at("before", id, 0, data.len()).unwrap(), data);
    pool.fs.audit().unwrap();
}

#[test]
fn member_placement_persists_and_preserves_redundancy_on_writes_and_migration() {
    use argosfs::control::autopilot::{PlacementPolicy, TierPolicy};
    use argosfs::types::{Compression, StorageTier};
    let tmp = tempfile::tempdir().unwrap();
    let paths = images(&tmp, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "placement").unwrap();
    let ids = pool.available.clone();
    let hot = &ids[0];
    let preferred = &ids[1];
    let other = &ids[2];
    pool.set_member_placement(hot, Some(StorageTier::Hot), None)
        .unwrap();
    pool.set_member_placement(preferred, Some(StorageTier::Warm), Some(1e9))
        .unwrap();
    pool.set_member_placement(other, Some(StorageTier::Warm), Some(1e-9))
        .unwrap();
    assert!(pool.set_member_placement(hot, None, Some(0.0)).is_err());
    assert!(pool
        .set_member_placement(hot, None, Some(f64::NAN))
        .is_err());
    pool.fs
        .set_compression_policy(Compression::None, 0)
        .unwrap();
    pool.layout.compression = Compression::None;
    pool.layout.compression_level = 0;
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let mut data = vec![23; 65536];
    pool.fs
        .write_at("live", id, 0, &data, &pool.layout)
        .unwrap();
    let block = pool.fs.file_block("live", id, 0).unwrap().unwrap();
    assert_eq!(block.layout_id, "managed-rs-v1:1:1");
    assert_eq!(
        block
            .shards
            .iter()
            .map(|s| s.disk_id.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        [preferred.as_str(), other.as_str()].into_iter().collect()
    );
    pool.fs.fork_view("live", "before", false).unwrap();
    let policy = TierPolicy {
        policies: PlacementPolicy {
            hot_max_bytes: Some(65536),
            ..Default::default()
        },
        paths: Default::default(),
    };
    assert_eq!(
        pool.fs
            .apply_tier_policy(&policy, &pool.layout)
            .unwrap()
            .migrated,
        1
    );
    assert_eq!(
        pool.fs
            .apply_tier_policy(&policy, &pool.layout)
            .unwrap()
            .migrated,
        0
    );
    let block = pool.fs.file_block("live", id, 0).unwrap().unwrap();
    assert_eq!(block.layout_id, "managed-rs-v1:1:1");
    assert_eq!(block.storage_class, StorageTier::Hot);
    assert_eq!(
        block
            .shards
            .iter()
            .map(|s| s.disk_id.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        [hot.as_str(), preferred.as_str()].into_iter().collect()
    );
    let before = data.clone();
    data[0] = 42;
    pool.fs
        .write_at("live", id, 0, &data[..1], &pool.layout)
        .unwrap();
    let block = pool.fs.file_block("live", id, 0).unwrap().unwrap();
    assert_eq!(block.layout_id, "managed-rs-v1:1:1");
    assert_eq!(block.storage_class, StorageTier::Hot);
    assert_eq!(
        block
            .shards
            .iter()
            .map(|s| s.disk_id.as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        [hot.as_str(), preferred.as_str()].into_iter().collect()
    );
    pool.fs.audit().unwrap();
    let missing_path = pool
        .member_devices()
        .unwrap()
        .into_iter()
        .find(|d| d.device_id == *hot)
        .unwrap()
        .path;
    drop(pool);
    let remaining: Vec<_> = paths
        .iter()
        .filter(|path| **path != missing_path)
        .cloned()
        .collect();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &remaining, true).unwrap();
    let health = pool.member_health().unwrap();
    assert!(health.iter().any(|d| d.id == *preferred && d.weight == 1e9));
    assert_eq!(pool.fs.read_at("live", id, 0, data.len()).unwrap(), data);
    assert_eq!(
        pool.fs.read_at("before", id, 0, before.len()).unwrap(),
        before
    );
    pool.fs.audit().unwrap();
}

#[test]
fn persistent_block_geometry_supports_range_operations_topology_and_snapshots() {
    for block_size in [4096u64, 131072, 1048576] {
        let dir = tempfile::tempdir().unwrap();
        let paths = images(&dir, 4);
        let mut pool = ManagedPool::format_with_block_size(
            BackendKind::LoopBlock,
            &paths[..3],
            2,
            1,
            "block-geometry",
            block_size,
        )
        .unwrap();
        assert_eq!(pool.fs.block_size(), block_size);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        let size = (block_size * 2 + 33) as usize;
        let original: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        for (index, chunk) in original.chunks(1024 * 1024).enumerate() {
            pool.fs
                .write_at(
                    "live",
                    id,
                    (index * 1024 * 1024) as u64,
                    chunk,
                    &pool.layout,
                )
                .unwrap();
        }
        assert_eq!(
            pool.fs
                .file_block("live", id, block_size)
                .unwrap()
                .unwrap()
                .raw_size as u64,
            block_size
        );
        pool.fs.fork_view("live", "saved", false).unwrap();
        let mut expected = original.clone();
        let patch = vec![42; 37];
        let start = block_size as usize - 7;
        pool.fs
            .write_at("live", id, start as u64, &patch, &pool.layout)
            .unwrap();
        expected[start..start + patch.len()].copy_from_slice(&patch);
        pool.fs
            .punch_hole("live", id, block_size - 3, block_size + 11, &pool.layout)
            .unwrap();
        expected[(block_size - 3) as usize..(2 * block_size + 8) as usize].fill(0);
        pool.fs
            .truncate("live", id, block_size + 21, &pool.layout)
            .unwrap();
        expected.truncate((block_size + 21) as usize);
        pool.fs
            .truncate("live", id, block_size * 3, &pool.layout)
            .unwrap();
        expected.resize((block_size * 3) as usize, 0);
        assert_eq!(
            pool.fs.read_at("live", id, 0, expected.len()).unwrap(),
            expected
        );
        pool.fs.audit().unwrap();
        let pool = pool.reconfigure(&paths[3..], &[], 2, 2).unwrap();
        assert_eq!(pool.fs.block_size(), block_size);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.block_size(), block_size);
        assert_eq!(
            pool.fs.read_at("live", id, 0, expected.len()).unwrap(),
            expected
        );
        assert_eq!(
            pool.fs.read_at("saved", id, 0, original.len()).unwrap(),
            original
        );
        pool.fs.audit().unwrap();
    }
}

#[test]
fn invalid_namespace_block_size_is_rejected_before_formatting() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 1);
    for size in [0, 512, 6144, 2 * 1024 * 1024] {
        assert!(ManagedPool::format_with_block_size(
            BackendKind::LoopBlock,
            &paths,
            1,
            0,
            "invalid",
            size
        )
        .is_err());
    }
    assert!(ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "valid").is_ok());
}

#[test]
fn online_member_growth_expands_data_and_metadata_address_space_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "growth").unwrap();
    let uuid = pool.pool_uuid;
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", id, 0, b"original", &pool.layout)
        .unwrap();
    pool.fs.fork_view("live", "saved", false).unwrap();
    pool.fs
        .write_at("live", id, 0, b"modified", &pool.layout)
        .unwrap();
    let old_usage = pool.fs.capacity_usage().unwrap();
    let old_epoch = pool.metadata_epoch();
    assert_eq!(pool.grow_members_mounted().unwrap(), 0);
    assert_eq!(pool.metadata_epoch(), old_epoch);
    // Grow only one member first. The same live, leased handle adopts it.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap()
        .set_len(128 * 1024 * 1024)
        .unwrap();
    assert_eq!(pool.grow_members_mounted().unwrap(), 64 * 1024 * 1024);
    assert_eq!(pool.pool_uuid, uuid);
    let after: Vec<u64> = pool
        .fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .map(|u| u.capacity)
        .collect();
    assert!(after[0] > old_usage[0].capacity);
    assert_eq!(after[1], old_usage[1].capacity);
    assert_eq!(after[2], old_usage[2].capacity);
    assert_eq!(pool.fs.read_at("live", id, 0, 32).unwrap(), b"modified");
    assert_eq!(pool.fs.read_at("saved", id, 0, 32).unwrap(), b"original");
    pool.fs.audit().unwrap();
    pool.reclaim_metadata_mounted().unwrap();
    pool.fs.audit().unwrap();
    drop(pool);
    let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.pool_uuid, uuid);
    let reopened_caps: Vec<u64> = pool
        .fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .map(|u| u.capacity)
        .collect();
    assert_eq!(reopened_caps, after);
    // A second resize grows all three members, including an already
    // enlarged member.
    for path in &paths {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(160 * 1024 * 1024)
            .unwrap();
    }
    assert_eq!(pool.grow_members_mounted().unwrap(), 224 * 1024 * 1024);
    let bigger: Vec<u64> = pool
        .fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .map(|u| u.capacity)
        .collect();
    assert!(bigger.iter().zip(after).all(|(a, b)| *a > b));
    pool.fs.audit().unwrap();
    pool.fs
        .write_at("live", id, 1024 * 1024, b"sparse", &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    drop(pool);
    // The original physical tail mirror is no longer at the end of the
    // device. Damage the primary header, not the fixed bootstrap mirror.
    use std::os::unix::fs::FileExt;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap()
        .write_all_at(
            &[0xff; 4096],
            argosfs::raw_format::PRIMARY_SUPERBLOCK_OFFSET,
        )
        .unwrap();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    let final_caps: Vec<u64> = pool
        .fs
        .capacity_usage()
        .unwrap()
        .into_iter()
        .map(|u| u.capacity)
        .collect();
    assert_eq!(final_caps, bigger);
    assert_eq!(
        pool.fs.read_at("live", id, 1024 * 1024, 16).unwrap(),
        b"sparse"
    );
    assert_eq!(pool.fs.read_at("saved", id, 0, 32).unwrap(), b"original");
    pool.fs.audit().unwrap();
}

#[test]
fn actual_wide_object_encoding_survives_one_missing_member() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 33);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 32, 1, "wide").unwrap();
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    let data: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
    pool.fs
        .write_at("live", id, 0, &data, &pool.layout)
        .unwrap();
    assert_eq!(
        pool.fs
            .file_block("live", id, 0)
            .unwrap()
            .unwrap()
            .shards
            .len(),
        33
    );
    pool.fs.audit().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert_eq!(pool.fs.read_at("live", id, 0, data.len()).unwrap(), data);
    pool.fs.audit().unwrap();
}

#[test]
fn large_member_growth_preserves_existing_allocations_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 3);
    let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "growth").unwrap();
    let id = pool
        .fs
        .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
        .unwrap();
    pool.fs
        .write_at("live", id, 0, b"original", &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    let mib = 1024 * 1024;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&paths[0])
        .unwrap()
        .set_len(2048 * mib)
        .unwrap();
    assert_eq!(pool.grow_members_mounted().unwrap(), (2048 - 64) * mib);
    pool.fs
        .write_at("live", id, 65536, b"new", &pool.layout)
        .unwrap();
    pool.fs.sync().unwrap();
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(pool.fs.read_at("live", id, 0, 8).unwrap(), b"original");
    assert_eq!(pool.fs.read_at("live", id, 65536, 3).unwrap(), b"new");
    pool.fs.audit().unwrap();
}
