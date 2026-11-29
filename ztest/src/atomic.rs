//! Crash consistency of mutable namespace transactions. A rename replacing
//! an existing destination or an unlink has precisely two legal pre-sync
//! states; once sync returns the new state is mandatory.
use crate::fault::{FaultBackend, FaultConfig, FaultStats, RecoveryFault};
use crate::invariants::verify_clean;
use anyhow::{ensure, Context, Result};
use argosfs::storage::backend::StorageBackend;
use argosfs::{ArgosError, ArgosFs};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SOURCE: &str = "/atomic-source";
const TARGET: &str = "/atomic-target";
const ANCHOR: &str = "/atomic-anchor";
const OLD: &[u8] = b"old target";
const NEW: &[u8] = b"source data";
const REPLACEMENT: &[u8] = b"replacement payload";

fn payload() -> Vec<u8> {
    (0..49152)
        .map(|i| ((i * 37 + i / 251) % 256) as u8)
        .collect()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Mutation {
    Rename,
    Delete,
    Overwrite,
    Range,
    Truncate,
    Link,
    Quota,
    Xattr,
}

impl Mutation {
    pub const ALL: [Self; 8] = [
        Self::Rename,
        Self::Delete,
        Self::Overwrite,
        Self::Range,
        Self::Truncate,
        Self::Link,
        Self::Quota,
        Self::Xattr,
    ];
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum WorkerAction {
    Namespace(Mutation),
    Reshape { k: usize, m: usize },
    RebalanceMember { id: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MutationConfig {
    images: Vec<PathBuf>,
    operation: WorkerAction,
    cut: u64,
    #[serde(default)]
    eio: bool,
    #[serde(default)]
    clock_seconds: Option<u64>,
    events: PathBuf,
    synced: PathBuf,
}

pub fn worker(config: MutationConfig) -> Result<()> {
    if let Some(seconds) = config.clock_seconds {
        argosfs::util::set_ztest_clock(seconds);
    }
    let backend = Arc::new(
        FaultBackend::new(
            FaultConfig::default(),
            Arc::new(FaultStats::default()),
            Some(File::create(&config.events)?),
        )
        .with_deferred_boundary(RecoveryFault {
            after_io: config.cut,
            mutations_only: true,
            eio: config.eio,
        }),
    );
    let handle = backend.clone();
    let fs = ArgosFs::open_loop_with_backend(&config.images, true, move |inner| {
        handle.set_inner(inner);
        handle.clone() as Arc<dyn StorageBackend>
    })?;
    backend.enable_boundary();
    let result = (|| -> argosfs::Result<()> {
        match config.operation {
            WorkerAction::Namespace(Mutation::Rename) => fs.rename_path(SOURCE, TARGET)?,
            WorkerAction::Namespace(Mutation::Delete) => fs.unlink_path(SOURCE)?,
            WorkerAction::Namespace(Mutation::Overwrite) => {
                fs.write_file(SOURCE, &payload(), 0o644)?
            }
            WorkerAction::Namespace(Mutation::Range) => {
                let ino = fs.resolve_path(SOURCE, true)?;
                if fs.write_inode_range(ino, 32760, REPLACEMENT)? != REPLACEMENT.len() {
                    return Err(ArgosError::Invalid("short range mutation".into()));
                }
            }
            WorkerAction::Namespace(Mutation::Truncate) => fs.truncate_path(SOURCE, 17000)?,
            WorkerAction::Namespace(Mutation::Link) => {
                fs.link_at(
                    fs.resolve_path(SOURCE, true)?,
                    fs.resolve_path("/", true)?,
                    OsStr::new("atomic-extra"),
                )?;
            }
            WorkerAction::Namespace(Mutation::Quota) => {
                fs.set_directory_quota("/atomic-dir", 65536)?
            }
            WorkerAction::Namespace(Mutation::Xattr) => {
                fs.setxattr_inode(fs.resolve_path(SOURCE, true)?, "user.atomic", REPLACEMENT)?
            }
            WorkerAction::Reshape { k, m } => {
                fs.reshape_layout(k, m, Some(1))?;
            }
            WorkerAction::RebalanceMember { id } => {
                fs.rebalance_member(&id, 8)?;
            }
        }
        fs.sync()?;
        Ok(())
    })();
    if let Err(err) = result {
        // Only a recorded injected EIO plus an explicit device/durability
        // failure can explain an unsuccessful maintenance request. Corruption,
        // checksum failures, invalid arguments and panics remain fatal.
        let device_failure = matches!(&err, ArgosError::Io(io) if io.raw_os_error() == Some(libc::EIO))
            || matches!(
                &err,
                ArgosError::DeviceFailed { .. }
                    | ArgosError::QuorumUnavailable { .. }
                    | ArgosError::RetryableQuorumUnavailable { .. }
                    | ArgosError::IndeterminateCommit(_)
                    | ArgosError::CommittedDurabilityLoss(_)
                    | ArgosError::ReadonlyRequired(_)
            );
        if config.eio && device_failure && event_present(&config.events, "recovery_eio")? {
            eprintln!("maintenance rejected after injected EIO: {err}");
            return Ok(());
        }
        return Err(err.into());
    }
    // Publish the exact acknowledged transaction only after sync. A process
    // kill while constructing the marker must not look like a durable ack.
    let tmp = config.synced.with_extension("sync-tmp");
    let boundaries = backend.finish_boundary();
    let ack = SyncAck {
        txid: fs.metadata_snapshot().txid,
        boundaries,
    };
    let mut file = File::create(&tmp)?;
    serde_json::to_writer(&mut file, &ack)?;
    file.sync_all()?;
    fs::rename(tmp, &config.synced)?;
    Ok(())
}

fn event_present(path: &Path, kind: &str) -> Result<bool> {
    Ok(fs::read_to_string(path)?.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|v| v["kind"] == kind)
    }))
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct SyncAck {
    txid: u64,
    boundaries: u64,
}

/// Run a single bounded mutating operation in a disposable subprocess. The
/// boundary marker distinguishes deliberate interruption from an unrelated exit.
pub(crate) fn run_interrupted(
    images: &[PathBuf],
    dir: &Path,
    prefix: &str,
    operation: WorkerAction,
    cut: u64,
    eio: bool,
) -> Result<(bool, Option<u64>)> {
    let (injected, ack) = run_observed(images, dir, prefix, operation, cut, eio, None)?;
    Ok((injected, ack.map(|a| a.txid)))
}

fn run_observed(
    images: &[PathBuf],
    dir: &Path,
    prefix: &str,
    operation: WorkerAction,
    cut: u64,
    eio: bool,
    clock_seconds: Option<u64>,
) -> Result<(bool, Option<SyncAck>)> {
    let config = MutationConfig {
        images: images.to_vec(),
        operation: operation.clone(),
        cut,
        eio,
        clock_seconds,
        events: dir.join(format!("{prefix}.events")),
        synced: dir.join(format!("{prefix}.synced")),
    };
    let config_file = dir.join(format!("{prefix}.json"));
    fs::write(&config_file, serde_json::to_vec_pretty(&config)?)?;
    let log = File::create(dir.join(format!("{prefix}.log")))?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg("mutation-worker")
        .arg("--config")
        .arg(config_file)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            anyhow::bail!("mutation worker timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let synced = if config.synced.exists() {
        Some(serde_json::from_slice::<SyncAck>(&fs::read(
            &config.synced,
        )?)?)
    } else {
        None
    };
    let kind = if eio { "recovery_eio" } else { "recovery_cut" };
    let injected = event_present(&config.events, kind)?;
    let acceptable = if eio {
        status.success() && (injected || synced.is_some())
    } else {
        (status.success() && synced.is_some() && !injected)
            || (status.signal() == Some(libc::SIGKILL) && injected)
    };
    ensure!(acceptable, "unexpected mutation exit {status}");
    eprintln!("ztest model: {prefix} {operation:?} cut={cut}, eio={eio}, injected={injected}, sync_ack={synced:?}");
    Ok((injected, synced))
}

fn present(fs: &ArgosFs, path: &str) -> Result<Option<(u64, Vec<u8>)>> {
    match fs.resolve_path(path, false) {
        Ok(ino) => Ok(Some((ino, fs.read_file(path, false)?))),
        Err(ArgosError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct Observation {
    fs: ArgosFs,
    interrupted: bool,
    boundaries: Option<u64>,
}

pub fn exercise(
    fs: ArgosFs,
    images: &[PathBuf],
    dir: &Path,
    index: usize,
    operation: Mutation,
    cut: u64,
) -> Result<ArgosFs> {
    Ok(exercise_observed(fs, images, dir, index, operation, cut)?.fs)
}

fn exercise_observed(
    fs: ArgosFs,
    images: &[PathBuf],
    dir: &Path,
    index: usize,
    operation: Mutation,
    cut: u64,
) -> Result<Observation> {
    let prepared = prepare(fs, operation)?;
    exercise_prepared(images, dir, index, operation, cut, &prepared, None)
}

struct Prepared {
    initial: Vec<u8>,
    source: u64,
    target: u64,
    before_txid: u64,
    clock_seconds: u64,
}

fn prepare(fs: ArgosFs, operation: Mutation) -> Result<Prepared> {
    let initial = if matches!(operation, Mutation::Range | Mutation::Truncate) {
        payload()
    } else {
        NEW.to_vec()
    };
    fs.write_file(SOURCE, &initial, 0o644)?;
    fs.write_file(TARGET, OLD, 0o644)?;
    fs.mkdir("/atomic-dir", 0o755)?;
    fs.setxattr_inode(fs.resolve_path(SOURCE, true)?, "user.atomic", b"old")?;
    let source = fs.resolve_path(SOURCE, false)?;
    let target = fs.resolve_path(TARGET, false)?;
    fs.link_at(
        source,
        fs.resolve_path("/", true)?,
        OsStr::new("atomic-anchor"),
    )?;
    fs.sync()?;
    let meta = fs.metadata_snapshot();
    let before_txid = meta.txid;
    let clock_seconds = (meta.updated_at as u64).saturating_add(1);
    drop(fs);
    Ok(Prepared {
        initial,
        source,
        target,
        before_txid,
        clock_seconds,
    })
}

fn exercise_prepared(
    images: &[PathBuf],
    dir: &Path,
    index: usize,
    operation: Mutation,
    cut: u64,
    prepared: &Prepared,
    clock_seconds: Option<u64>,
) -> Result<Observation> {
    let Prepared {
        initial,
        source,
        target,
        before_txid,
        ..
    } = prepared;
    let (source, target, before_txid) = (*source, *target, *before_txid);
    let (cut_observed, ack) = run_observed(
        images,
        dir,
        &format!("mutation-{index:05}"),
        WorkerAction::Namespace(operation),
        cut,
        false,
        clock_seconds,
    )?;
    let synced = ack.map(|a| a.txid);
    let boundaries = ack.map(|a| a.boundaries);
    let fs = ArgosFs::open_loop(images, true)?;
    let old_source = Some((source, initial.clone()));
    let old_target = Some((target, OLD.to_vec()));
    let mut new_source = old_source.clone();
    let mut new_target = old_target.clone();
    let mut new_anchor = old_source.clone();
    let mut new_extra = None;
    let mut new_quota = None;
    let mut new_xattr = b"old".to_vec();
    match operation {
        Mutation::Rename => {
            new_source = None;
            new_target = old_source.clone();
        }
        Mutation::Delete => new_source = None,
        Mutation::Overwrite => {
            new_source = Some((source, payload()));
            new_anchor = new_source.clone();
        }
        Mutation::Range => {
            let mut bytes = initial.clone();
            bytes[32760..32760 + REPLACEMENT.len()].copy_from_slice(REPLACEMENT);
            new_source = Some((source, bytes));
            new_anchor = new_source.clone();
        }
        Mutation::Truncate => {
            new_source = Some((source, initial[..17000].to_vec()));
            new_anchor = new_source.clone();
        }
        Mutation::Link => new_extra = old_source.clone(),
        Mutation::Quota => new_quota = Some(65536),
        Mutation::Xattr => new_xattr = REPLACEMENT.to_vec(),
    }
    let observe = |fs: &ArgosFs| -> Result<_> {
        Ok((
            present(fs, SOURCE)?,
            present(fs, TARGET)?,
            present(fs, ANCHOR)?,
            present(fs, "/atomic-extra")?,
            fs.directory_quota("/atomic-dir")?.0,
            fs.getxattr_inode(source, "user.atomic")?,
        ))
    };
    let found = observe(&fs)?;
    let before = found
        == (
            old_source.clone(),
            old_target,
            old_source,
            None,
            None,
            b"old".to_vec(),
        );
    let after = found
        == (
            new_source, new_target, new_anchor, new_extra, new_quota, new_xattr,
        );
    ensure!(
        after || (synced.is_none() && before),
        "mixed or rolled-back transaction: {operation:?} cut {cut}"
    );
    ensure!(
        fs.metadata_snapshot().txid >= synced.unwrap_or(before_txid).max(before_txid),
        "durable transaction ID regressed"
    );

    // A crash can leave reclaimable allocations, but must not lose any
    // reachable state or leave corrupt structure after repair.
    let scrub = fs.scrub()?;
    ensure!(
        scrub.errors.is_empty() && scrub.unrecoverable_files == 0,
        "mutation recovery scrub: {:?}",
        scrub.errors
    );
    fs.sync()?;
    verify_clean(&fs)?;
    ensure!(observe(&fs)? == found, "scrub changed transaction state");
    drop(fs);

    let fs = ArgosFs::open_loop(images, true).context("reopen after mutation recovery")?;
    ensure!(observe(&fs)? == found, "recovery was not durable");
    if found.0.is_some() {
        fs.unlink_path(SOURCE)?;
    }
    if found.3.is_some() {
        fs.unlink_path("/atomic-extra")?;
    }
    fs.unlink_path(TARGET)?;
    fs.unlink_path(ANCHOR)?;
    fs.rmdir_path("/atomic-dir")?;
    fs.sync()?;
    Ok(Observation {
        fs,
        interrupted: cut_observed,
        boundaries,
    })
}

/// Each trial restores the same synchronized image fixture, avoiding state
/// left by earlier cuts and irrelevant changes in serialized metadata layout.
pub fn sweep(dir: &Path, paged: bool, max_boundaries: u64, operations: &[Mutation]) -> Result<()> {
    use argosfs::types::{Compression, VolumeConfig};
    fs::create_dir(dir)?;
    let dir = fs::canonicalize(dir)?;
    let mut total = 0u64;
    for &operation in operations {
        let phase = dir.join(format!("{operation:?}"));
        fs::create_dir(&phase)?;
        // Keep both image bytes and their absolute paths identical across
        // trials. A newly formatted pool changes UUID, timestamps, paths and
        // compressed record lengths, which can alter the paged tree's shape.
        let active = phase.join("active");
        let template = phase.join("template");
        fs::create_dir(&active)?;
        let images: Vec<_> = (0..3)
            .map(|i| active.join(format!("disk{i}.img")))
            .collect();
        let originals: Vec<_> = (0..3)
            .map(|i| template.join(format!("disk{i}.img")))
            .collect();
        let config = VolumeConfig {
            k: 2,
            m: 1,
            chunk_size: 32768,
            compression: Compression::None,
            l2_cache_bytes: 0,
            ..VolumeConfig::default()
        };
        let create = if paged {
            ArgosFs::create_loop_paged
        } else {
            ArgosFs::create_loop_legacy
        };
        let fs = create(&images, config, 64 * 1024 * 1024, "ztest-sweep", false)?;
        let prepared = prepare(fs, operation)?;
        fs::rename(&active, &template)?;
        let trial = |cut: u64, name: &str| -> Result<(bool, Option<u64>)> {
            let root = phase.join(name);
            fs::create_dir(&root)?;
            fs::create_dir(&active)?;
            for (image, original) in images.iter().zip(&originals) {
                fs::copy(original, image)?;
            }
            let outcome = exercise_prepared(
                &images,
                &root,
                0,
                operation,
                cut,
                &prepared,
                Some(prepared.clock_seconds),
            )
            .with_context(|| format!("sweep {operation:?} cut={cut}, images={active:?}"))?;
            verify_clean(&outcome.fs)?;
            drop(outcome.fs);
            // Reset the entire trial directory, including backend caches.
            fs::remove_dir_all(&active)?;
            Ok((outcome.interrupted, outcome.boundaries))
        };
        // Paged checkpoints may take a different number of writes depending
        // on batching and tree layout. Count multiple complete executions,
        // cover their maximum, then probe the next boundary. A short complete
        // execution is not a crash and must not count as covered.
        let mut count = 0;
        for sample in 0..3 {
            let (_, measured) = trial(u64::MAX, &format!("baseline-{sample}"))?;
            count = count.max(measured.context("baseline did not synchronize")?);
        }
        ensure!(count > 0, "transaction had no mutating I/O");
        let mut cut = 0;
        loop {
            ensure!(
                count <= max_boundaries,
                "{operation:?}: {count} boundaries exceeds configured limit {max_boundaries}"
            );
            if cut < count {
                let mut reached = false;
                for attempt in 0..8 {
                    let (interrupted, measured) = trial(cut, &format!("cut-{cut:05}-{attempt}"))?;
                    if interrupted {
                        reached = true;
                        total += 1;
                        break;
                    }
                    ensure!(
                        measured.is_some_and(|n| n <= cut),
                        "missed reachable boundary {cut}"
                    );
                }
                ensure!(reached, "{operation:?}: boundary {cut} observed in a baseline but not reached in eight attempts");
                cut += 1;
                continue;
            }
            let mut extended = false;
            for sample in 0..3 {
                let (interrupted, measured) = trial(cut, &format!("end-{cut:05}-{sample}"))?;
                if interrupted {
                    total += 1;
                    cut += 1;
                    count = cut;
                    extended = true;
                    break;
                }
                ensure!(
                    measured.is_some_and(|n| n <= cut),
                    "missed reachable end boundary"
                );
            }
            if !extended {
                break;
            }
        }
        fs::remove_dir_all(&template)?;
        eprintln!("ztest sweep: {operation:?}: {count} cut points passed");
    }
    println!("ztest sweep: {total} observed cuts, paged={paged}");
    Ok(())
}
