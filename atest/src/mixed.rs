//! Concurrent foreground transactions and storage-management operations.
//! Each round has a finite legal-state oracle, even when the order of
//! conflicting writes is nondeterministic.
use crate::certified::{self, verify_clean};
use crate::fault::{FaultBackend, FaultConfig, FaultStats};
use crate::geometry::{Geometry, GeometryMode};
use anyhow::{ensure, Context, Result};
use argosfs::storage::backend::StorageBackend;
use argosfs::{ArgosError, BackendKind, Compression, StorageTier, Volume, VolumeConfig};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn bytes(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn config(k: usize, m: usize) -> VolumeConfig {
    VolumeConfig {
        k,
        m,
        chunk_size: 32768,
        compression: Compression::Lz4,
        l2_cache_bytes: 2 * 1024 * 1024,
        ..VolumeConfig::default()
    }
}

fn absent(fs: &Volume, path: &str) -> Result<()> {
    ensure!(
        matches!(fs.resolve_path(path, false), Err(ArgosError::NotFound(_))),
        "unexpected path {path}"
    );
    Ok(())
}

fn apply(data: &mut Vec<u8>, offset: usize, payload: &[u8]) {
    data.resize(data.len().max(offset + payload.len()), 0);
    data[offset..offset + payload.len()].copy_from_slice(payload);
}

fn legal_states(
    initial: &[u8],
    a: &[u8],
    b: &[u8],
    truncate: usize,
    prefixes: bool,
) -> Vec<Vec<u8>> {
    let mut states = Vec::new();
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut result = initial.to_vec();
        if prefixes {
            states.push(result.clone());
        }
        for op in order {
            match op {
                0 => apply(&mut result, 15000, a),
                1 => apply(&mut result, 31000, b),
                _ => result.resize(truncate, 0),
            }
            if prefixes {
                states.push(result.clone());
            }
        }
        if !prefixes {
            states.push(result);
        }
    }
    states
}

fn autopilot(fs: &Volume) -> Result<()> {
    let mut policy = argosfs::AutopilotPolicy {
        mode: argosfs::autopilot::AutopilotMode::Balanced,
        ..Default::default()
    };
    policy.scrub.interval_seconds = Some(1);
    let report = fs.transact(|p| {
        argosfs::control::certified_autopilot::run(p, &policy, false)
            .map_err(|e| ArgosError::Message(e.to_string()))
    })?;
    ensure!(
        report["planner"]["pause_reason"].is_null(),
        "autopilot paused: {report}"
    );
    ensure!(
        report["decisions"][0]["executed"] == true,
        "autopilot did not execute"
    );
    Ok(())
}

fn during_outage<T>(
    victim: Option<&str>,
    done: &AtomicBool,
    operation: impl Fn() -> argosfs::Result<T>,
) -> Result<T> {
    match operation() {
        Err(ArgosError::DeviceFailed { disk_id, .. }) if victim == Some(disk_id.as_str()) => {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done.load(Ordering::Acquire) {
                ensure!(Instant::now() < deadline, "member outage did not finish");
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(operation()?)
        }
        other => Ok(other?),
    }
}

// All six foreground threads are released together with the maintenance
// thread. The shared inode stays alive through an anchor hard link; unlink
// is therefore independent of the three competing content mutations.
fn race(
    fs: &Volume,
    seed: u64,
    phase: usize,
    sentinel: &[u8],
    victim: Option<&str>,
    maintenance: impl FnOnce() -> Result<()>,
) -> Result<Vec<u8>> {
    let initial = bytes(seed ^ phase as u64, 49152);
    let a = bytes(seed ^ 0xdead ^ phase as u64, 23000);
    let b = bytes(seed ^ 0xbeef ^ phase as u64, 13000);
    let truncate = 21000 + (seed as usize % 2000);
    fs.write_file("/shared", &initial, 0o644)?;
    let ino = fs.resolve_path("/shared", false)?;
    fs.link_at(
        ino,
        fs.resolve_path("/", true)?,
        OsStr::new("shared-anchor"),
    )?;
    let allowed = legal_states(&initial, &a, &b, truncate, false);
    let intermediate = legal_states(&initial, &a, &b, truncate, true);
    let barrier = Barrier::new(7);
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| -> Result<()> {
        let write_a = scope.spawn(|| -> Result<()> {
            barrier.wait();
            ensure!(
                during_outage(victim, &done, || fs.write_inode_range(ino, 15000, &a))? == a.len(),
                "short shared write A"
            );
            Ok(())
        });
        let write_b = scope.spawn(|| -> Result<()> {
            barrier.wait();
            ensure!(
                during_outage(victim, &done, || fs.write_inode_range(ino, 31000, &b))? == b.len(),
                "short shared write B"
            );
            Ok(())
        });
        let truncator = scope.spawn(|| -> Result<()> {
            barrier.wait();
            during_outage(victim, &done, || fs.truncate_inode(ino, truncate as u64))?;
            Ok(())
        });
        let unlinker = scope.spawn(|| -> Result<()> {
            barrier.wait();
            during_outage(victim, &done, || fs.unlink_path("/shared"))?;
            Ok(())
        });
        let reader = scope.spawn(|| -> Result<()> {
            barrier.wait();
            for _ in 0..8 {
                let actual = during_outage(victim, &done, || fs.read_inode(ino))?;
                ensure!(
                    intermediate.contains(&actual),
                    "concurrent read saw a torn shared inode"
                );
            }
            Ok(())
        });
        let foreground = scope.spawn(|| -> Result<()> {
            barrier.wait();
            for i in 0..12 {
                let path = format!("/foreground-{i}");
                let expected = bytes(seed ^ (phase as u64 * 97 + i), 16384 + i as usize * 1024);
                during_outage(victim, &done, || fs.write_file(&path, &expected, 0o644))?;
                ensure!(
                    during_outage(victim, &done, || fs.read_file(&path, false))? == expected,
                    "foreground content mismatch"
                );
                ensure!(
                    during_outage(victim, &done, || fs.read_file("/sentinel", false))? == sentinel,
                    "maintenance corrupted stable file"
                );
                during_outage(victim, &done, || fs.unlink_path(&path))?;
            }
            Ok(())
        });
        barrier.wait();
        let maintenance_result = maintenance();
        done.store(true, Ordering::Release);
        for h in [write_a, write_b, truncator, unlinker, foreground, reader] {
            h.join()
                .map_err(|_| anyhow::anyhow!("foreground thread panicked"))??;
        }
        maintenance_result
    })?;
    absent(fs, "/shared")?;
    ensure!(
        fs.resolve_path("/shared-anchor", false)? == ino,
        "shared inode identity changed"
    );
    let actual = fs.read_file("/shared-anchor", false)?;
    ensure!(
        allowed.contains(&actual),
        "shared write/truncate result is not any legal serial order"
    );
    ensure!(
        fs.read_file("/sentinel", false)? == sentinel,
        "sentinel changed"
    );
    fs.sync()?;
    Ok(actual)
}

