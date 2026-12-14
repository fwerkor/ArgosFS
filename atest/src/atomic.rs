//! Crash consistency of mutable namespace transactions. A rename replacing
//! an existing destination or an unlink has precisely two legal pre-sync
//! states; once sync returns the new state is mandatory.
use crate::certified::{self, verify_clean};
use crate::fault::{FaultBackend, FaultConfig, FaultStats, RecoveryFault};
use anyhow::{ensure, Context, Result};
use argosfs::storage::backend::StorageBackend;
use argosfs::{ArgosError, Volume};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
const SNAP: &str = "atomic-snapshot";
const GROW_BYTES: u64 = 16 * 1024 * 1024;
const NEW_MEMBER: &str = "disk-new.img";

fn extra_member(images: &[PathBuf]) -> PathBuf {
    images[0].with_file_name(NEW_MEMBER)
}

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
    Exchange,
    Punch,
    SnapshotDelete,
    Rollback,
    Collect,
    Convert,
    SnapshotCreate,
    Layout,
    AddMember,
    RemoveMember,
    GrowMember,
}

impl Mutation {
    pub const ALL: [Self; 19] = [
        Self::Rename,
        Self::Delete,
        Self::Overwrite,
        Self::Range,
        Self::Truncate,
        Self::Link,
        Self::Quota,
        Self::Xattr,
        Self::Exchange,
        Self::Punch,
        Self::SnapshotDelete,
        Self::Rollback,
        Self::Collect,
        Self::Convert,
        Self::SnapshotCreate,
        Self::Layout,
        Self::AddMember,
        Self::RemoveMember,
        Self::GrowMember,
    ];

    fn topology(self) -> bool {
        matches!(
            self,
            Self::Layout | Self::AddMember | Self::RemoveMember | Self::GrowMember
        )
    }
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
    #[serde(default)]
    media_seed: Option<u64>,
    events: PathBuf,
    synced: PathBuf,
}

