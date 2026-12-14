use argosfs::{
    storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind},
    types::BackendKind,
};
use std::path::PathBuf;

const IMAGE_SIZE: u64 = 64 * 1024 * 1024;

fn images(dir: &tempfile::TempDir, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|i| {
            let path = dir.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(IMAGE_SIZE)
                .unwrap();
            path
        })
        .collect()
}

fn payload(i: usize, len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ i as u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xff) as u8
        })
        .collect()
}

fn select_images(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.to_str().unwrap())
        .collect::<Vec<_>>()
        .join(",")
}

fn write_files(pool: &mut ManagedPool, count: usize) -> Vec<(u64, Vec<u8>)> {
    let mut expected = Vec::new();
    for i in 0..count {
        let data = payload(i, 65_536);
        let id = pool
            .fs
            .create(
                "live",
                1,
                format!("file-{i:03}").as_bytes(),
                NamespaceKind::File,
                0o600,
                0,
                0,
            )
            .unwrap();
        pool.fs
            .write_at("live", id, 0, &data, &pool.layout)
            .unwrap();
        expected.push((id, data));
    }
    pool.fs.sync().unwrap();
    pool.fs.audit().unwrap();
    expected
}

fn assert_reads(pool: &ManagedPool, expected: &[(u64, Vec<u8>)]) {
    for (id, data) in expected {
        assert_eq!(pool.fs.read_at("live", *id, 0, data.len()).unwrap(), *data);
    }
}

#[test]
fn five_plus_five_one_member_replacement_rebuilds_many_objects() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 11);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..10], 5, 5, "one-member").unwrap();
    let expected = write_files(&mut pool, 200);
    drop(pool);

    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..10], true).unwrap();
    assert_eq!(pool.available.len(), 9);
    assert_reads(&pool, &expected);
    let (pool, report) = pool
        .replace_missing("disk-0000", paths[10].clone())
        .unwrap();
    assert!(
        report.objects >= expected.len() as u64,
        "expected at least {} rebuilt objects: {report:?}",
        expected.len()
    );
    assert!(report.bytes > 0, "no bytes rebuilt: {report:?}");
    assert_eq!(pool.metadata_epoch(), 1);
    assert_eq!(pool.available.len(), 10);
    assert_reads(&pool, &expected);
    pool.fs.audit().unwrap();
    drop(pool);

    let active = paths[1..10]
        .iter()
        .cloned()
        .chain(std::iter::once(paths[10].clone()))
        .collect::<Vec<_>>();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
    assert_reads(&pool, &expected);
    pool.fs.audit().unwrap();
}

#[test]
fn managed_replace_missing_cli_rebuilds_degraded_five_plus_five_pool() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 11);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..10], 5, 5, "cli-replace").unwrap();
    let expected = write_files(&mut pool, 20);
    drop(pool);

    let active = paths[1..10]
        .iter()
        .cloned()
        .chain(std::iter::once(paths[10].clone()))
        .collect::<Vec<_>>();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "managed",
            "replace-missing",
            "--images",
            &select_images(&paths[1..10]),
            "--degraded",
            "--offline-confirmed",
            "--disk",
            "disk-0000",
            "--replacement",
            paths[10].to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["rebuild"]["objects"].as_u64().unwrap() >= expected.len() as u64,
        "{report}"
    );
    assert_eq!(report["epoch"].as_u64().unwrap(), 1);

    let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
    assert_eq!(pool.metadata_epoch(), 1);
    assert_eq!(pool.available.len(), 10);
    assert_reads(&pool, &expected);
    pool.fs.audit().unwrap();
}

#[test]
fn managed_replace_missing_cli_rebuilds_degraded_parity_slot() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 11);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths[..10], 5, 5, "cli-parity").unwrap();
    let expected = write_files(&mut pool, 20);
    drop(pool);

    // In a 5+5 layout slots 0..4 are data shards and 5..9 are parity, so
    // disk-0005 holds parity only.  A parity-slot replacement must rebuild that
    // one shard per stripe without evacuating or re-striping any other member.
    let survivors = paths[..5]
        .iter()
        .cloned()
        .chain(paths[6..10].iter().cloned())
        .collect::<Vec<_>>();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &survivors, true).unwrap();
    assert_eq!(pool.available.len(), 9);
    assert_reads(&pool, &expected);
    drop(pool);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args([
            "managed",
            "replace-missing",
            "--images",
            &select_images(&survivors),
            "--degraded",
            "--offline-confirmed",
            "--disk",
            "disk-0005",
            "--replacement",
            paths[10].to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["rebuild"]["objects"].as_u64().unwrap() >= expected.len() as u64,
        "{report}"
    );
    assert_eq!(report["epoch"].as_u64().unwrap(), 1);

    let active = survivors
        .iter()
        .cloned()
        .chain(std::iter::once(paths[10].clone()))
        .collect::<Vec<_>>();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
    assert_eq!(pool.metadata_epoch(), 1);
    assert_eq!(pool.available.len(), 10);
    assert_reads(&pool, &expected);
    pool.fs.audit().unwrap();
}

#[test]
fn degraded_scrub_fails_before_scanning_and_names_replace_missing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = images(&dir, 10);
    let mut pool =
        ManagedPool::format(BackendKind::LoopBlock, &paths, 5, 5, "scrub-degraded").unwrap();
    let expected = write_files(&mut pool, 20);
    drop(pool);

    for command in ["scrub", "fsck"] {
        let mut args = vec![command, "--images"];
        let selected = select_images(&paths[1..]);
        args.push(&selected);
        if command == "fsck" {
            args.push("--repair");
        }
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command} unexpectedly succeeded");
        assert!(stderr.contains("managed replace-missing"), "{stderr}");
        assert!(stderr.contains("only 9 of 10 members"), "{stderr}");
        assert!(stderr.contains("missing: disk-0000"), "{stderr}");
        assert!(output.stdout.is_empty(), "{command} emitted a report");
    }

    // Neither rejected command may create a persistent sweep or damage data.
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
    assert!(pool.fs.scrub_progress().unwrap().is_none());
    assert_reads(&pool, &expected);
    drop(pool);

    // Metadata-only fsck remains available with a surviving quorum.
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args(["fsck", "--images", &select_images(&paths[1..])])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["metadata_audit"].is_object(), "{report}");
    assert!(report["scrub"].is_null(), "{report}");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_argosfs"))
        .args(["scrub", "--images", &select_images(&paths), "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "full-member scrub should still run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["complete"].as_bool(), Some(true), "{report}");
    assert_eq!(report["damaged"].as_u64(), Some(0), "{report}");
    assert!(
        report["scanned"].as_u64().unwrap() >= expected.len() as u64,
        "{report}"
    );
}