fn quota(fs: &Volume, seed: u64) -> Result<()> {
    fs.mkdir("/quota", 0o755)?;
    fs.set_directory_quota("/quota", 65536)?;
    let first = bytes(seed, 32768);
    fs.write_file("/quota/a", &first, 0o644)?;
    let ino = fs.resolve_path("/quota/a", true)?;
    fs.link_at(ino, fs.resolve_path("/quota", true)?, OsStr::new("alias"))?;
    ensure!(
        fs.directory_quota("/quota")? == (Some(65536), 32768),
        "hard link charged twice"
    );
    ensure!(
        matches!(
            fs.truncate_path("/quota/a", 65537),
            Err(ArgosError::QuotaExceeded { .. })
        ),
        "quota bypass"
    );
    ensure!(
        fs.read_file("/quota/alias", false)? == first,
        "failed quota write changed data"
    );
    fs.unlink_path("/quota/alias")?;
    fs.truncate_path("/quota/a", 65536)?;
    ensure!(
        fs.directory_quota("/quota")? == (Some(65536), 65536),
        "quota usage mismatch"
    );
    fs.sync()?;
    Ok(())
}

fn reopen_check(fs: Volume, images: &[PathBuf], sentinel: &[u8], shared: &[u8]) -> Result<Volume> {
    fs.sync()?;
    let txid = fs.txid();
    drop(fs);
    let recovered = certified::open(images)?;
    ensure!(recovered.txid() >= txid, "durable transaction regressed");
    let root = recovered.resolve_path("/", true)?;
    let expected = ["evolving", "quota", "sentinel", "shared-anchor"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    ensure!(
        certified::names(&recovered, root)? == expected,
        "unexpected recovered namespace"
    );
    ensure!(
        recovered.read_file("/sentinel", true)? == sentinel,
        "sentinel lost on reopen"
    );
    ensure!(
        recovered.read_file("/shared-anchor", true)? == shared,
        "shared state lost on reopen"
    );
    absent(&recovered, "/shared")?;
    recovered.unlink_path("/shared-anchor")?;
    Ok(recovered)
}

/// A failure set must leave at least k shards in every reachable layout,
/// including historical data and metadata. Greedily extend a seed-rotated
/// set up to the current write layout's parity budget.
fn recoverable_outage(
    candidates: &[String],
    parity: usize,
    layouts: &BTreeSet<(usize, Vec<String>)>,
) -> Result<Vec<String>> {
    let active: BTreeSet<_> = candidates.iter().collect();
    ensure!(
        active.len() == candidates.len(),
        "duplicate outage candidates"
    );
    for (k, members) in layouts {
        ensure!(
            members.iter().filter(|id| active.contains(id)).count() >= *k,
            "layout already below its reconstruction threshold: {k}, {members:?}"
        );
    }
    let mut failed = Vec::new();
    for candidate in candidates {
        if failed.len() == parity {
            break;
        }
        if layouts.iter().all(|(k, members)| {
            members
                .iter()
                .filter(|id| active.contains(id) && *id != candidate && !failed.contains(*id))
                .count()
                >= *k
        }) {
            failed.push(candidate.clone());
        }
    }
    ensure!(
        !failed.is_empty(),
        "no recoverable member outage in retained layouts"
    );
    Ok(failed)
}

fn outage_layouts(fs: &Volume) -> Result<BTreeSet<(usize, Vec<String>)>> {
    fs.inspect(|p| {
        let mut layouts = BTreeSet::new();
        for (k, _, mut members) in p.fs.live_metadata_block_layouts()? {
            members.sort_unstable();
            layouts.insert((usize::from(k), members));
        }
        let mut cursor = None;
        loop {
            let (objects, more) = p.fs.objects_page(cursor, 128)?;
            if more && objects.is_empty() {
                return Err(ArgosError::CorruptedMetadata(
                    "outage placement enumeration made no progress".into(),
                ));
            }
            for object in objects {
                cursor = Some(object.id);
                let encoding = object.placement.encoding;
                let (k, m) = encoding
                    .layout_id
                    .strip_prefix("managed-rs-v1:")
                    .and_then(|s| s.split_once(':'))
                    .and_then(|(k, m)| Some((k.parse::<usize>().ok()?, m.parse::<usize>().ok()?)))
                    .filter(|(k, m)| *k > 0 && k.checked_add(*m) == Some(encoding.shards.len()))
                    .ok_or_else(|| {
                        ArgosError::CorruptedMetadata("invalid outage stripe layout".into())
                    })?;
                let mut members: Vec<_> = encoding.shards.into_iter().map(|s| s.disk_id).collect();
                members.sort_unstable();
                if members.windows(2).any(|pair| pair[0] == pair[1]) || members.len() != k + m {
                    return Err(ArgosError::CorruptedMetadata(
                        "duplicate outage stripe member".into(),
                    ));
                }
                layouts.insert((k, members));
            }
            if !more {
                break;
            }
        }
        Ok(layouts)
    })
    .map_err(Into::into)
}

fn mixed_pool(
    dir: &Path,
    seed: u64,
    rounds: usize,
    geometry: &Geometry,
    heterogeneous: bool,
) -> Result<()> {
    fs::create_dir(dir)?;
    let mut images: Vec<_> = (0..geometry.image_sizes.len())
        .map(|i| dir.join(format!("disk{i}.img")))
        .collect();
    let cfg = config(geometry.k, geometry.m);
    let runtime = certified::Runtime::from_config(&cfg);
    let mut fs = certified::create_sized(&images, cfg, &geometry.image_sizes, "atest-mixed")?;
    runtime.apply(&fs, dir)?;
    let sentinel = bytes(seed, 96 * 1024);
    fs.write_file("/sentinel", &sentinel, 0o644)?;
    quota(&fs, seed)?;
    let verify_base = |pool: &Volume| -> Result<()> {
        ensure!(
            pool.read_file("/sentinel", true)? == sentinel,
            "sentinel changed"
        );
        let mut expected_quota = bytes(seed, 32768);
        expected_quota.resize(65536, 0);
        ensure!(
            pool.read_file("/quota/a", true)? == expected_quota,
            "quota content changed"
        );
        ensure!(
            pool.directory_quota("/quota")? == (Some(65536), 65536),
            "quota lost"
        );
        Ok(())
    };
    let generation_bytes = |round: usize| {
        bytes(
            seed ^ (round as u64).wrapping_mul(0x9e3779b97f4a7c15),
            49000 + round * 137,
        )
    };
    let verify_history = |pool: &Volume, round: usize| -> Result<()> {
        ensure!(
            pool.read_file("/evolving", true)? == generation_bytes(round),
            "live generation {round} changed"
        );
        for generation in round.saturating_sub(2)..=round {
            let expected = generation_bytes(generation);
            let name = format!("mixed-history-{generation}");
            let data = pool.inspect(|p| {
                let ino = p.fs.resolve_path(&name, b"/evolving", true)?;
                p.fs.read_at(&name, ino, 0, expected.len() + 1)
            })?;
            ensure!(
                data == expected,
                "retained generation {generation} changed in round {round}"
            );
        }
        if round >= 3 {
            let name = format!("mixed-history-{}", round - 3);
            ensure!(
                matches!(
                    pool.inspect(|p| p.fs.view_writable(&name)),
                    Err(ArgosError::NotFound(_))
                ),
                "deleted snapshot {name} reappeared"
            );
        }
        Ok(())
    };
    for round in 0..rounds {
        fs.write_file("/evolving", &generation_bytes(round), 0o600)?;
        fs.transact(|p| {
            p.fs.fork_view("live", &format!("mixed-history-{round}"), false)?;
            if round >= 3 {
                p.fs.delete_view(&format!("mixed-history-{}", round - 3))?;
            }
            Ok(())
        })?;
        fs.sync()?;
        let verify = |pool: &Volume| -> Result<()> {
            verify_base(pool)?;
            verify_history(pool, round)
        };
        let devices = fs.inspect(|p| p.member_devices())?;
        let mut candidates: Vec<_> = devices.iter().map(|d| d.device_id.clone()).collect();
        let start = (seed.wrapping_add(round as u64) % candidates.len() as u64) as usize;
        candidates.rotate_left(start);
        fs.sync()?;
        drop(fs);
        let backend = Arc::new(FaultBackend::new(
            FaultConfig::default(),
            Arc::new(FaultStats::default()),
            Some(File::create(dir.join(format!("outage-{round}.jsonl")))?),
        ));
        let wrapper = backend.clone();
        fs = certified::open_with_backend(&images, move |inner| {
            wrapper.set_inner(inner);
            wrapper.clone() as Arc<dyn StorageBackend>
        })?;
        runtime.apply(&fs, dir)?;
        let parity = fs.inspect(|p| Ok(p.layout.parity_shards))?;
        let layouts = outage_layouts(&fs)?;
        let failed = recoverable_outage(&candidates, parity, &layouts)?;
        let victim = &failed[0];
        eprintln!("atest mixed round {round}: outage members {failed:?} (current parity {parity}, {} retained layouts)", layouts.len());
        let before = backend.failed_member_ios();
        for id in &failed {
            backend.fail_member(id.clone());
        }
        let report = certified::scrub(&fs, false);
        for id in failed.iter().rev() {
            backend.restore_one_member(id);
            let report = certified::scrub(&fs, false)?;
            ensure!(
                report.unrecoverable_files == 0 && report.errors.is_empty(),
                "returning members lost data"
            );
        }
        let report = report?;
        ensure!(
            report.unrecoverable_files == 0
                && report.errors.is_empty()
                && report.damaged > 0
                && backend.failed_member_ios() > before,
            "parity-budget outage did not exercise recoverable damage"
        );
        verify(&fs)?;
        // A real single-member outage is observable through the storage path.
        // Foreground transactions that encounter the unavailable shard retry
        // only after that specific fault is cleared; no generic EIO exemption.
        let state = race(&fs, seed, round * 4, &sentinel, Some(victim), || {
            backend.fail_member(victim.clone());
            let report = certified::scrub(&fs, false);
            backend.restore_member();
            let report = report?;
            ensure!(
                report.unrecoverable_files == 0 && report.damaged > 0,
                "one-member outage lost data"
            );
            Ok(())
        })?;
        ensure!(
            backend.failed_member_ios() > 0,
            "outage never reached storage"
        );
        // The decorator holds the original exclusive device lease.
        drop(backend);
        fs = reopen_check(fs, &images, &sentinel, &state)?;
        runtime.apply(&fs, dir)?;
        // Use the certified topology rounds for persistent departure,
        // replacement, return, grow/shrink, snapshot and epoch interruption.
        fs = crate::topology::exercise(
            fs,
            &mut images,
            dir,
            seed.wrapping_add(round as u64),
            round,
            crate::topology::Plan {
                mode: Some(crate::topology::Mode::round(round)),
                cut: Some(2 + round as u64 % 4),
                media_faults: false,
                heterogeneous,
            },
            verify,
        )?;
        runtime.apply(&fs, dir)?;
        let state = race(&fs, seed, round * 4 + 1, &sentinel, None, || {
            certified::rebalance(&fs, None, 16)?;
            autopilot(&fs)?;
            Ok(())
        })?;
        fs = reopen_check(fs, &images, &sentinel, &state)?;
        runtime.apply(&fs, dir)?;
        // Finish the active scrub before the next topology round.
        fs.transact(|p| {
            if p.fs.scrub_progress()?.is_some_and(|s| !s.complete) {
                while !p.fs.scrub_step(32)?.0.complete {}
            }
            Ok(())
        })?;
        verify(&fs)?;
        certified::collect(&fs)?;
        certified::verify_clean(&fs)?;
    }
    let verify = |pool: &Volume| -> Result<()> {
        verify_base(pool)?;
        verify_history(pool, rounds - 1)
    };
    // Convert a populated certified pool, including retained snapshots and the quota graph.
    fs.transact(|p| {
        let report =
            p.fs.convert_plaintext(crate::combinations::TEST_KEY, p.layout.clone())?;
        if report.failures != 0 {
            return Err(ArgosError::Conflict(
                "plaintext conversion incomplete".into(),
            ));
        }
        p.fs.sync()
    })?;
    verify(&fs)?;
    let ino = fs.resolve_path("/sentinel", true)?;
    ensure!(
        certified::blocks(&fs, ino)?.iter().all(|b| b.encrypted),
        "plaintext placement after conversion"
    );
    drop(fs);
    let locked = Volume::open(BackendKind::LoopBlock, &images, false)?;
    ensure!(
        locked.read_file("/sentinel", true).is_err(),
        "encrypted payload readable without key"
    );
    drop(locked);
    let fs = certified::open(&images)?;
    verify(&fs)?;
    certified::verify_clean(&fs)?;
    Ok(())
}

/// A small, independent pool with a uniform layout. Discover metadata
/// extents through the production I/O seam, not internal allocator offsets.
/// Damage exactly the parity budget on distinct members, including both a
/// data and a parity slot, and demand persistent repair.
fn metadata_budget(dir: &Path, seed: u64) -> Result<()> {
    fs::create_dir(dir)?;
    let dir = fs::canonicalize(dir)?;
    const K: usize = 3;
    const M: usize = 2;
    let images: Vec<_> = (0..K + M)
        .map(|i| dir.join(format!("disk{i}.img")))
        .collect();
    let mut cfg = config(K, M);
    cfg.l2_cache_bytes = 0;
    let fs = certified::create(&images, cfg, 64 * 1024 * 1024, "atest-meta-budget")?;
    let expected: Vec<_> = (0..20)
        .map(|i| bytes(seed.wrapping_add(i), 33000 + i as usize * 137))
        .collect();
    for (i, data) in expected.iter().enumerate() {
        fs.write_file(format!("/file{i}"), data, 0o600)?;
    }
    fs.transact(|p| p.fs.fork_view("live", "history", false).map(|_| ()))?;
    let replacement = bytes(seed ^ 0x1234, 76001);
    fs.write_file("/file0", &replacement, 0o600)?;
    fs.sync()?;
    let durable = fs.txid();
    let devices = fs.inspect(|p| p.member_devices())?;
    let layout = fs.inspect(|p| Ok(p.layout.devices.clone()))?;
    let paths: BTreeMap<_, _> = devices.into_iter().map(|d| (d.device_id, d.path)).collect();
    let verify = |fs: &Volume| -> Result<()> {
        ensure!(
            fs.txid() >= durable,
            "metadata recovery rolled back durable root"
        );
        for (i, data) in expected.iter().enumerate() {
            let path = format!("/file{i}");
            let current = if i == 0 { &replacement } else { data };
            ensure!(
                fs.read_file(&path, true)? == *current,
                "metadata recovery changed {path}"
            );
            let historic = fs.inspect(|p| {
                let ino = p.fs.resolve_path("history", path.as_bytes(), true)?;
                p.fs.read_at("history", ino, 0, data.len() + 1)
            })?;
            ensure!(
                historic == *data,
                "metadata recovery changed snapshot {path}"
            );
        }
        Ok(())
    };
    drop(fs);

    let backend = Arc::new(
        FaultBackend::new(
            FaultConfig::default(),
            Arc::new(FaultStats::default()),
            None,
        )
        .with_metadata_capture(),
    );
    let wrapper = backend.clone();
    let fs = certified::open_with_backend(&images, move |inner| {
        wrapper.set_inner(inner);
        wrapper.clone() as Arc<dyn StorageBackend>
    })?;
    let report = fs.transact(|p| p.fs.scrub_metadata(None, false))?;
    ensure!(
        report.scanned > 0 && report.damaged == 0 && report.failed == 0,
        "metadata fixture not clean: {report:?}"
    );
    verify(&fs)?;
    let reads = backend.metadata_reads();
    // Include the first data slot and the first parity slot.
    let victims = BTreeSet::from([layout[0].clone(), layout[K].clone()]);
    let mut damaged_members = BTreeSet::new();
    let mut seen_offsets = BTreeSet::new();
    let mut damaged_offsets = Vec::new();
    drop(fs);
    drop(backend);
    for (id, offset, len) in reads {
        if !victims.contains(&id) || len == 0 || !seen_offsets.insert((id.clone(), offset)) {
            continue;
        }
        let path = fs::canonicalize(paths.get(&id).context("missing metadata member")?)?;
        ensure!(
            images.contains(&path),
            "metadata fault target outside disposable pool"
        );
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut byte = [0u8; 1];
        file.read_exact_at(&mut byte, offset)?;
        byte[0] ^= 1;
        file.write_all_at(&byte, offset)?;
        file.sync_all()?;
        damaged_members.insert(id.clone());
        damaged_offsets.push((id, offset, len));
    }
    ensure!(
        damaged_members == victims,
        "metadata parity budget was not exercised"
    );
    fs::write(
        dir.join("damaged-metadata.json"),
        serde_json::to_vec_pretty(&damaged_offsets)?,
    )?;

    let fs = Volume::open(BackendKind::LoopBlock, &images, false)?;
    verify(&fs)?;
    let report = fs.transact(|p| p.fs.scrub_metadata(None, true))?;
    ensure!(
        report.damaged > 0 && report.repaired == report.damaged && report.failed == 0,
        "metadata parity-budget repair failed: {report:?}"
    );
    fs.sync()?;
    drop(fs);
    let backend = Arc::new(FaultBackend::new(
        FaultConfig::default(),
        Arc::new(FaultStats::default()),
        None,
    ));
    let wrapper = backend.clone();
    let fs = certified::open_with_backend(&images, move |inner| {
        wrapper.set_inner(inner);
        wrapper.clone() as Arc<dyn StorageBackend>
    })?;
    verify(&fs)?;
    verify_clean(&fs)?;

    // Make only metadata shards unavailable, leaving the payload and root
    // certification paths accessible. One more missing shard must not be
    // reported as a clean scrub. Restore the same devices and prove that
    // this transient failure did not change acknowledged data.
    backend.set_metadata_unavailable(layout.iter().take(M + 1).cloned().collect());
    let report = fs.transact(|p| p.fs.scrub_metadata(None, false))?;
    ensure!(
        backend.metadata_fault_ios() > 0 && report.failed > 0,
        "over-budget metadata loss was silently accepted: {report:?}"
    );
    backend.set_metadata_unavailable(BTreeSet::new());
    verify(&fs)?;
    verify_clean(&fs)?;
    fs.sync()?;
    drop(fs);
    drop(backend);
    let fs = certified::open(&images)?;
    verify(&fs)?;
    verify_clean(&fs)?;
    // Replace a full parity budget of simultaneously missing physical
    // members, preserving both the live generation and the historical one.
    fs.sync()?;
    drop(fs);
    let surviving: Vec<_> = images
        .iter()
        .filter(|path| !victims.iter().any(|id| paths[id] == **path))
        .cloned()
        .collect();
    let replacements: Vec<_> = victims
        .iter()
        .map(|id| -> Result<_> {
            let path = dir.join(format!("replacement-{id}.img"));
            File::create(&path)?.set_len(fs::metadata(&paths[id])?.len())?;
            Ok((id.clone(), path))
        })
        .collect::<Result<_>>()?;
    ensure!(
        surviving.len() == K && replacements.len() == M,
        "incorrect replacement fixture"
    );
    let fs = certified::open(&surviving)?;
    verify(&fs)?;
    let (pool, report) = fs
        .into_pool()?
        .replace_missing_members(replacements.clone())?;
    let fs = Volume::from_pool(pool);
    fs.unlock(crate::combinations::TEST_KEY)?;
    ensure!(
        report.objects > 0 && report.bytes > 0,
        "replacement did not rebuild data"
    );
    verify(&fs)?;
    verify_clean(&fs)?;
    let mut current = surviving;
    current.extend(replacements.into_iter().map(|(_, path)| path));
    let actual: BTreeSet<_> = fs
        .inspect(|p| p.member_devices())?
        .into_iter()
        .map(|d| d.path)
        .collect();
    ensure!(
        actual == current.iter().cloned().collect(),
        "replacement member identity mismatch"
    );
    fs.sync()?;
    drop(fs);
    let mut stale = current.clone();
    stale.extend(victims.iter().map(|id| paths[id].clone()));
    ensure!(
        certified::open(&stale).is_err(),
        "retired physical identities were admitted"
    );
    let fs = certified::open(&current)?;
    verify(&fs)?;
    verify_clean(&fs)?;
    println!(
        "atest simultaneous replacement: {M} member slots, {} rebuilt objects",
        report.objects
    );

    println!(
        "atest metadata budget: {} damaged physical extents, {M} member slots",
        damaged_offsets.len()
    );
    Ok(())
}

fn tiering(dir: &Path, seed: u64) -> Result<()> {
    let paths =
        argosfs::storage::raw::managed_pool::host_member_paths(dir, 3, 2 * 1024 * 1024 * 1024)?;
    let fs = certified::format_pool(BackendKind::Host, &paths, 2, 1, "atest-tiering", 65536)?;
    let runtime = certified::Runtime {
        cache_bytes: 2 * 1024 * 1024,
        deferred_metadata: false,
    };
    runtime.apply(&fs, dir)?;
    let data = bytes(seed, 98304);
    fs.write_file("/hot", &data, 0o644)?;
    for _ in 0..12 {
        ensure!(
            fs.read_file("/hot", true)? == data,
            "read returned stale data"
        );
    }
    ensure!(
        fs.inspect(|p| Ok(p
            .fs
            .block_cache_stats()
            .and_then(|s| s.get("l2_hits").and_then(|v| v.as_u64()))
            .unwrap_or(0)))?
            > 0,
        "L2 coherence test never exercised a cache hit"
    );
    let policy = argosfs::autopilot::TierPolicy {
        policies: argosfs::autopilot::PlacementPolicy {
            hot_max_bytes: Some(128 * 1024),
            ..Default::default()
        },
        paths: Default::default(),
    };
    let report = fs.transact(|p| p.fs.apply_tier_policy(&policy, &p.layout))?;
    ensure!(
        report.migrated > 0 && report.skipped == 0,
        "tier policy failed"
    );
    let inode = fs.attr_path("/hot", true)?;
    ensure!(
        inode.storage_class == StorageTier::Hot,
        "file tier not classified"
    );
    ensure!(
        certified::blocks(&fs, inode.id)?
            .iter()
            .all(|b| b.storage_class == StorageTier::Hot),
        "physical placement record did not adopt the tier"
    );
    let newer = bytes(seed ^ 33, 98304);
    fs.write_file("/hot", &newer, 0o644)?;
    ensure!(
        fs.read_file("/hot", true)? == newer,
        "overwrite returned old bytes"
    );
    fs.sync()?;
    drop(fs);
    let fs = Volume::open(BackendKind::Host, &paths, false)?;
    runtime.apply(&fs, dir)?;
    ensure!(
        fs.read_file("/hot", true)? == newer,
        "tiered file changed after reopen"
    );
    certified::verify_clean(&fs)?;
    Ok(())
}

fn full(dir: &Path, seed: u64, heterogeneous: bool) -> Result<()> {
    fs::create_dir(dir)?;
    let images: Vec<_> = (0..2).map(|i| dir.join(format!("disk{i}.img"))).collect();
    let mut cfg = config(1, 1);
    cfg.compression = Compression::None;
    cfg.chunk_size = 262144;
    let runtime = certified::Runtime::from_config(&cfg);
    let sizes = if heterogeneous {
        [32 * 1024 * 1024, 128 * 1024 * 1024]
    } else {
        [32 * 1024 * 1024; 2]
    };
    let fs = certified::create_sized(&images, cfg, &sizes, "atest-mixed")?;
    runtime.apply(&fs, dir)?;
    let payload = bytes(seed, 1024 * 1024);
    let mut count = 0;
    for i in 0..64 {
        let path = format!("/fill-{i}");
        fs.write_file(&path, b"", 0o644)?;
        match fs.write_file(&path, &payload, 0o644) {
            Ok(()) => count += 1,
            Err(e) if e.errno() == libc::ENOSPC => {
                ensure!(
                    fs.read_file(&path, false)?.is_empty(),
                    "failed full-disk write modified file"
                );
                fs.unlink_path(&path)?;
                break;
            }
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(count > 0 && count < 64, "space exhaustion was not reached");
    if heterogeneous {
        let usage = fs.inspect(|p| p.fs.capacity_usage())?;
        // A full-width mirror cannot allocate another MiB if its smaller
        // member lacks allocatable space beyond its COW reclamation reserve,
        // even when its larger member has plenty left.
        let reserve = |cap: u64| {
            let floor = (2 * 1024 * 1024).min(cap / 4);
            (cap / 32).min(32 * 1024 * 1024).max(floor)
        };
        ensure!(
            usage
                .iter()
                .any(|d| d.free.saturating_sub(reserve(d.capacity)) < payload.len() as u64)
                && usage.iter().any(|d| d.free >= 16 * 1024 * 1024),
            "expected asymmetric data-space exhaustion: {usage:?}"
        );
    }
    for i in 0..count {
        ensure!(
            fs.read_file(format!("/fill-{i}"), false)? == payload,
            "ENOSPC corrupted existing data"
        );
    }
    fs.unlink_path("/fill-0")?;
    certified::collect(&fs)?;
    fs.write_file("/reuse", &payload, 0o644)?;
    fs.sync()?;
    ensure!(
        fs.read_file("/reuse", false)? == payload,
        "freed space not reusable"
    );
    let report = certified::scrub(&fs, true)?;
    ensure!(
        report.errors.is_empty(),
        "ENOSPC scrub errors: {:?}",
        report.errors
    );
    fs.sync()?;
    verify_clean(&fs)?;
    drop(fs);
    let fs = certified::open(&images)?;
    ensure!(
        fs.read_file("/reuse", false)? == payload,
        "reused space not durable"
    );
    absent(&fs, "/fill-0")?;
    for i in 1..count {
        ensure!(
            fs.read_file(format!("/fill-{i}"), false)? == payload,
            "ENOSPC damaged durable file"
        );
    }
    eprintln!("atest mixed: ENOSPC after {count} MiB and space reuse verified");
    Ok(())
}

/// Check both public pagination contracts against a sorted independent name
/// and inode oracle. Different page sizes exercise splits and rank boundaries.
fn verify_directory(
    fs: &Volume,
    view: &str,
    parent: u64,
    expected: &BTreeMap<Vec<u8>, u64>,
) -> Result<()> {
    let mut remaining = expected.iter();
    let mut offset = 0u64;
    let mut after = None::<Vec<u8>>;
    loop {
        let limit = [1, 17, 127, 256, 1024][(offset as usize / 17) % 5];
        let (page, more) = fs.inspect(|p| p.fs.readdir(view, parent, after.as_deref(), limit))?;
        let (ranked, ranked_more) = fs.inspect(|p| p.fs.readdir_at(view, parent, offset, limit))?;
        ensure!(
            ranked == page && ranked_more == more,
            "directory rank/key pagination disagrees at {offset} in {view}"
        );
        for (name, id) in &page {
            ensure!(
                remaining.next() == Some((name, id)),
                "directory oracle mismatch at {offset} in {view}"
            );
            offset += 1;
        }
        if !more {
            ensure!(
                remaining.next().is_none(),
                "directory enumeration ended early in {view}"
            );
            return Ok(());
        }
        ensure!(
            !page.is_empty() && offset <= expected.len() as u64,
            "directory pagination did not progress"
        );
        after = page.last().map(|(name, _)| name.clone());
    }
}

/// A bounded, scalable namespace workload: batch creation, sorted/ranked
/// enumeration, stable inode identities, live/snapshot isolation and cleanup
/// across cold reopens. No expected directory state is read from the filesystem.
fn large_namespace(dir: &Path, seed: u64, count: usize) -> Result<()> {
    use argosfs::storage::raw::paged_metadata::objects::FileCreate;
    ensure!(
        (128..=1_000_000).contains(&count),
        "namespace entries must be 128..=1000000"
    );
    fs::create_dir(dir)?;
    let dir = fs::canonicalize(dir)?;
    let images: Vec<_> = (0..3).map(|i| dir.join(format!("disk{i}.img"))).collect();
    let mut cfg = config(2, 1);
    cfg.l2_cache_bytes = 0;
    let size = (count as u64 * 16384).max(128 * 1024 * 1024);
    let mut fs = certified::create(&images, cfg, size, "atest-large-namespace")?;
    let allocated = |fs: &Volume| -> Result<BTreeMap<String, u64>> {
        Ok(fs.inspect(|p| {
            Ok(p.fs
                .capacity_usage()?
                .into_iter()
                .map(|d| (d.disk_id, d.capacity - d.free))
                .collect())
        })?)
    };
    fs.transact(|p| p.reclaim_metadata_mounted().map(|_| ()))?;
    let baseline = allocated(&fs)?;
    for round in 0..2 {
        fs.transact(|p| p.fs.fork_view("live", "namespace-empty", false).map(|_| ()))?;
        fs.mkdir("/many", 0o755)?;
        let parent = fs.resolve_path("/many", true)?;
        let mut expected = BTreeMap::new();
        // Permute the sequential names deterministically by reversing fixed
        // width bit groups; creation order differs from lexical order.
        for start in (0..count).step_by(128) {
            let names: Vec<_> = (start..count.min(start + 128))
                .map(|i| format!("entry-{:016x}", (i as u64 ^ seed).reverse_bits()).into_bytes())
                .collect();
            let requests: Vec<_> = names
                .iter()
                .map(|name| FileCreate {
                    parent,
                    name,
                    mode: 0o640,
                    umask: 0,
                    uid: 0,
                    gid: 0,
                })
                .collect();
            let ids = fs.transact(|p| p.fs.create_files("live", &requests))?;
            ensure!(ids.len() == names.len(), "short namespace batch");
            for (name, id) in names.into_iter().zip(ids) {
                ensure!(
                    expected.insert(name, id).is_none(),
                    "duplicate generated name"
                );
            }
        }
        ensure!(
            expected.values().copied().collect::<BTreeSet<_>>().len() == count,
            "duplicate live inode identity"
        );
        verify_directory(&fs, "live", parent, &expected)?;
        fs.transact(|p| {
            p.fs.fork_view("live", "namespace-history", false)
                .map(|_| ())
        })?;
        fs.sync()?;
        let historic = expected.clone();

        // Mutate sparse, deterministic positions spanning the entire tree.
        // Bound the number of individually committed edits for million-entry
        // runs; large directory scans themselves still cover every entry.
        let step = count.div_ceil(64);
        let selected: Vec<_> = expected.keys().step_by(step).cloned().collect();
        for (i, name) in selected.into_iter().enumerate() {
            let id = expected.remove(&name).context("missing expected entry")?;
            fs.transact(|p| {
                if i % 2 == 0 {
                    p.fs.unlink("live", parent, &name)
                } else {
                    let new = format!("renamed-{i:08}");
                    p.fs.rename("live", parent, &name, parent, new.as_bytes())?;
                    expected.insert(new.into_bytes(), id);
                    Ok(())
                }
            })?;
        }
        fs.sync()?;
        let durable = fs.txid();
        drop(fs);
        fs = certified::open(&images)?;
        ensure!(fs.txid() >= durable, "namespace generation rolled back");
        verify_directory(&fs, "live", parent, &expected)?;
        verify_directory(&fs, "namespace-history", parent, &historic)?;
        verify_clean(&fs)?;

        // Drop the whole populated generation without N individual fsyncs.
        // This also tests bulk retirement through a rollback, while the
        // populated historical root must remain independently readable.
        fs.transact(|p| p.fs.rollback("live", "namespace-empty"))?;
        ensure!(
            certified::names(&fs, fs.resolve_path("/", true)?)?.is_empty(),
            "rollback left live entries"
        );
        verify_directory(&fs, "namespace-history", parent, &historic)?;
        fs.transact(|p| {
            p.fs.delete_view("namespace-history")?;
            p.fs.delete_view("namespace-empty")
        })?;
        fs.transact(|p| p.reclaim_metadata_mounted().map(|_| ()))?;
        fs.sync()?;
        drop(fs);
        fs = certified::open(&images)?;
        ensure!(
            certified::names(&fs, fs.resolve_path("/", true)?)?.is_empty(),
            "namespace cleanup left live entries"
        );
        verify_clean(&fs)?;
        for (id, used) in allocated(&fs)? {
            // A small retained COW root/allocator footprint is legitimate;
            // bound it independently of the number of deleted files.
            ensure!(
                used <= baseline[&id] + 2 * 1024 * 1024,
                "namespace round {round}: unreclaimed space on {id}: {used} vs {}",
                baseline[&id]
            );
        }
    }
    println!("atest namespace: {count} entries, two generations and reclamation verified");
    Ok(())
}

pub fn run(
    dir: &Path,
    seed: u64,
    rounds: usize,
    mode: Option<GeometryMode>,
    namespace_entries: usize,
) -> Result<()> {
    ensure!(
        namespace_entries == 0 || (128..=1_000_000).contains(&namespace_entries),
        "namespace entries must be 0 or 128..=1000000"
    );
    ensure!(rounds > 0 && rounds <= 32, "rounds must be in 1..=32");
    fs::create_dir(dir)?;
    let dir = fs::canonicalize(dir)?;
    let geometry = mode
        .map(|mode| Geometry::generate(seed, mode))
        .unwrap_or_else(|| Geometry::uniform(3, 2, 2 * 1024 * 1024 * 1024));
    geometry.validate()?;
    fs::write(
        dir.join("geometry.json"),
        serde_json::to_vec_pretty(&geometry)?,
    )?;
    mixed_pool(&dir.join("mixed"), seed, rounds, &geometry, mode.is_some())?;
    metadata_budget(&dir.join("metadata-budget"), seed)?;
    tiering(&dir.join("tiers"), seed)?;
    full(&dir.join("full"), seed, mode.is_some())?;
    if namespace_entries > 0 {
        large_namespace(&dir.join("namespace"), seed, namespace_entries)?;
    }
    println!("atest mixed: {rounds} rounds, seed={seed}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outages_respect_retained_stripe_geometries() {
        let ids: Vec<String> = ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let old = ids[..3].to_vec();
        let layouts = BTreeSet::from([(2, old.clone()), (1, ids.clone())]);
        assert_eq!(
            recoverable_outage(&ids, 3, &layouts).unwrap(),
            vec!["a", "d"]
        );
        let current = old.clone();
        let layouts = BTreeSet::from([(2, old), (1, current.clone())]);
        assert_eq!(
            recoverable_outage(&current, 2, &layouts).unwrap(),
            vec!["a"]
        );
        let layouts = BTreeSet::from([(1, current.clone())]);
        assert_eq!(
            recoverable_outage(&current, 2, &layouts).unwrap(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn directory_pagination_snapshot_and_reclamation() {
        let dir = tempfile::tempdir().unwrap();
        large_namespace(&dir.path().join("pool"), 356, 512).unwrap();
    }

    #[test]
    fn metadata_shard_budget_and_persistent_repair() {
        let dir = tempfile::tempdir().unwrap();
        metadata_budget(&dir.path().join("pool"), 356).unwrap();
    }

    #[test]
    fn legal_states_exclude_torn_mutations() {
        let states = legal_states(
            &vec![0; 49152],
            &vec![1; 23000],
            &vec![2; 13000],
            21000,
            false,
        );
        assert!(states.iter().any(|data| data.len() == 21000));
        assert!(states.iter().any(|data| data.len() == 44000));
        assert!(!states.contains(&vec![3; 44000]));
    }
}
