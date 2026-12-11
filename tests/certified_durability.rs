//! Certified equivalents of the retired journal replay/commit-base regressions.
//! Physical crash boundaries and replica corruption are separately exercised
//! by the managed-object tests, atest and the mounted SIGKILL qualification.
use argosfs::{BackendKind, Compression, Volume};
use std::path::PathBuf;
use tempfile::TempDir;

fn fixture(count: usize, k: u32, m: u32) -> (TempDir, Vec<PathBuf>, Volume) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = (0..count)
        .map(|i| {
            let path = tmp.path().join(format!("{i}.img"));
            std::fs::File::create(&path)
                .unwrap()
                .set_len(128 * 1024 * 1024)
                .unwrap();
            path
        })
        .collect::<Vec<_>>();
    let fs = Volume::format(BackendKind::LoopBlock, &paths, k, m, "durability").unwrap();
    (tmp, paths, fs)
}

#[test]
fn reads_and_sync_preserve_certified_identity_until_mutation() {
    let (_tmp, paths, fs) = fixture(3, 2, 1);
    let seed = vec![0x5a; 2048];
    fs.write_file("/seed", &seed, 0o644).unwrap();
    let prior = fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap();
    for _ in 0..16 {
        assert_eq!(fs.read_file("/seed", true).unwrap(), seed);
        fs.readdir(1).unwrap();
        fs.sync().unwrap();
        assert_eq!(
            fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap(),
            prior
        );
    }
    fs.write_file("/after-read", b"must survive reopen", 0o644)
        .unwrap();
    let after = fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap();
    assert_eq!(after.0, prior.0 + 1);
    assert_ne!(after.1, prior.1);
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(
        fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap(),
        after
    );
    assert_eq!(
        fs.read_file("/after-read", true).unwrap(),
        b"must survive reopen"
    );
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn reencoding_preserves_data_and_published_placement_after_reopen() {
    let (_tmp, paths, fs) = fixture(3, 2, 1);
    let data = vec![0x5a; 65536];
    fs.set_compression(Compression::None, 0).unwrap();
    fs.write_file("/seed", &data, 0o644).unwrap();
    let ino = fs.resolve_path("/seed", true).unwrap();
    let old = fs.file_object(ino, 0).unwrap().unwrap();
    fs.set_compression(Compression::Zstd, 3).unwrap();
    fs.transact(|p| {
        p.ensure_metadata_headroom(512)?;
        p.fs.reencode_object(old.id, &p.layout)
    })
    .unwrap();
    let new = fs.file_object(ino, 0).unwrap().unwrap();
    assert_eq!(old.id, new.id);
    assert_ne!(old.placement, new.placement);
    assert_eq!(new.placement.encoding.codec, Compression::Zstd);
    fs.sync().unwrap();
    let identity = fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap();
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(fs.read_inode(ino).unwrap(), data);
    assert_eq!(fs.file_object(ino, 0).unwrap().unwrap(), new);
    assert_eq!(
        fs.inspect(|p| Ok((p.fs.txid(), p.fs.root_hash()))).unwrap(),
        identity
    );
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn exclusive_pool_lease_prevents_concurrent_publishers() {
    let (_tmp, paths, fs) = fixture(3, 2, 1);
    fs.write_file("/durable", b"durable", 0o644).unwrap();
    let txid = fs.txid();
    assert!(Volume::open(BackendKind::LoopBlock, &paths, false).is_err());
    assert!(Volume::open_readonly(BackendKind::LoopBlock, &paths, false).is_err());
    assert_eq!(fs.txid(), txid);
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(fs.txid(), txid);
    assert_eq!(fs.read_file("/durable", false).unwrap(), b"durable");
}