pub fn worker(config: MutationConfig) -> Result<()> {
    if let Some(seconds) = config.clock_seconds {
        argosfs::util::set_atest_clock(seconds);
    }
    let stats = Arc::new(FaultStats::default());
    let fault_config = config
        .media_seed
        .map(|seed| FaultConfig {
            seed,
            read_error: 0.05,
            write_error: 0.05,
            metadata_write_fault_scale: 1.0,
            reorder_pending: true,
            ..FaultConfig::default()
        })
        .unwrap_or_default();
    let backend = Arc::new(
        FaultBackend::new(
            fault_config,
            stats.clone(),
            Some(File::create(&config.events)?),
        )
        .with_deferred_boundary(RecoveryFault {
            after_io: config.cut,
            mutations_only: true,
            eio: config.eio,
        }),
    );
    let handle = backend.clone();
    let fs = certified::open_with_backend(&config.images, move |inner| {
        handle.set_inner(inner);
        handle.clone() as Arc<dyn StorageBackend>
    })?;
    backend.enable_boundary();
    if config.media_seed.is_some() {
        backend.arm();
    }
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
            WorkerAction::Namespace(Mutation::Exchange) => fs.exchange_paths(SOURCE, TARGET)?,
            WorkerAction::Namespace(Mutation::Punch) => {
                let ino = fs.resolve_path(SOURCE, true)?;
                fs.transact(|p| p.fs.punch_hole("live", ino, 4093, 8197, &p.layout))?;
            }
            WorkerAction::Namespace(Mutation::SnapshotCreate) => {
                fs.transact(|p| p.fs.fork_view("live", SNAP, false).map(|_| ()))?
            }
            WorkerAction::Namespace(Mutation::Layout) => {
                let (k, m) = fs.inspect(|p| Ok((p.layout.data_shards, p.layout.parity_shards)))?;
                let (k, m) = alternate_layout(k, m)?;
                certified::reshape(&fs, k, m)?;
            }
            WorkerAction::Namespace(Mutation::AddMember) => fs.transact(|p| {
                p.reconfigure_mounted(
                    &[extra_member(&config.images)],
                    &[],
                    (p.layout.data_shards + 1) as u32,
                    p.layout.parity_shards as u32,
                )
            })?,
            WorkerAction::Namespace(Mutation::RemoveMember) => fs.transact(|p| {
                let disk = p
                    .layout
                    .devices
                    .last()
                    .cloned()
                    .ok_or_else(|| ArgosError::Invalid("missing member".into()))?;
                p.reconfigure_mounted(
                    &[],
                    &[disk],
                    (p.layout.data_shards - 1) as u32,
                    p.layout.parity_shards as u32,
                )
            })?,
            WorkerAction::Namespace(Mutation::GrowMember) => {
                fs.transact(|p| p.grow_members_mounted().map(|_| ()))?;
            }
            WorkerAction::Namespace(Mutation::SnapshotDelete) => {
                fs.transact(|p| p.fs.delete_view(SNAP))?
            }
            WorkerAction::Namespace(Mutation::Rollback) => {
                fs.transact(|p| p.fs.rollback("live", SNAP))?
            }
            WorkerAction::Namespace(Mutation::Collect) => certified::collect(&fs)?,
            WorkerAction::Namespace(Mutation::Convert) => fs.transact(|p| {
                let report =
                    p.fs.convert_plaintext(crate::combinations::TEST_KEY, p.layout.clone())?;
                if report.failures != 0 {
                    return Err(ArgosError::Message("conversion reported failures".into()));
                }
                Ok(())
            })?,
            WorkerAction::Reshape { k, m } => {
                certified::reshape(&fs, k, m)?;
            }
            WorkerAction::RebalanceMember { id } => {
                certified::rebalance(&fs, Some(&id), 8)?;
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
        let injected = (config.eio && event_present(&config.events, "recovery_eio")?)
            || (config.media_seed.is_some() && stats.snapshot().injected() > 0);
        if device_failure && injected {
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
        txid: fs.txid(),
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
    let (injected, ack) = run_observed(
        images,
        dir,
        prefix,
        operation,
        Injection {
            cut,
            eio,
            clock_seconds: None,
            media_seed: None,
        },
    )?;
    Ok((injected, ack.map(|a| a.txid)))
}

pub(crate) fn run_media_faults(
    images: &[PathBuf],
    dir: &Path,
    prefix: &str,
    operation: WorkerAction,
    seed: u64,
) -> Result<(bool, Option<u64>)> {
    let (injected, ack) = run_observed(
        images,
        dir,
        prefix,
        operation,
        Injection {
            // Pair stochastic media faults with a bounded deterministic EIO
            // boundary so compact zero-copy block-tree topology updates (~30–50
            // I/Os) still exercise real fault injection on every seed.
            cut: seed % 16,
            eio: true,
            clock_seconds: None,
            media_seed: Some(seed),
        },
    )?;
    ensure!(injected, "media campaign reached no fault");
    Ok((injected, ack.map(|a| a.txid)))
}

struct Injection {
    cut: u64,
    eio: bool,
    clock_seconds: Option<u64>,
    media_seed: Option<u64>,
}

fn run_observed(
    images: &[PathBuf],
    dir: &Path,
    prefix: &str,
    operation: WorkerAction,
    injection: Injection,
) -> Result<(bool, Option<SyncAck>)> {
    let Injection {
        cut,
        eio,
        clock_seconds,
        media_seed,
    } = injection;
    let config = MutationConfig {
        images: images.to_vec(),
        operation: operation.clone(),
        cut,
        eio,
        clock_seconds,
        media_seed,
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
    let injected = if media_seed.is_some() {
        fs::metadata(&config.events)?.len() > 0
    } else {
        event_present(&config.events, kind)?
    };
    let acceptable = if media_seed.is_some() || eio {
        status.success() && (injected || synced.is_some())
    } else {
        (status.success() && synced.is_some() && !injected)
            || (status.signal() == Some(libc::SIGKILL) && injected)
    };
    ensure!(
        acceptable,
        "unexpected mutation exit {status}: {}",
        dir.join(format!("{prefix}.log")).display()
    );
    eprintln!("atest model: {prefix} {operation:?} cut={cut}, eio={eio}, injected={injected}, sync_ack={synced:?}");
    Ok((injected, synced))
}

fn present(fs: &Volume, path: &str) -> Result<Option<(u64, Vec<u8>)>> {
    match fs.resolve_path(path, false) {
        Ok(ino) => Ok(Some((ino, fs.read_file(path, false)?))),
        Err(ArgosError::NotFound(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct Observation {
    fs: Volume,
    interrupted: bool,
    boundaries: Option<u64>,
}

pub fn exercise(
    fs: Volume,
    images: &[PathBuf],
    dir: &Path,
    index: usize,
    operation: Mutation,
    cut: u64,
) -> Result<Volume> {
    Ok(exercise_observed(fs, images, dir, index, operation, cut)?.fs)
}

fn exercise_observed(
    fs: Volume,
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
    layout: (usize, usize, Vec<String>),
    epoch: u64,
    capacities: BTreeMap<String, u64>,
}

fn pool_layout(fs: &Volume) -> argosfs::Result<(usize, usize, Vec<String>)> {
    fs.inspect(|p| {
        Ok((
            p.layout.data_shards,
            p.layout.parity_shards,
            p.layout.devices.clone(),
        ))
    })
}

fn pool_capacities(fs: &Volume) -> argosfs::Result<BTreeMap<String, u64>> {
    fs.inspect(|p| {
        Ok(p.fs
            .capacity_usage()?
            .into_iter()
            .map(|d| (d.disk_id, d.capacity))
            .collect())
    })
}

fn pool_epoch(fs: &Volume) -> argosfs::Result<u64> {
    fs.inspect(|p| Ok(p.metadata_epoch()))
}

fn alternate_layout(k: usize, m: usize) -> argosfs::Result<(usize, usize)> {
    if k > 1 {
        Ok((k - 1, m + 1))
    } else if m > 0 {
        Ok((k + 1, m - 1))
    } else {
        Err(ArgosError::Invalid(
            "layout sweep needs multiple members".into(),
        ))
    }
}

fn prepare(fs: Volume, operation: Mutation) -> Result<Prepared> {
    let mut initial = if matches!(
        operation,
        Mutation::Range | Mutation::Truncate | Mutation::Punch
    ) {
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
    if operation.topology() || matches!(operation, Mutation::SnapshotDelete | Mutation::Rollback) {
        fs.transact(|p| p.fs.fork_view("live", SNAP, false).map(|_| ()))?;
        if matches!(operation, Mutation::Rollback) {
            initial = REPLACEMENT.to_vec();
            fs.write_file(SOURCE, &initial, 0o644)?;
        }
    }
    if matches!(operation, Mutation::Collect) {
        fs.write_file("/atomic-garbage", &payload(), 0o600)?;
        fs.transact(|p| {
            p.fs.fork_view("live", "atomic-garbage-view", false)
                .map(|_| ())
        })?;
        fs.unlink_path("/atomic-garbage")?;
        fs.transact(|p| p.fs.delete_view("atomic-garbage-view"))?;
    }
    if matches!(operation, Mutation::RemoveMember) {
        fs.transact(|p| {
            let mut target = p.layout.clone();
            let disk = target
                .devices
                .pop()
                .ok_or_else(|| ArgosError::Invalid("missing member".into()))?;
            target.data_shards -= 1;
            p.fs.start_evacuation(&disk, target)?;
            for _ in 0..1024 {
                if p.fs.evacuation_step(16)?.complete {
                    return Ok(());
                }
            }
            Err(ArgosError::Conflict("evacuation did not converge".into()))
        })?;
    }
    fs.sync()?;
    let before_txid = fs.txid();
    let layout = pool_layout(&fs)?;
    let epoch = pool_epoch(&fs)?;
    let capacities = pool_capacities(&fs)?;
    let clock_seconds = (argosfs::util::now_f64() as u64).saturating_add(1);
    drop(fs);
    Ok(Prepared {
        initial,
        source,
        target,
        before_txid,
        clock_seconds,
        layout,
        epoch,
        capacities,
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
        Injection {
            cut,
            eio: false,
            clock_seconds,
            media_seed: None,
        },
    )?;
    let synced = ack.map(|a| a.txid);
    let boundaries = ack.map(|a| a.boundaries);
    let mut recovery_images = images.to_vec();
    if matches!(operation, Mutation::AddMember) {
        let added = extra_member(images);
        if argosfs::storage::raw::managed_pool::ManagedPool::initialized_host_candidate(&added) {
            recovery_images.push(added);
        }
    }
    // All available identities must participate in election; never select
    // the old generation simply because it is easier to reopen.
    let fs = certified::open(&recovery_images)?;
    let old_source = Some((source, initial.clone()));
    let old_target = Some((target, OLD.to_vec()));
    let mut new_source = old_source.clone();
    let mut new_target = old_target.clone();
    let mut new_anchor = old_source.clone();
    let mut new_extra = None;
    let mut new_quota = None;
    let mut new_xattr = b"old".to_vec();
    let old_snapshot = (operation.topology()
        || matches!(operation, Mutation::SnapshotDelete | Mutation::Rollback))
    .then(|| NEW.to_vec());
    let mut new_snapshot = old_snapshot.clone();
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
        Mutation::Exchange => {
            new_source = old_target.clone();
            new_target = old_source.clone();
        }
        Mutation::Punch => {
            let mut bytes = initial.clone();
            bytes[4093..4093 + 8197].fill(0);
            new_source = Some((source, bytes));
            new_anchor = new_source.clone();
        }
        Mutation::SnapshotCreate => new_snapshot = Some(NEW.to_vec()),
        Mutation::SnapshotDelete => new_snapshot = None,
        Mutation::Rollback => {
            new_source = Some((source, NEW.to_vec()));
            new_anchor = new_source.clone();
        }
        Mutation::Collect
        | Mutation::Convert
        | Mutation::Layout
        | Mutation::AddMember
        | Mutation::RemoveMember
        | Mutation::GrowMember => {}
    }
    let observe = |fs: &Volume| -> Result<_> {
        Ok((
            present(fs, SOURCE)?,
            present(fs, TARGET)?,
            present(fs, ANCHOR)?,
            present(fs, "/atomic-extra")?,
            fs.directory_quota("/atomic-dir")?.0,
            fs.getxattr_inode(source, "user.atomic")?,
            fs.inspect(|p| match p.fs.view_writable(SNAP) {
                Ok(_) => Ok(Some(p.fs.read_at(SNAP, source, 0, NEW.len())?)),
                Err(ArgosError::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            })?,
        ))
    };
    if matches!(operation, Mutation::Convert) {
        // Conversion is a resumable sweep, not a single atomic transaction.
        // A partially converted graph may reject normal plaintext reads.
        // Complete the durable cursor before evaluating the external oracle.
        // Once acknowledged, every live placement must already be encrypted.
        let encrypted = |fs: &Volume| -> Result<bool> {
            Ok(fs.inspect(|p| {
                let mut cursor = None;
                loop {
                    let (objects, more) = p.fs.objects_page(cursor, 16)?;
                    for object in objects {
                        cursor = Some(object.id);
                        if !object
                            .placement
                            .encoding
                            .stripe_id
                            .starts_with("managed-rs-enc-v1:")
                        {
                            return Ok(false);
                        }
                    }
                    if !more {
                        return Ok(true);
                    }
                }
            })?)
        };
        if synced.is_some() {
            ensure!(encrypted(&fs)?, "acknowledged conversion left plaintext");
        } else {
            fs.transact(|p| {
                let report = match p.fs.active_key_epoch()? {
                    Some(epoch) => p.fs.resume_plaintext_conversion(epoch, p.layout.clone())?,
                    None => {
                        p.fs.convert_plaintext(crate::combinations::TEST_KEY, p.layout.clone())?
                    }
                };
                if report.failures != 0 {
                    return Err(ArgosError::Message("conversion recovery failed".into()));
                }
                Ok(())
            })?;
            ensure!(encrypted(&fs)?, "resumed conversion left plaintext");
        }
        fs.sync()?;
    }

    let found = observe(&fs)?;
    let found_layout = pool_layout(&fs)?;
    let found_epoch = pool_epoch(&fs)?;
    let found_capacities = pool_capacities(&fs)?;
    let mut new_layout = prepared.layout.clone();
    let mut new_capacities = prepared.capacities.clone();
    match operation {
        Mutation::Layout => {
            (new_layout.0, new_layout.1) = alternate_layout(new_layout.0, new_layout.1)?
        }
        Mutation::AddMember => {
            new_layout.0 += 1;
            let id = format!("disk-{:04}", new_layout.2.len());
            new_capacities.insert(id.clone(), prepared.capacities[&new_layout.2[0]]);
            new_layout.2.push(id);
        }
        Mutation::RemoveMember => {
            new_layout.0 -= 1;
            new_capacities.remove(&new_layout.2.pop().context("missing old member")?);
        }
        Mutation::GrowMember => {
            *new_capacities
                .get_mut(&new_layout.2[0])
                .context("missing capacity")? += GROW_BYTES
        }
        _ => {}
    }
    let new_epoch = prepared.epoch + u64::from(operation.topology());
    let before = found_layout == prepared.layout
        && found_epoch == prepared.epoch
        && found_capacities == prepared.capacities
        && found
            == (
                old_source.clone(),
                old_target,
                old_source,
                None,
                None,
                b"old".to_vec(),
                old_snapshot,
            );
    let after = found_layout == new_layout
        && found_epoch == new_epoch
        && found_capacities == new_capacities
        && found
            == (
                new_source,
                new_target,
                new_anchor,
                new_extra,
                new_quota,
                new_xattr,
                new_snapshot,
            );
    ensure!(
        after || (synced.is_none() && before),
        "mixed or rolled-back transaction: {operation:?} cut {cut}, epoch={found_epoch}, layout={found_layout:?}, capacities={found_capacities:?}"
    );
    ensure!(
        fs.txid() >= synced.unwrap_or(before_txid).max(before_txid),
        "durable transaction ID regressed"
    );

    if matches!(operation, Mutation::Collect) && synced.is_some() {
        let audit = fs.inspect(|p| p.fs.audit())?;
        ensure!(
            audit.retired_edges == 0 && audit.retired_placements == 0,
            "acknowledged collection left retired objects"
        );
    }

    // A crash can leave reclaimable allocations, but must not lose any
    // reachable state or leave corrupt structure after repair.
    let scrub = certified::scrub(&fs, true)?;
    ensure!(
        scrub.errors.is_empty() && scrub.unrecoverable_files == 0,
        "mutation recovery scrub: {:?}",
        scrub.errors
    );
    fs.sync()?;
    verify_clean(&fs)?;
    ensure!(
        observe(&fs)? == found
            && pool_layout(&fs)? == found_layout
            && pool_epoch(&fs)? == found_epoch
            && pool_capacities(&fs)? == found_capacities,
        "scrub changed transaction state"
    );
    drop(fs);

    let fs = certified::open(&recovery_images).context("reopen after mutation recovery")?;
    ensure!(
        observe(&fs)? == found
            && pool_layout(&fs)? == found_layout
            && pool_epoch(&fs)? == found_epoch
            && pool_capacities(&fs)? == found_capacities,
        "recovery was not durable"
    );
    if found.6.is_some() {
        fs.transact(|p| p.fs.delete_view(SNAP))?;
    }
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
pub fn sweep(
    dir: &Path,
    max_boundaries: u64,
    operations: &[Mutation],
    format: certified::MetadataFormat,
) -> Result<()> {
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
        let fs = certified::create(&images, config, 128 * 1024 * 1024, "atest-sweep", format)?;
        let prepared = prepare(fs, operation)?;
        if matches!(operation, Mutation::GrowMember) {
            let file = fs::OpenOptions::new().write(true).open(&images[0])?;
            file.set_len(file.metadata()?.len() + GROW_BYTES)?;
            file.sync_all()?;
        }
        fs::rename(&active, &template)?;
        let trial = |cut: u64, name: &str| -> Result<(bool, Option<u64>)> {
            let root = phase.join(name);
            fs::create_dir(&root)?;
            fs::create_dir(&active)?;
            for (image, original) in images.iter().zip(&originals) {
                fs::copy(original, image)?;
            }
            if matches!(operation, Mutation::AddMember) {
                File::create(extra_member(&images))?.set_len(128 * 1024 * 1024)?;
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
        eprintln!("atest sweep: {operation:?}: {count} cut points passed");
    }
    println!("atest sweep: {total} observed certified cuts");
    Ok(())
}
