//! Reproducible 4+4 pool, eight active members and one blank replacement.
//! Run: cargo test --test repair_benchmark -- --ignored --nocapture --test-threads=1
use argosfs::storage::raw::managed_pool::ManagedPool;
use argosfs::{BackendKind, Compression, Volume};
use std::time::Instant;

fn payload(i: usize) -> Vec<u8> {
    (0..65536usize)
        .map(|j| ((j.wrapping_mul(17) + i.wrapping_mul(23)) % 251) as u8)
        .collect()
}

#[test]
#[ignore = "explicit benchmark; 151 files and physical replacement"]
fn nine_member_4_plus_4_rebuild_151_files() {
    let root = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..9)
        .map(|i| {
            let p = root.path().join(format!("disk-{i}.img"));
            std::fs::File::create(&p)
                .unwrap()
                .set_len(256 * 1024 * 1024)
                .unwrap();
            p
        })
        .collect();
    let fs = Volume::format(
        BackendKind::LoopBlock,
        &paths[..8],
        4,
        4,
        "repair-benchmark",
    )
    .unwrap();
    fs.set_compression(Compression::None, 0).unwrap();
    let files: usize = std::env::var("ARGOSFS_REPAIR_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(151);
    assert!(files > 0);
    let mut before = Vec::new();
    for i in 0..files {
        let name = format!("/f-{i:03}");
        fs.write_file(&name, &payload(i), 0o600).unwrap();
        let id = fs.resolve_path(&name, false).unwrap();
        let object = fs.file_object(id, 0).unwrap().unwrap();
        before.push((id, object));
    }
    let failed_disk = before[0].1.placement.encoding.shards[0].disk_id.clone();
    let failed_path = fs
        .inspect(|p| {
            Ok(p.member_devices()?
                .into_iter()
                .find(|d| d.device_id == failed_disk)
                .unwrap()
                .path)
        })
        .unwrap();
    fs.sync().unwrap();
    drop(fs);
    let mut active: Vec<_> = paths[..8]
        .iter()
        .filter(|p| **p != failed_path)
        .cloned()
        .collect();
    let pool = ManagedPool::open(BackendKind::LoopBlock, &active, true).unwrap();
    let started = Instant::now();
    let (pool, report) = pool
        .replace_missing(&failed_disk, paths[8].clone())
        .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(report.objects, files as u64);
    let expected_bytes: u64 = before
        .iter()
        .map(|(_, object)| {
            object
                .placement
                .encoding
                .shards
                .iter()
                .find(|s| s.disk_id == failed_disk)
                .unwrap()
                .size as u64
        })
        .sum();
    assert_eq!(report.bytes, expected_bytes);
    assert!(report.bytes > 0);
    pool.fs.audit().unwrap();
    drop(pool);
    active.push(paths[8].clone());
    let fs = Volume::open(BackendKind::LoopBlock, &active, false).unwrap();
    for (i, (id, object)) in before.iter().enumerate() {
        assert_eq!(fs.read_inode(*id).unwrap(), payload(i));
        assert_eq!(
            &fs.file_object(*id, 0).unwrap().unwrap(),
            object,
            "replacement changed authenticated logical placement"
        );
    }
    fs.inspect(|p| p.fs.audit()).unwrap();
    println!("BENCH_RESULT {{\"files\":{files},\"file_size\":65536,\"layout\":\"4+4\",\"members\":9,\"failed_disk\":\"{failed_disk}\",\"elapsed_ms\":{:.3},\"rebuilt_objects\":{},\"physical_payload_bytes_written\":{}}}",elapsed.as_secs_f64()*1000.0,report.objects,report.bytes);
}
