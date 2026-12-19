//! Certified topology rounds: grow, reshape, interrupted publication,
//! missing/returning/replacement members, online evacuation and shrink.
use crate::{atomic, certified, combinations::bytes};
use anyhow::{ensure, Context, Result};
use argosfs::Volume;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::OpenOptions,
    path::{Path, PathBuf},
    sync::Barrier,
};

const SENTINEL: &str = "/topology-sentinel";

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    Missing,
    Returning,
    OnlineDrain,
    Present,
}
impl Mode {
    pub fn round(index: usize) -> Self {
        [
            Self::Missing,
            Self::Returning,
            Self::OnlineDrain,
            Self::Present,
        ][index % 4]
    }
}

fn check_members(fs: &Volume, images: &[PathBuf]) -> Result<()> {
    let actual = fs
        .inspect(|p| p.member_devices())?
        .into_iter()
        .map(|d| d.path)
        .collect::<BTreeSet<_>>();
    let expected = images.iter().cloned().collect::<BTreeSet<_>>();
    ensure!(
        actual == expected,
        "member identity mismatch: {actual:?} != {expected:?}"
    );
    Ok(())
}

fn reopen(images: &[PathBuf], durable: u64, stage: &str) -> Result<Volume> {
    let fs = certified::open(images).with_context(|| stage.to_string())?;
    ensure!(
        fs.txid() >= durable,
        "{stage}: acknowledged transaction rolled back"
    );
    check_members(&fs, images)?;
    Ok(fs)
}

fn concurrent(
    fs: &Volume,
    seed: u64,
    before: &[u8],
    maintenance: impl FnOnce() -> Result<()> + Send,
) -> Result<Vec<u8>> {
    let barrier = Barrier::new(2);
    std::thread::scope(|scope| -> Result<Vec<u8>> {
        let worker = scope.spawn(|| -> Result<Vec<u8>> {
            barrier.wait();
            let ino = fs.resolve_path(SENTINEL, true)?;
            let mut expected = before.to_vec();
            for i in 0..4 {
                let offset = 8191 + i * 4096;
                let patch = bytes(seed.wrapping_add(i as u64), 4097);
                ensure!(
                    fs.write_inode_range(ino, offset as u64, &patch)? == patch.len(),
                    "short write"
                );
                expected[offset..offset + patch.len()].copy_from_slice(&patch);
            }
            Ok(expected)
        });
        barrier.wait();
        maintenance()?;
        let expected = worker
            .join()
            .map_err(|_| anyhow::anyhow!("foreground writer panic"))??;
        // Returned writes are only acknowledged, not necessarily durable: a
        // caller may drop/reopen the volume (the rejected-reshape validation
        // fences the handle), and unsynced sentinel bytes would then roll
        // back before the caller compares against this returned image.  Commit
        // them before handing the acknowledged state back.
        fs.sync()?;
        ensure!(
            fs.read_file(SENTINEL, true)? == expected,
            "maintenance changed acknowledged data"
        );
        Ok(expected)
    })
}

fn new_image(path: &Path, size: u64) -> Result<()> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?
        .set_len(size)?;
    Ok(())
}

fn verify_snapshot(fs: &Volume, inode: u64, name: &str, data: &[u8]) -> Result<()> {
    ensure!(
        fs.inspect(|p| p.fs.read_at(name, inode, 0, data.len()))? == data,
        "historical bytes changed during topology transition"
    );
    Ok(())
}

