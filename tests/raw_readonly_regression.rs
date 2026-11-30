//! Read-only certified handles must not publish mutations or expose a mutable
//! pool, even when a caller clones the handle. Recovery on open is distinct.
use argosfs::types::{DiskStatus, ShardLocation};
use argosfs::{ArgosError, BackendKind, Compression, Volume};
use std::{os::unix::fs::FileExt, path::PathBuf};
use tempfile::TempDir;

fn images(tmp: &TempDir, count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|i| {
            let p = tmp.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(128 * 1024 * 1024)
                .unwrap();
            p
        })
        .collect()
}
#[test]
fn readonly_certified_handles_reject_all_mutations_and_sync() {
    let tmp = TempDir::new().unwrap();
    let paths = images(&tmp, 3);
    let fs = Volume::format(BackendKind::LoopBlock, &paths, 2, 1, "readonly").unwrap();
    fs.write_file("/existing", b"existing data", 0o644).unwrap();
    let ino = fs.resolve_path("/existing", false).unwrap();
    fs.sync().unwrap();
    let tx = fs.txid();
    let before = fs
        .inspect(|p| Ok(serde_json::to_value(p.fs.capacity_usage()?)?))
        .unwrap();
    drop(fs);
    let fs = Volume::open_readonly(BackendKind::LoopBlock, &paths, false).unwrap();
    let clone = fs.clone();
    assert!(clone.is_readonly());
    for err in [
        fs.mkdir("/should-not-exist", 0o755).unwrap_err(),
        fs.write_file("/existing", b"changed", 0o644).unwrap_err(),
        clone.truncate_inode(ino, 0).unwrap_err(),
        fs.set_compression(Compression::None, 0).unwrap_err(),
        fs.setxattr_inode(ino, "user.test", b"x").unwrap_err(),
        fs.transact(|p| p.mark_member_risk("disk-0000", DiskStatus::Degraded))
            .unwrap_err(),
        fs.transact(|p| p.fs.set_attributes("live", ino, Some(0o600), None, None))
            .unwrap_err(),
        fs.sync().unwrap_err(),
        clone.into_pool().err().unwrap(),
    ] {
        assert!(matches!(err, ArgosError::ReadonlyRequired(_)), "{err}");
    }
    assert_eq!(fs.txid(), tx);
    assert_eq!(
        fs.inspect(|p| Ok(serde_json::to_value(p.fs.capacity_usage()?)?))
            .unwrap(),
        before
    );
    assert_eq!(fs.attr_inode(ino).unwrap().mode & 0o777, 0o644);
    assert!(fs.resolve_path("/should-not-exist", false).is_err());
    assert_eq!(fs.read_inode(ino).unwrap(), b"existing data");
    drop(fs);
    let fs = Volume::open(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(fs.txid(), tx);
    assert_eq!(fs.read_inode(ino).unwrap(), b"existing data");
    assert_eq!(fs.attr_inode(ino).unwrap().mode & 0o777, 0o644);
    fs.inspect(|p| p.fs.audit()).unwrap();
}

#[test]
fn readonly_reconstructs_damaged_payload_without_repairing_shard() {
    let tmp = TempDir::new().unwrap();
    let paths = images(&tmp, 3);
    let fs = Volume::format(BackendKind::LoopBlock, &paths, 2, 1, "readonly-damage").unwrap();
    fs.set_compression(Compression::None, 0).unwrap();
    let payload: Vec<_> = (0..65536).map(|i| (i % 251) as u8).collect();
    fs.write_file("/payload", &payload, 0o644).unwrap();
    let ino = fs.resolve_path("/payload", false).unwrap();
    let block = fs.file_block(ino, 0).unwrap().unwrap();
    let shard = &block.shards[0];
    let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
        panic!("nonphysical shard")
    };
    let path = fs
        .inspect(|p| {
            Ok(p.member_devices()?
                .into_iter()
                .find(|d| d.device_id == extent.disk_id)
                .unwrap()
                .path)
        })
        .unwrap();
    let tx = fs.txid();
    drop(fs);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, extent.offset).unwrap();
    byte[0] ^= 0xff;
    file.write_all_at(&byte, extent.offset).unwrap();
    file.sync_all().unwrap();
    let fs = Volume::open_readonly(BackendKind::LoopBlock, &paths, false).unwrap();
    assert_eq!(fs.read_inode(ino).unwrap(), payload);
    assert_eq!(fs.txid(), tx);
    let mut after = [0];
    file.read_exact_at(&mut after, extent.offset).unwrap();
    assert_eq!(
        after, byte,
        "read-only recovery unexpectedly repaired the payload"
    );
}