fn shrink(fs: &Volume, disk: &str) -> Result<()> {
    fs.transact(|p| {
        let mut target = p.layout.clone();
        target.devices.retain(|id| id != disk);
        if target.data_shards > 1 {
            target.data_shards -= 1;
        } else {
            target.parity_shards -= 1;
        }
        p.fs.start_evacuation(disk, target.clone())?;
        loop {
            if p.fs.evacuation_step(16)?.complete {
                break;
            }
        }
        p.reconfigure_mounted(
            &[],
            &[disk.to_owned()],
            target.data_shards as u32,
            target.parity_shards as u32,
        )?;
        Ok(())
    })?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Plan {
    pub mode: Option<Mode>,
    pub cut: Option<u64>,
    pub media_faults: bool,
    pub heterogeneous: bool,
}

pub fn exercise(
    mut fs: Volume,
    images: &mut Vec<PathBuf>,
    dir: &Path,
    seed: u64,
    index: usize,
    plan: Plan,
    verify: impl Fn(&Volume) -> Result<()>,
) -> Result<Volume> {
    let Plan {
        mode,
        cut,
        media_faults,
        heterogeneous,
    } = plan;
    let mode = mode.unwrap_or(Mode::Missing);
    if index == 0 && matches!(mode, Mode::Missing) {
        independent_vdev_loss(dir, seed)?;
    }
    check_members(&fs, images)?;
    verify(&fs)?;
    let original = bytes(seed, 60 * 1024);
    let mut expected = original.clone();
    fs.write_file(SENTINEL, &expected, 0o600)?;
    let inode = fs.resolve_path(SENTINEL, true)?;
    let snapshot = format!("topology-{index}");
    fs.transact(|p| p.fs.fork_view("live", &snapshot, false).map(|_| ()))?;
    fs.sync()?;

    // Grow the pool using the actual joint epoch. Preserve historical layout
    // and data before re-encoding any object under the new stripe width.
    let (k, m, size) = fs.inspect(|p| {
        Ok((
            p.layout.data_shards,
            p.layout.parity_shards,
            p.member_devices()?
                .iter()
                .map(|d| d.capacity)
                .min()
                .unwrap_or(0),
        ))
    })?;
    let added = dir.join(format!("grow-{index:05}.img"));
    new_image(
        &added,
        if heterogeneous {
            crate::geometry::larger_member(size, seed)
        } else {
            size
        },
    )?;
    fs.transact(|p| {
        p.reconfigure_mounted(std::slice::from_ref(&added), &[], (k + 1) as u32, m as u32)
    })?;
    images.push(added.clone());
    check_members(&fs, images)?;
    let added_id = fs.inspect(|p| {
        Ok(p.member_devices()?
            .into_iter()
            .find(|d| d.path == added)
            .unwrap()
            .device_id)
    })?;
    verify(&fs)?;
    verify_snapshot(&fs, inode, &snapshot, &original)?;
    expected = concurrent(&fs, seed ^ 0x42, &expected, || {
        ensure!(
            certified::rebalance(&fs, Some(&added_id), 8)? <= 8,
            "rebalance exceeded budget"
        );
        Ok(())
    })?;
    verify(&fs)?;

    let target = if m >= 2 { (k + 2, m - 1) } else { (k, m + 1) };
    // A rejected layout must not change the authenticated epoch.
    let epoch = fs.inspect(|p| Ok(p.metadata_epoch()))?;
    // Use the consuming-free validation path; an invalid request fences the
    // mounted handle by design, so check via reopen before resuming.
    ensure!(
        certified::reshape(&fs, images.len(), 1).is_err(),
        "invalid layout accepted"
    );
    let durable = fs.txid();
    drop(fs);
    fs = reopen(images, durable, "after rejected reshape")?;
    ensure!(
        fs.inspect(|p| Ok(p.metadata_epoch()))? == epoch,
        "rejected layout changed epoch"
    );
    verify(&fs)?;
    if media_faults {
        let durable = fs.txid();
        drop(fs);
        let attempted = atomic::run_media_faults(
            images,
            dir,
            &format!("reshape-media-{index:05}"),
            atomic::WorkerAction::Reshape {
                k: target.0,
                m: target.1,
            },
            seed,
        );
        let ack = attempted.as_ref().ok().and_then(|(_, ack)| *ack);
        fs = reopen(
            images,
            ack.unwrap_or(durable).max(durable),
            "after stochastic reshape faults",
        )?;
        verify(&fs)?;
        verify_snapshot(&fs, inode, &snapshot, &original)?;
        ensure!(
            fs.read_file(SENTINEL, true)? == expected,
            "media faults changed acknowledged data"
        );
        // Even a rejected or unexpected worker exit must preserve the old
        // external oracle. Do not silently accept a corruption/error result.
        attempted?;
    }
    if let Some(cut) = cut {
        let current = fs.inspect(|p| Ok((p.layout.data_shards, p.layout.parity_shards)))?;
        if !media_faults || current != target {
            let durable = fs.txid();
            drop(fs);
            let (interrupted, ack) = atomic::run_interrupted(
                images,
                dir,
                &format!("reshape-{index:05}"),
                atomic::WorkerAction::Reshape {
                    k: target.0,
                    m: target.1,
                },
                cut,
                false,
            )?;
            fs = reopen(
                images,
                ack.unwrap_or(durable).max(durable),
                "after interrupted epoch publication",
            )?;
            ensure!(interrupted || ack.is_some(), "no reshape outcome");
        }
        verify(&fs)?;
        verify_snapshot(&fs, inode, &snapshot, &original)?;
        let current = fs.inspect(|p| Ok((p.layout.data_shards, p.layout.parity_shards)))?;
        ensure!(
            current == (k + 1, m) || current == target,
            "mixed layout epoch"
        );
        if current != target {
            certified::reshape(&fs, target.0, target.1)?;
        }
        let durable = fs.txid();
        drop(fs);
        let (injected, ack) = atomic::run_interrupted(
            images,
            dir,
            &format!("rebalance-eio-{index:05}"),
            atomic::WorkerAction::RebalanceMember {
                id: added_id.clone(),
            },
            0,
            true,
        )?;
        fs = reopen(
            images,
            ack.unwrap_or(durable).max(durable),
            "after reencode EIO",
        )?;
        ensure!(injected || ack.is_some(), "no rebalance outcome");
    } else if fs.inspect(|p| Ok((p.layout.data_shards, p.layout.parity_shards)))? != target {
        certified::reshape(&fs, target.0, target.1)?;
    }
    verify(&fs).context("verify after interrupted rebalance")?;
    expected = concurrent(&fs, seed ^ 0x43, &expected, || {
        certified::rebalance(&fs, None, 8)?;
        Ok(())
    })
    .context("concurrent rebalance after interrupted rebalance")?;
    fs.sync().context("sync after interrupted rebalance")?;
    certified::collect(&fs).context("collect after interrupted rebalance")?;
    certified::verify_clean(&fs).context("verify clean after interrupted rebalance")?;

    // Choose an original member for replacement/return. The grown member
    // will later be evacuated, so each round restores the original width.
    let device = fs.inspect(|p| {
        let devices = p.member_devices()?;
        let originals = devices
            .into_iter()
            .filter(|d| d.device_id != added_id)
            .collect::<Vec<_>>();
        Ok(originals[(seed as usize) % originals.len()].clone())
    })?;
    if matches!(mode, Mode::Present) {
        let replacement = dir.join(format!("replace-{index:05}.img"));
        new_image(
            &replacement,
            if heterogeneous {
                crate::geometry::larger_member(device.capacity, seed)
            } else {
                device.capacity
            },
        )?;
        fs.sync()?;
        let durable = fs.txid();
        let (pool, _) = fs
            .into_pool()?
            .replace_present(&device.device_id, replacement.clone())?;
        fs = Volume::from_pool(pool);
        fs.unlock(crate::combinations::TEST_KEY)?;
        images
            .iter_mut()
            .filter(|p| **p == device.path)
            .for_each(|p| *p = replacement.clone());
        check_members(&fs, images)?;
        verify(&fs)?;
        verify_snapshot(&fs, inode, &snapshot, &original)?;
        fs.sync()?;
        drop(fs);
        let mut stale = images.clone();
        stale.push(device.path.clone());
        ensure!(certified::open(&stale).is_err(), "replaced member admitted");
        fs = reopen(images, durable, "present replacement")?;
    } else if !matches!(mode, Mode::OnlineDrain) {
        let parked = dir.join(format!("parked-{index:05}.img"));
        let durable = fs.txid();
        drop(fs);
        std::fs::rename(&device.path, &parked)?;
        let available = images
            .iter()
            .filter(|p| **p != device.path)
            .cloned()
            .collect::<Vec<_>>();
        fs = reopen(&available, durable, "degraded reopen")?;
        verify(&fs).context("verify after member departure")?;
        ensure!(
            fs.read_file(SENTINEL, true)? == expected,
            "degraded payload mismatch"
        );
        verify_snapshot(&fs, inode, &snapshot, &original)?;
        if matches!(mode, Mode::Returning) {
            // Explicitly select a viable write layout over surviving members.
            // Do not pretend the absent physical shard was written.
            fs.transact(|p| {
                let mut layout = p.layout.clone();
                layout.devices = p.available.clone();
                layout.parity_shards = layout.devices.len() - layout.data_shards;
                let patch = bytes(seed ^ 0x45, 4097);
                p.fs.write_at("live", inode, 8191, &patch, &layout)?;
                expected[8191..8191 + patch.len()].copy_from_slice(&patch);
                p.fs.sync()
            })?;
            let durable = fs.txid();
            drop(fs);
            std::fs::rename(&parked, &device.path)?;
            fs = reopen(images, durable, "returning member")?;
            fs.transact(|p| {
                for (_, result) in p.fs.repair_metadata_members()? {
                    result.map_err(argosfs::ArgosError::Message)?;
                }
                Ok(())
            })?;
            verify(&fs)?;
            ensure!(
                fs.read_file(SENTINEL, true)? == expected,
                "returning member lost write"
            );
            certified::verify_clean(&fs)?;
            let durable = fs.txid();
            drop(fs);
            std::fs::rename(&device.path, &parked)?;
            fs = reopen(&available, durable, "second departure")?;
        }
        let replacement = dir.join(format!("replace-{index:05}.img"));
        new_image(
            &replacement,
            if heterogeneous {
                crate::geometry::larger_member(device.capacity, seed)
            } else {
                device.capacity
            },
        )?;
        fs = certified::replace_missing(fs, &device.device_id, replacement.clone())
            .context("replace missing member")?;
        images
            .iter_mut()
            .filter(|p| **p == device.path)
            .for_each(|p| *p = replacement.clone());
        check_members(&fs, images).context("members after replacement")?;
        verify(&fs).context("verify after replacement")?;
        verify_snapshot(&fs, inode, &snapshot, &original)?;
        // Reintroducing the stale physical UUID must not be accepted.
        fs.sync().context("sync after replacement")?;
        let durable = fs.txid();
        drop(fs);
        let mut with_stale = images.clone();
        with_stale.push(parked.clone());
        ensure!(
            certified::open(&with_stale).is_err(),
            "stale replaced member admitted"
        );
        fs = reopen(images, durable, "replaced membership")?;
    }
    // Online evacuation rewrites every placement including snapshot-only
    // objects, then the topology drops the member under a certified epoch.
    shrink(&fs, &added_id)?;
    images.retain(|p| *p != added);
    check_members(&fs, images)?;
    verify(&fs)?;
    ensure!(
        fs.read_file(SENTINEL, true)? == expected,
        "evacuation changed live bytes"
    );
    verify_snapshot(&fs, inode, &snapshot, &original)?;
    if matches!(mode, Mode::Present) {
        fs.sync()?;
        let durable = fs.txid();
        drop(fs);
        // Grow only one member in heterogeneous rounds (all in legacy rounds).
        // The allocator must expose the added capacity after publication.
        let selected = (seed % images.len() as u64) as usize;
        for (i, path) in images.iter().enumerate() {
            if heterogeneous && i != selected {
                continue;
            }
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_len(file.metadata()?.len() + 16 * 1024 * 1024)?;
        }
        fs = reopen(images, durable, "before capacity growth")?;
        let grew = fs.transact(|p| p.grow_members_mounted())?;
        ensure!(grew > 0, "member growth made no space available");
        verify(&fs)?;
        verify_snapshot(&fs, inode, &snapshot, &original)?;
    }
    fs.transact(|p| {
        p.reclaim_metadata_mounted()?;
        p.fs.sync()
    })?;
    let durable = fs.txid();
    drop(fs);
    fs = reopen(images, durable, "after compaction and shrink")?;
    verify(&fs)?;
    verify_snapshot(&fs, inode, &snapshot, &original)?;
    fs.transact(|p| p.fs.delete_view(&snapshot))?;
    fs.unlink_path(SENTINEL)?;
    certified::collect(&fs)?;
    certified::verify_clean(&fs)?;
    Ok(fs)
}

fn independent_vdev_loss(dir: &Path, seed: u64) -> Result<()> {
    use argosfs::{
        storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::NamespaceKind},
        types::BackendKind,
    };
    let mut paths = Vec::new();
    for n in 0..6 {
        let path = dir.join(format!("vdev-{n}.img"));
        new_image(&path, 64 << 20)?;
        paths.push(path);
    }
    let backend = BackendKind::LoopBlock;
    let mut pool = ManagedPool::format_vdevs(
        backend,
        &[(paths[..3].to_vec(), 2, 1), (paths[3..].to_vec(), 2, 1)],
        "independent",
    )?;
    let ino = pool
        .fs
        .create("live", 1, b"striped", NamespaceKind::File, 0o600, 0, 0)?;
    let expected = bytes(seed, 12 * 65536);
    pool.fs.write_at("live", ino, 0, &expected, &pool.layout)?;
    pool.fs.sync()?;
    drop(pool);
    let mut survivors = paths.clone();
    survivors.remove(3 + (seed / 3 % 3) as usize);
    survivors.remove((seed % 3) as usize);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &survivors, true)?;
    ensure!(pool.has_read_quorum_per_vdev() && !pool.all_members_present());
    ensure!(
        pool.fs.read_at("live", ino, 0, expected.len())? == expected,
        "cross-vdev degraded read mismatch"
    );
    drop(pool);
    let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)?;
    ensure!(pool.all_members_present());
    ensure!(
        pool.fs.read_at("live", ino, 0, expected.len())? == expected,
        "returning vdev read mismatch"
    );
    drop(pool);
    for path in paths {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[test]
fn missing_member_in_each_group() -> Result<()> {
    let dir = tempfile::tempdir()?;
    independent_vdev_loss(dir.path(), 7)
}
