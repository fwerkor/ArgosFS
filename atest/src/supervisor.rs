//! Supervisor: create a pool, repeatedly kill a workload child, and verify
//! crash recovery plus parity repair from a host-side oracle.

use crate::certified::{self, MetadataFormat};
use crate::fault::{FaultBackend, FaultConfig, FaultStats, RecoveryFault};
use crate::geometry::{Geometry, GeometryMode};
use crate::oracle::Oracle;
use crate::workload::{
    cleanup_unpublished_checked, ensure_dir, remove_tree_checked, verify_oracle, WorkerConfig,
};
use anyhow::{bail, ensure, Context, Result};
use argosfs::storage::backend::StorageBackend;
use argosfs::types::{Compression, ShardLocation, VolumeConfig};
use argosfs::{ArgosError, Volume};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SENTINEL_SIGKILL: i32 = libc::SIGKILL;

#[derive(Clone, Debug, Serialize)]
pub struct RunOutcome {
    pub metadata_format: MetadataFormat,
    pub seed: u64,
    pub geometry: Geometry,
    pub cycles: usize,
    pub elapsed_seconds: f64,
    pub work_dir: PathBuf,
    pub faults: BTreeMap<String, u64>,
    pub total_faults: u64,
    pub recovered: bool,
    pub recovery_interruptions: usize,
    pub recovery_eios: usize,
    /// Committed files retired because the fault model destroyed more shards
    /// than the pool's parity budget could reconstruct.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub expected_loss: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parity_drill: Option<ParityDrillReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ParityDrillReport {
    pub path: String,
    pub disk_id: String,
    pub offset: u64,
    pub damaged_files: u64,
    pub repaired_files: u64,
    pub reconstructed_shards: u64,
    pub unrecoverable_files: u64,
}

#[derive(Clone, Debug)]
pub struct RunConfig {
    pub metadata_format: MetadataFormat,
    pub work_dir: Option<PathBuf>,
    pub keep_work_dir: bool,
    pub cycles: usize,
    pub duration: Option<Duration>,
    pub profile: Option<crate::combinations::Profile>,
    pub seed: u64,
    pub devices: usize,
    pub k: usize,
    pub m: usize,
    pub image_size: u64,
    pub geometry: Option<GeometryMode>,
    pub chunk_size: usize,
    pub threads: usize,
    pub max_file_bytes: usize,
    pub files_per_epoch: usize,
    pub keep_epochs: usize,
    pub kill_after_min: Duration,
    pub kill_after_max: Duration,
    pub min_faults: u64,
    pub parity_drill: bool,
    pub recovery_cuts: usize,
    pub recovery_eios: usize,
    pub allow_expected_loss: bool,
    pub fault: FaultConfig,
}

struct SupervisorRng {
    state: u64,
}

impl SupervisorRng {
    fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    fn between(&mut self, low: Duration, high: Duration) -> Duration {
        let low_ms = low.as_millis() as u64;
        let high_ms = high.as_millis() as u64;
        if high_ms <= low_ms {
            return low;
        }
        let span = high_ms - low_ms + 1;
        Duration::from_millis(low_ms + self.next_u64() % span)
    }
}

pub fn run(config: RunConfig) -> Result<RunOutcome> {
    validate(&config)?;
    let seed = resolve_seed(config.seed);
    let work_dir = match &config.work_dir {
        Some(path) => path.clone(),
        None => std::env::temp_dir().join(format!("argosfs-atest-{seed:016x}")),
    };
    // Never delete a user-supplied directory, even when it is empty.
    // Atomic creation also rejects symlinks and concurrent runs.
    fs::create_dir(&work_dir).with_context(|| {
        format!(
            "create fresh work dir {} (must not exist)",
            work_dir.display()
        )
    })?;
    let work_dir = fs::canonicalize(&work_dir)?;
    eprintln!("atest: seed {seed}, work dir {}", work_dir.display());
    let geometry = match config.geometry {
        Some(mode) => Geometry::generate(seed, mode),
        None => Geometry::uniform(config.k, config.m, config.image_size),
    };
    geometry.validate()?;
    fs::write(
        work_dir.join("geometry.json"),
        serde_json::to_vec_pretty(&geometry)?,
    )?;
    eprintln!("atest: geometry {}", serde_json::to_string(&geometry)?);
    let images = (0..geometry.image_sizes.len())
        .map(|index| work_dir.join(format!("disk{index}.img")))
        .collect::<Vec<_>>();
    let oracle_path = work_dir.join("oracle.json");
    let worker_config_path = work_dir.join("worker.json");

    let mut volume_config = VolumeConfig {
        k: config.k,
        m: config.m,
        chunk_size: config.chunk_size,
        compression: Compression::Lz4,
        compression_level: 0,
        l2_cache_bytes: 0,
        fsname: "argosfs-atest".to_string(),
        ..VolumeConfig::default()
    };
    if let Some(profile) = config.profile {
        profile.configure(&mut volume_config);
    }
    volume_config.k = geometry.k;
    volume_config.m = geometry.m;
    let runtime = certified::Runtime::from_config(&volume_config);
    {
        let fs = certified::create_sized(
            &images,
            volume_config,
            &geometry.image_sizes,
            "argosfs-atest",
            config.metadata_format,
        )
        .context("create certified atest loop pool")?;
        if config
            .profile
            .is_some_and(crate::combinations::Profile::encrypted)
        {
            fs.enable_encryption(crate::combinations::TEST_KEY)?;
        }
        ensure_dir(&fs, "/committed")?;
        ensure_dir(&fs, "/scratch")?;
        fs.sync()?;
    }

    let mut fault = config.fault.clone();
    fault.seed = seed;
    let mut worker_config = WorkerConfig {
        images: images.clone(),
        oracle: oracle_path.clone(),
        fault_log: work_dir.join("cycle-000.faults.jsonl"),
        seed,
        threads: config.threads,
        max_file_bytes: config.max_file_bytes,
        files_per_epoch: config.files_per_epoch,
        keep_epochs: config.keep_epochs,
        fault,
        runtime,
        ready: work_dir.join("worker.ready"),
    };
    Oracle::default().save(&oracle_path)?;

    let executable = std::env::current_exe().context("locate atest executable")?;
    let mut rng = SupervisorRng::new(seed ^ 0x5A5A_1234_DEAD_BEEF);
    let mut cycles_done = 0usize;
    let mut recovery_interruptions = 0;
    let mut recovery_eios = 0;
    let mut expected_loss = Vec::new();
    let mut faults = BTreeMap::<String, u64>::new();
    let started = Instant::now();
    while cycles_done < config.cycles
        || config
            .duration
            .is_some_and(|duration| started.elapsed() < duration)
    {
        let cycle = cycles_done;
        worker_config.fault_log = work_dir.join(format!("cycle-{cycle:03}.faults.jsonl"));
        File::create(&worker_config.fault_log)?;
        worker_config.seed = seed.wrapping_add(cycle as u64);
        worker_config.fault.seed = worker_config.seed;
        if worker_config.ready.exists() {
            fs::remove_file(&worker_config.ready)?;
        }
        fs::write(
            &worker_config_path,
            serde_json::to_vec_pretty(&worker_config)?,
        )?;
        let log_path = work_dir.join(format!("cycle-{cycle:03}.worker.log"));
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let stderr = stdout.try_clone()?;
        let mut child = Command::new(&executable)
            .arg("worker")
            .arg("--config")
            .arg(&worker_config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .with_context(|| format!("spawn atest worker for cycle {cycle}"))?;

        // Do not count a crash during boot as a mounted-workload cycle.
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while !worker_config.ready.exists() {
            if let Some(status) = child.try_wait()? {
                bail!(
                    "cycle {cycle}: worker exited before readiness: {status}; see {}",
                    log_path.display()
                );
            }
            if std::time::Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                bail!(
                    "cycle {cycle}: worker readiness timed out; see {}",
                    log_path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let kill_after = rng.between(config.kill_after_min, config.kill_after_max);
        std::thread::sleep(kill_after);
        child.kill().context("kill atest worker")?;
        let status = child.wait().context("wait for atest worker")?;
        if status.signal() != Some(SENTINEL_SIGKILL) {
            let details = fs::read_to_string(&log_path).unwrap_or_default();
            bail!("cycle {cycle}: worker exited before SIGKILL with {status:?}\n{details}");
        }

        let cuts_before = recovery_interruptions;
        let eios_before = recovery_eios;
        for index in 0..config.recovery_cuts + config.recovery_eios {
            let eio = index >= config.recovery_cuts;
            let mutation = !eio && index % 2 == 1;
            let recovery = RecoveryConfig {
                images: images.clone(),
                oracle: oracle_path.clone(),
                fault_log: work_dir.join(format!("cycle-{cycle:03}.recovery-{index:03}.jsonl")),
                fault: RecoveryFault {
                    // The first cut is during open. The second waits for a
                    // mutating I/O (journal replay, cleanup or scrub).
                    after_io: if mutation {
                        0
                    } else {
                        1 + (index as u64 * 7 % 32)
                    },
                    mutations_only: mutation,
                    eio,
                },
            };
            if run_recovery_attempt(&executable, &work_dir, &recovery, cycle, index)? {
                if eio {
                    recovery_eios += 1;
                } else {
                    recovery_interruptions += 1;
                }
            }
        }
        if config.recovery_cuts > 0 && recovery_interruptions == cuts_before {
            bail!("cycle {cycle}: recovery cuts did not reach an I/O boundary");
        }
        if config.recovery_eios > 0 && recovery_eios == eios_before {
            bail!("cycle {cycle}: recovery EIO did not reach an I/O boundary");
        }
        expected_loss.extend(
            verify_recovery(
                &images,
                &oracle_path,
                &worker_config.fault_log,
                cycle,
                config.allow_expected_loss,
            )
            .with_context(|| format!("cycle {cycle} recovery verification"))?,
        );
        for (kind, count) in summarize_faults(&worker_config.fault_log)? {
            *faults.entry(kind).or_default() += count;
        }
        cycles_done += 1;
        eprintln!(
            "atest: cycle {cycle} killed after {} ms, recovered and verified",
            kill_after.as_millis()
        );
    }

    let total_faults: u64 = faults.values().sum();
    if total_faults < config.min_faults {
        bail!(
            "only {total_faults} faults injected, below --min-faults {}; raise rates or run longer",
            config.min_faults
        );
    }

    let parity_drill = if config.parity_drill {
        run_parity_drill(&images, &oracle_path)?
    } else {
        None
    };

    let outcome = RunOutcome {
        metadata_format: config.metadata_format,
        seed,
        geometry,
        cycles: cycles_done,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        work_dir: work_dir.clone(),
        faults,
        total_faults,
        recovered: true,
        recovery_interruptions,
        recovery_eios,
        expected_loss,
        parity_drill,
    };
    if !config.keep_work_dir {
        let _ = fs::remove_dir_all(&work_dir);
    }
    Ok(outcome)
}

/// Whole-file commits go through the atomic-replacement API, which is capped
/// at 4 MiB.  Reject a larger workload up front instead of failing the first
/// worker after it has already created its pool.
fn validate_max_file_bytes(max_file_bytes: usize) -> Result<()> {
    const ATOMIC_REPLACE_LIMIT_BYTES: usize = 4 * 1024 * 1024;
    if max_file_bytes > ATOMIC_REPLACE_LIMIT_BYTES {
        bail!(
            "--max-file-bytes {max_file_bytes} exceeds the {ATOMIC_REPLACE_LIMIT_BYTES}-byte atomic replacement limit"
        );
    }
    Ok(())
}

fn validate(config: &RunConfig) -> Result<()> {
    if config.recovery_cuts > 64 || config.recovery_eios > 64 {
        bail!("at most 64 recovery cuts and 64 recovery EIO attempts per cycle");
    }
    let shards = config.k.checked_add(config.m).context("k+m overflow")?;
    if config.devices != shards {
        bail!("--devices {} must equal k+m {}", config.devices, shards);
    }
    if config.k == 0 {
        bail!("--k must be positive");
    }
    if config.cycles == 0 {
        bail!("--cycles must be at least 1");
    }
    if config.kill_after_min > config.kill_after_max {
        bail!("--kill-after-ms-min must not exceed --kill-after-ms-max");
    }
    if config.files_per_epoch == 0 || config.max_file_bytes == 0 || config.keep_epochs == 0 {
        bail!("file count, maximum file size and retained epochs must be positive");
    }
    validate_max_file_bytes(config.max_file_bytes)?;
    if config.parity_drill && config.m == 0 {
        bail!("parity drill requires m > 0; use --no-parity-drill for a parity-free layout");
    }
    if config.threads == 0 {
        bail!("--threads must be at least 1");
    }
    Ok(())
}

/// Open a writable recovery mount and remove disposable state.
///
/// The first writable open after a crash can be fenced by its own cleanup
/// transaction when the injected fault left the journal at a durability
/// boundary: the commit needs a metadata quorum, fails, and fences the mount.
/// That fence is in-memory only. Reopening performs recovery again, clears the
/// transient fence, and lets the cleanup finish; the same thing happens when a
/// service restarts a fenced mount. Only a fence that survives repeated
/// recovery is a hard failure; unrelated errors fail immediately.
#[derive(Debug, Serialize, Deserialize)]
pub struct RecoveryConfig {
    images: Vec<PathBuf>,
    oracle: PathBuf,
    fault_log: PathBuf,
    fault: RecoveryFault,
}

pub fn run_recovery_worker(config: RecoveryConfig) -> Result<()> {
    let log = File::create(&config.fault_log)?;
    let fault = Arc::new(
        FaultBackend::new(
            FaultConfig::default(),
            Arc::new(FaultStats::default()),
            Some(log),
        )
        .with_recovery_fault(config.fault),
    );
    // The normal stochastic fault stream remains disarmed; only the
    // selected one-shot boundary fault is active, including during open.
    let fs = certified::open_with_backend(&config.images, move |inner| {
        fault.set_inner(inner);
        fault.clone() as Arc<dyn StorageBackend>
    })?;
    let oracle = Oracle::load(&config.oracle)?;
    discard_disposable_state(&fs, &oracle)?;
    // Do not retire committed data here. The final clean recovery classifies
    // all remaining damage against the original durable oracle.
    certified::collect(&fs)?;
    certified::scrub(&fs, true)?;
    fs.sync()?;
    Ok(())
}

fn run_recovery_attempt(
    executable: &Path,
    dir: &Path,
    config: &RecoveryConfig,
    cycle: usize,
    index: usize,
) -> Result<bool> {
    let prefix = format!("cycle-{cycle:03}.recovery-{index:03}");
    let config_path = dir.join(format!("{prefix}.config.json"));
    fs::write(&config_path, serde_json::to_vec_pretty(config)?)?;
    let log = File::create(dir.join(format!("{prefix}.worker.log")))?;
    let mut child = Command::new(executable)
        .arg("recovery-worker")
        .arg("--config")
        .arg(config_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!("{prefix}: recovery worker timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let events = fs::read_to_string(&config.fault_log)?;
    let kind = if config.fault.eio {
        "recovery_eio"
    } else {
        "recovery_cut"
    };
    let injected = events.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v["kind"].as_str().map(str::to_owned))
            .is_some_and(|value| value == kind)
    });
    if config.fault.eio {
        // A single reported EIO can legitimately prevent mount. Panics,
        // unrelated signals, and failures before injection are not accepted.
        if status.success() || (injected && status.code() == Some(1)) {
            return Ok(injected);
        }
    } else if injected && status.signal() == Some(SENTINEL_SIGKILL) {
        return Ok(true);
    } else if !injected && status.success() {
        return Ok(false);
    }
    bail!("{prefix}: unexpected recovery exit {status}, injected={injected}");
}

fn open_and_clean_recovered_pool(
    images: &[PathBuf],
    oracle: &Oracle,
    cycle: usize,
) -> Result<Volume> {
    with_cleanup_retries(
        3,
        |attempt| {
            let fs = certified::open(images).with_context(|| {
                format!("open pool after cycle {cycle} crash (attempt {attempt})")
            })?;
            certified::verify_structure(&fs)
                .with_context(|| format!("cycle {cycle}: recovered namespace before cleanup"))?;
            Ok(fs)
        },
        |fs| {
            discard_disposable_state(fs, oracle)
                .with_context(|| format!("cycle {cycle}: discard disposable state"))
        },
    )
}

fn with_cleanup_retries<T>(
    attempts: usize,
    mut open: impl FnMut(usize) -> Result<T>,
    mut clean: impl FnMut(&T) -> Result<()>,
) -> Result<T> {
    for attempt in 1..=attempts {
        let value = open(attempt)?;
        match clean(&value) {
            Ok(()) => return Ok(value),
            Err(err) if attempt < attempts && is_recoverable_cleanup_error(&err) => {
                eprintln!(
                    "atest: disposable-state cleanup attempt {attempt}/{attempts} failed: {err:#}"
                );
            }
            Err(err) => return Err(err),
        }
    }
    bail!("cleanup retries require at least one attempt")
}

fn is_recoverable_cleanup_error(err: &anyhow::Error) -> bool {
    match err.downcast_ref::<ArgosError>() {
        Some(
            ArgosError::ReadonlyRequired(_)
            | ArgosError::QuorumUnavailable { .. }
            | ArgosError::RetryableQuorumUnavailable { .. }
            | ArgosError::IndeterminateCommit(_),
        ) => true,
        // A crash can leave a newer, unquorate checkpoint whose rollover is
        // refused by the metadata guard.  The first writable open may have
        // already replayed the journal and advanced the checkpoint state;
        // reopening makes the same cleanup safe.  Retry only this rollover
        // refusal, not every metadata conflict.
        Some(ArgosError::Conflict(message)) => message.starts_with("refusing journal rollover:"),
        _ => false,
    }
}

fn verify_recovery(
    images: &[PathBuf],
    oracle_path: &Path,
    fault_log: &Path,
    cycle: usize,
    allow_expected_loss: bool,
) -> Result<Vec<String>> {
    let mut oracle = Oracle::load(oracle_path)?;
    if oracle.all_files().next().is_none() {
        bail!("cycle {cycle}: empty durability oracle");
    }
    // Scratch and unpublished epochs are disposable by design: a crash may
    // leave a partial epoch, and scratch mutations may legitimately fail under
    // injected faults. Remove them before scrubbing so an unrecoverable
    // scratch file is not mistaken for durable data loss. The worker performs
    // the same cleanup before it starts.
    let fs = open_and_clean_recovered_pool(images, &oracle, cycle)?;
    certified::verify_structure(&fs)?;
    let mut oracle_objects = BTreeMap::<u64, BTreeSet<String>>::new();
    for (path, _) in oracle.all_files() {
        let ino = fs
            .resolve_path(path, true)
            .with_context(|| format!("resolve committed path {path}"))?;
        let size = fs.attr_inode(ino)?.size;
        let block_size = fs.inspect(|p| Ok(p.fs.block_size()))?;
        for offset in (0..size).step_by(block_size as usize) {
            if let Some(object) = fs.file_object(ino, offset)? {
                oracle_objects
                    .entry(object.id)
                    .or_default()
                    .insert(path.clone());
            }
        }
    }
    certified::collect(&fs)?;
    let report =
        certified::scrub(&fs, true).with_context(|| format!("scrub after cycle {cycle} crash"))?;
    let classification = classify_scrub_failures(&fs, &oracle_objects, fault_log, &report)
        .with_context(|| {
            format!("cycle {cycle}: classify scrub failures against physical fault evidence")
        })?;
    if !classification.unexpected.is_empty() {
        bail!(
            "cycle {cycle}: scrub reported unexpected damage:\n{}",
            classification.unexpected.join("\n")
        );
    }
    // The fault model knowingly destroyed more shards than parity can rebuild.
    // Retire those paths from the pool and from the durability oracle so later
    // cycles do not keep rediscovering a loss that was already explained.
    let expected_loss = classification.expected_loss_paths;
    if !expected_loss.is_empty() {
        if !allow_expected_loss {
            bail!("cycle {cycle}: possible over-budget damage to committed files (strict oracle): {expected_loss:?}");
        }
        for path in &expected_loss {
            fs.unlink_path(path)
                .with_context(|| format!("retire expected-loss file {path}"))?;
            for files in oracle.epochs.values_mut() {
                files.remove(path);
            }
        }
        fs.sync()
            .context("sync after retiring expected-loss files")?;
        oracle
            .save(oracle_path)
            .context("save oracle after retiring expected-loss files")?;
    }
    let failures = verify_oracle(&fs, &oracle);
    if !failures.is_empty() {
        bail!(
            "cycle {cycle}: {} committed path(s) failed verification:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    certified::collect(&fs)?;
    fs.sync()?;
    drop(fs);
    let reopened = certified::open(images).context("reopen recovered pool read-only")?;
    certified::verify_clean(&reopened)?;
    let failures = verify_oracle(&reopened, &oracle);
    if !failures.is_empty() {
        bail!("cycle {cycle}: persisted repair/oracle verification failed: {failures:#?}");
    }
    Ok(expected_loss)
}

/// Remove scratch files and committed epochs that the durable oracle does not
/// name. They are allowed to be absent, partial, or damaged after a crash, so
/// leaving them in the pool makes scrub report damage that no caller ever
/// promised to keep.
fn discard_disposable_state(fs: &Volume, oracle: &Oracle) -> Result<()> {
    cleanup_unpublished_checked(fs, oracle).context("remove unpublished epochs")?;
    remove_tree_checked(fs, "/scratch").context("remove /scratch")?;
    fs.sync().context("sync after disposable-state cleanup")?;
    match fs.attr_path("/scratch", false) {
        Ok(_) => bail!("/scratch still exists after disposable-state cleanup"),
        Err(ArgosError::NotFound(_)) => {}
        Err(err) => return Err(err).context("check /scratch after disposable-state cleanup"),
    }
    let committed = fs
        .resolve_path("/committed", true)
        .context("resolve /committed during disposable-state cleanup")?;
    for (name, _) in fs
        .readdir(committed)
        .context("read /committed during disposable-state cleanup")?
    {
        let name = String::from_utf8(name)?;
        let Some(epoch) = name
            .strip_prefix("epoch-")
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        if !oracle.epochs.contains_key(&epoch) {
            bail!(
                "/committed/{} still exists after disposable-state cleanup",
                name
            );
        }
    }
    Ok(())
}

/// Fault kinds that definitely leave a shard damaged or stale. Transient read
/// errors, read-side bit flips, and indeterminate EIO-after-write events are
/// excluded: they may be retried or may have committed correctly, so counting
/// them could hide a real recovery bug behind the expected-loss exemption.
const DESTRUCTIVE_FAULT_KINDS: &[&str] = &[
    "durable_bit_rot",
    "write_bit_rot",
    "torn_write",
    "lost_write",
];

#[derive(Debug)]
struct DestructiveFault {
    device: String,
    offset: u64,
}

fn read_destructive_faults(path: &Path) -> Result<Vec<DestructiveFault>> {
    let text =
        fs::read_to_string(path).with_context(|| format!("read fault log {}", path.display()))?;
    let mut faults = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            // A SIGKILL can leave a partial trailing line.
            continue;
        };
        let Some(kind) = value.get("kind").and_then(|value| value.as_str()) else {
            continue;
        };
        if !DESTRUCTIVE_FAULT_KINDS.contains(&kind) {
            continue;
        }
        let Some(device) = value.get("device").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(offset) = value.get("offset").and_then(|value| value.as_u64()) else {
            continue;
        };
        faults.push(DestructiveFault {
            device: device.to_string(),
            offset,
        });
    }
    Ok(faults)
}

/// Match actual checksum-failing extents to logged destructive faults.
fn evidence_damaged_slots(
    block: &argosfs::types::FileBlock,
    devices: &BTreeMap<String, PathBuf>,
    faults: &[DestructiveFault],
) -> Result<BTreeSet<usize>> {
    let mut damaged = BTreeSet::new();
    for shard in &block.shards {
        let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
            bail!("non-physical shard in certified placement");
        };
        let end = extent
            .offset
            .checked_add(extent.length)
            .context("extent overflow")?;
        if !faults.iter().any(|fault| {
            fault.device == extent.disk_id && fault.offset >= extent.offset && fault.offset < end
        }) {
            continue;
        }
        let path = devices
            .get(&extent.disk_id)
            .context("missing physical member")?;
        let file = File::open(path)?;
        let mut bytes = vec![0; shard.size];
        if file.read_exact_at(&mut bytes, extent.offset).is_err()
            || argosfs::util::digest_hex(&bytes) != shard.sha256
        {
            damaged.insert(shard.slot);
        }
    }
    Ok(damaged)
}

#[derive(Debug, Default)]
struct ScrubClassification {
    /// Damage that is not explained by faults exceeding the parity budget.
    unexpected: Vec<String>,
    /// Committed files that must be retired because the fault model destroyed
    /// more shards than the pool's redundancy can reconstruct.
    expected_loss_paths: Vec<String>,
}

/// Drop scrub failures that are an expected consequence of the injected fault
/// model. An unrecoverable committed stripe is expected when more than `m`
/// distinct shards in it received destructive faults; with at most `m` damaged
/// shards, erasure coding should still have reconstructed it.
fn classify_scrub_failures(
    fs: &Volume,
    oracle_objects: &BTreeMap<u64, BTreeSet<String>>,
    fault_log: &Path,
    report: &certified::ScrubReport,
) -> Result<ScrubClassification> {
    ensure!(
        report.unrecoverable_files == report.failures.len()
            && report.errors.len() == report.failures.len(),
        "inconsistent scrub report"
    );
    if report.failures.is_empty() {
        return Ok(ScrubClassification::default());
    }
    let faults = read_destructive_faults(fault_log)?;
    let devices = fs
        .inspect(|p| p.member_devices())?
        .into_iter()
        .map(|d| (d.device_id, d.path))
        .collect::<BTreeMap<_, _>>();
    let mut classification = ScrubClassification::default();
    let mut expected_loss = BTreeSet::new();
    let mut cursor = None;
    let mut objects = BTreeMap::new();
    let failed = report
        .failures
        .iter()
        .map(|f| f.object)
        .collect::<BTreeSet<_>>();
    loop {
        let (page, more) = fs.inspect(|p| p.fs.objects_page(cursor, 64))?;
        for object in page {
            cursor = Some(object.id);
            if failed.contains(&object.id) {
                objects.insert(object.id, object);
            }
        }
        if !more {
            break;
        }
    }
    for failure in &report.failures {
        let message = format!("object {}: {}", failure.object, failure.error);
        let Some(paths) = oracle_objects.get(&failure.object) else {
            classification.unexpected.push(message);
            continue;
        };
        let Some(object) = objects.get(&failure.object) else {
            classification
                .unexpected
                .push(format!("{message} (missing object)"));
            continue;
        };
        let block = &object.placement.encoding;
        let (_, m) = block
            .layout_id
            .strip_prefix("managed-rs-v1:")
            .and_then(|s| s.split_once(':'))
            .context("invalid certified stripe layout")?;
        let m: usize = m.parse()?;
        let damaged = evidence_damaged_slots(block, &devices, &faults)?;
        if damaged.len() > m {
            expected_loss.extend(paths.iter().cloned());
        } else {
            classification.unexpected.push(format!(
                "{message} ({} fault-evidenced bad shards, m={m})",
                damaged.len()
            ));
        }
    }
    classification.expected_loss_paths = expected_loss.into_iter().collect();
    Ok(classification)
}

/// Deterministic end-to-end parity check after the random cycles.
///
/// Random bit rot can miss the data extents on a short run. This drill picks a
/// committed file's data shard, damages it in the backing image, and requires
/// scrub to detect, reconstruct from parity, and keep the oracle intact.
fn run_parity_drill(images: &[PathBuf], oracle_path: &Path) -> Result<Option<ParityDrillReport>> {
    let (path, disk_id, disk_path, offset, length) = {
        let fs = certified::open(images).context("open pool for parity drill")?;
        let oracle = Oracle::load(oracle_path)?;
        if oracle.all_files().next().is_none() {
            return Ok(None);
        }
        let devices = fs
            .inspect(|p| p.member_devices())?
            .into_iter()
            .map(|d| (d.device_id, d.path))
            .collect::<BTreeMap<_, _>>();
        let mut candidate = None;
        'paths: for (path, _) in oracle.all_files() {
            let ino = fs.resolve_path(path, true)?;
            for block in certified::blocks(&fs, ino)? {
                let Some((k, m)) = block
                    .layout_id
                    .strip_prefix("managed-rs-v1:")
                    .and_then(|s| s.split_once(':'))
                else {
                    bail!("invalid physical stripe geometry");
                };
                let (k, m): (usize, usize) = (k.parse()?, m.parse()?);
                if m == 0 {
                    continue;
                }
                for shard in &block.shards {
                    if shard.slot >= k {
                        continue;
                    }
                    let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                        continue;
                    };
                    if extent.length == 0 || shard.size == 0 {
                        continue;
                    }
                    let disk_path = fs::canonicalize(
                        devices
                            .get(&extent.disk_id)
                            .context("missing member path")?,
                    )?;
                    if !images.contains(&disk_path) {
                        bail!(
                            "parity drill selected path outside the test pool: {}",
                            disk_path.display()
                        );
                    }
                    candidate = Some((
                        path.clone(),
                        extent.disk_id.clone(),
                        disk_path,
                        extent.offset,
                        extent.length.min(shard.size as u64),
                    ));
                    break 'paths;
                }
            }
        }
        let Some(candidate) = candidate else {
            return Err(anyhow::anyhow!(
                "parity drill could not find a committed data shard"
            ));
        };
        candidate
    };

    let payload_len = length.min(4096) as usize;
    let mut payload = vec![0u8; payload_len];
    let damage_offset = offset + (length.saturating_sub(payload.len() as u64)) / 2;
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk_path)
            .with_context(|| format!("open backing image {}", disk_path.display()))?;
        file.read_exact_at(&mut payload, damage_offset)?;
        payload[0] ^= 1;
        file.write_all_at(&payload, damage_offset)
            .with_context(|| {
                format!(
                    "damage raw shard at {damage_offset} on {}",
                    disk_path.display()
                )
            })?;
        file.sync_all()?;
    }

    let fs = certified::open(images).context("reopen pool for parity drill")?;
    let report = certified::scrub(&fs, true).context("scrub after parity drill damage")?;
    if report.damaged == 0 || report.repaired == 0 {
        bail!(
            "parity drill damage was not detected and repaired: damaged={} repaired={} errors={:#?}",
            report.damaged,
            report.repaired,
            report.errors
        );
    }
    if report.unrecoverable_files != 0 || !report.errors.is_empty() {
        bail!(
            "parity drill made {} file(s) unrecoverable: {:#?}",
            report.unrecoverable_files,
            report.errors
        );
    }
    let oracle = Oracle::load(oracle_path)?;
    let failures = verify_oracle(&fs, &oracle);
    if !failures.is_empty() {
        bail!(
            "parity drill left {} oracle path(s) damaged:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    certified::collect(&fs)?;
    fs.sync()?;
    drop(fs);
    let reopened = certified::open(images).context("reopen parity-repaired pool")?;
    certified::verify_clean(&reopened).context("parity repair did not persist")?;
    let failures = verify_oracle(&reopened, &oracle);
    if !failures.is_empty() {
        bail!("persisted parity repair violated oracle: {failures:#?}");
    }
    Ok(Some(ParityDrillReport {
        path,
        disk_id,
        offset: damage_offset,
        damaged_files: report.damaged as u64,
        repaired_files: report.repaired as u64,
        reconstructed_shards: report.repaired as u64,
        unrecoverable_files: report.unrecoverable_files as u64,
    }))
}

fn summarize_faults(path: &Path) -> Result<BTreeMap<String, u64>> {
    let text = fs::read_to_string(path)?;
    let mut counts = BTreeMap::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            // A SIGKILL can leave a partial trailing line.
            continue;
        };
        if let Some(kind) = value.get("kind").and_then(|kind| kind.as_str()) {
            if kind == "dropped_pending" {
                continue;
            }
            *counts.entry(kind.to_string()).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

/// Resolve a CLI seed: zero asks for a fresh random seed, matching the
/// per-run seed that OpenZFS ztest prints for replay.
pub fn resolve_seed(seed: u64) -> u64 {
    if seed == 0 {
        entropy_seed().max(1)
    } else {
        seed
    }
}

fn entropy_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::FileRecord;
    use argosfs::types::ShardLocation;

    /// Omitting --seed must give a fresh run, never replay an implicit seed 1.
    #[test]
    fn zero_seed_resolves_to_a_random_seed() {
        assert_eq!(resolve_seed(42), 42);
        assert_ne!(resolve_seed(0), 0);
    }

    /// A whole-file commit cannot exceed the atomic replacement limit.
    #[test]
    fn max_file_bytes_stops_at_the_atomic_replacement_limit() {
        assert!(validate_max_file_bytes(4 * 1024 * 1024).is_ok());
        assert!(validate_max_file_bytes(4 * 1024 * 1024 + 1).is_err());
    }

    /// A damaged scratch file must not be reported as durable data loss. Only
    /// the host-side oracle names data that recovery promises to preserve.
    #[test]
    fn damaged_scratch_does_not_fail_recovery() {
        let temp = tempfile::TempDir::new().unwrap();
        let images = (0..4)
            .map(|index| temp.path().join(format!("disk{index}.img")))
            .collect::<Vec<_>>();
        let oracle_path = temp.path().join("oracle.json");
        let committed = vec![0x5Au8; 8192];
        let scratch = vec![0xA5u8; 8192];
        let mut extents = Vec::new();
        {
            let fs = certified::create(
                &images,
                VolumeConfig {
                    k: 2,
                    m: 2,
                    chunk_size: 4096,
                    compression: Compression::None,
                    fsname: "argosfs-atest-unit".to_string(),
                    ..VolumeConfig::default()
                },
                32 * 1024 * 1024,
                "argosfs-atest-unit",
                MetadataFormat::BlockTree,
            )
            .unwrap();
            ensure_dir(&fs, "/committed").unwrap();
            ensure_dir(&fs, "/scratch").unwrap();
            fs.write_file("/committed/keep.bin", &committed, 0o644)
                .unwrap();
            fs.write_file("/scratch/bad.bin", &scratch, 0o644).unwrap();
            fs.sync().unwrap();

            let mut oracle = Oracle::default();
            oracle.epochs.insert(
                1,
                BTreeMap::from([(
                    "/committed/keep.bin".to_string(),
                    FileRecord::for_bytes(&committed),
                )]),
            );
            oracle.save(&oracle_path).unwrap();

            let ino = fs.resolve_path("/scratch/bad.bin", true).unwrap();
            let block = fs.file_block(ino, 0).unwrap().unwrap();
            let devices = fs
                .inspect(|p| p.member_devices())
                .unwrap()
                .into_iter()
                .map(|d| (d.device_id, d.path))
                .collect::<BTreeMap<_, _>>();
            for shard in block.shards.iter().take(3) {
                let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                    panic!("scratch shard is not a raw extent");
                };
                extents.push((devices[&extent.disk_id].clone(), extent.offset));
            }
        }
        assert_eq!(extents.len(), 3);
        for (path, offset) in extents {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut byte = [0u8; 1];
            file.read_exact_at(&mut byte, offset).unwrap();
            byte[0] ^= 0xFF;
            file.write_all_at(&byte, offset).unwrap();
            file.sync_all().unwrap();
        }

        verify_recovery(
            &images,
            &oracle_path,
            &temp.path().join("cycle-000.faults.jsonl"),
            0,
            false,
        )
        .expect("damaged scratch file must not fail committed-data recovery");
    }

    /// A committed stripe with more than `m` destructively faulted shards is
    /// expected data loss under the fault model. At `m` or fewer it is a real
    /// failure, because parity should still have reconstructed it.
    #[test]
    fn fault_budget_exceeded_is_expected_loss() {
        let temp = tempfile::TempDir::new().unwrap();
        let images = (0..4)
            .map(|index| temp.path().join(format!("disk{index}.img")))
            .collect::<Vec<_>>();
        let oracle_path = temp.path().join("oracle.json");
        let fault_log = temp.path().join("cycle-000.faults.jsonl");
        let committed = vec![0x5Au8; 8192];
        let fs = certified::create(
            &images,
            VolumeConfig {
                k: 2,
                m: 2,
                chunk_size: 4096,
                compression: Compression::None,
                fsname: "argosfs-atest-unit".to_string(),
                ..VolumeConfig::default()
            },
            32 * 1024 * 1024,
            "argosfs-atest-unit",
            MetadataFormat::BlockTree,
        )
        .unwrap();
        ensure_dir(&fs, "/committed").unwrap();
        fs.write_file("/committed/keep.bin", &committed, 0o644)
            .unwrap();
        fs.sync().unwrap();

        let mut oracle = Oracle::default();
        oracle.epochs.insert(
            1,
            BTreeMap::from([(
                "/committed/keep.bin".to_string(),
                FileRecord::for_bytes(&committed),
            )]),
        );
        oracle.save(&oracle_path).unwrap();

        let ino = fs.resolve_path("/committed/keep.bin", true).unwrap();
        let object = fs.file_object(ino, 0).unwrap().unwrap();
        let devices = fs
            .inspect(|p| p.member_devices())
            .unwrap()
            .into_iter()
            .map(|d| (d.device_id, d.path))
            .collect::<BTreeMap<_, _>>();
        let shards = object
            .placement
            .encoding
            .shards
            .iter()
            .map(|shard| {
                let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                    panic!("not a physical shard")
                };
                (extent.disk_id.clone(), extent.offset)
            })
            .collect::<Vec<_>>();
        // Real damage is required in addition to the log, even in this unit case.
        for (device, offset) in shards.iter().take(3) {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&devices[device])
                .unwrap();
            let mut byte = [0u8; 1];
            file.read_exact_at(&mut byte, *offset).unwrap();
            byte[0] ^= 0xff;
            file.write_all_at(&byte, *offset).unwrap();
            file.sync_all().unwrap();
        }
        let report = certified::scrub(&fs, false).unwrap();
        assert_eq!(report.failures.len(), 1);
        let write_log = |count: usize| {
            let lines = shards
                .iter()
                .take(count)
                .map(|(device, offset)| {
                    serde_json::json!({
                        "kind": "durable_bit_rot", "device": device, "offset": offset, "bytes": 1
                    })
                    .to_string()
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&fault_log, format!("{lines}\n")).unwrap();
        };
        let oracle_objects = BTreeMap::from([(
            object.id,
            BTreeSet::from(["/committed/keep.bin".to_string()]),
        )]);
        // m + 1 damaged shards: expected loss, not a filesystem failure.
        write_log(3);
        let classification =
            classify_scrub_failures(&fs, &oracle_objects, &fault_log, &report).unwrap();
        assert!(
            classification.unexpected.is_empty(),
            "more than m damaged shards should be expected loss: {:?}",
            classification.unexpected
        );
        assert_eq!(
            classification.expected_loss_paths,
            vec!["/committed/keep.bin".to_string()]
        );

        // m damaged shards: parity should have recovered the stripe.
        write_log(2);
        let classification =
            classify_scrub_failures(&fs, &oracle_objects, &fault_log, &report).unwrap();
        assert!(
            !classification.unexpected.is_empty(),
            "damage within the parity budget must still fail the run"
        );
        assert!(classification.expected_loss_paths.is_empty());
    }

    /// End-to-end: an over-parity committed loss is retired from the pool and
    /// from the oracle instead of failing every subsequent recovery cycle.
    #[test]
    fn expected_loss_retires_committed_file() {
        let temp = tempfile::TempDir::new().unwrap();
        let images = (0..4)
            .map(|index| temp.path().join(format!("disk{index}.img")))
            .collect::<Vec<_>>();
        let oracle_path = temp.path().join("oracle.json");
        let fault_log = temp.path().join("cycle-000.faults.jsonl");
        let committed = vec![0x5Au8; 8192];
        let mut extents = Vec::new();
        {
            let fs = certified::create(
                &images,
                VolumeConfig {
                    k: 2,
                    m: 2,
                    chunk_size: 4096,
                    compression: Compression::None,
                    fsname: "argosfs-atest-unit".to_string(),
                    ..VolumeConfig::default()
                },
                32 * 1024 * 1024,
                "argosfs-atest-unit",
                MetadataFormat::BlockTree,
            )
            .unwrap();
            ensure_dir(&fs, "/committed").unwrap();
            fs.write_file("/committed/keep.bin", &committed, 0o644)
                .unwrap();
            fs.sync().unwrap();

            let mut oracle = Oracle::default();
            oracle.epochs.insert(
                1,
                BTreeMap::from([(
                    "/committed/keep.bin".to_string(),
                    FileRecord::for_bytes(&committed),
                )]),
            );
            oracle.save(&oracle_path).unwrap();

            let ino = fs.resolve_path("/committed/keep.bin", true).unwrap();
            let block = fs.file_block(ino, 0).unwrap().unwrap();
            let devices = fs
                .inspect(|p| p.member_devices())
                .unwrap()
                .into_iter()
                .map(|d| (d.device_id, d.path))
                .collect::<BTreeMap<_, _>>();
            for shard in block.shards.iter().take(3) {
                let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                    panic!("committed shard is not a raw extent");
                };
                extents.push((
                    devices[&extent.disk_id].clone(),
                    extent.disk_id.clone(),
                    extent.offset,
                ));
            }
        }
        assert_eq!(extents.len(), 3);

        let lines = extents
            .iter()
            .map(|(_, device, offset)| {
                serde_json::json!({
                    "kind": "durable_bit_rot",
                    "device": device,
                    "offset": offset,
                    "bytes": 2,
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&fault_log, format!("{lines}\n")).unwrap();
        for (path, _, offset) in extents {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut byte = [0u8; 1];
            file.read_exact_at(&mut byte, offset).unwrap();
            byte[0] ^= 0xFF;
            file.write_all_at(&byte, offset).unwrap();
            file.sync_all().unwrap();
        }

        assert!(verify_recovery(&images, &oracle_path, &fault_log, 0, false).is_err());
        assert_eq!(Oracle::load(&oracle_path).unwrap().all_files().count(), 1);
        let expected =
            verify_recovery(&images, &oracle_path, &fault_log, 0, true).expect("expected loss");
        assert_eq!(expected, vec!["/committed/keep.bin".to_string()]);
        assert_eq!(
            Oracle::load(&oracle_path).unwrap().all_files().count(),
            0,
            "expected-loss path must be removed from the oracle"
        );
        let fs = certified::open(&images).unwrap();
        assert!(
            fs.resolve_path("/committed/keep.bin", true).is_err(),
            "expected-loss file must be removed from the pool"
        );
    }

    #[test]
    fn cleanup_retries_until_a_fresh_open_succeeds() {
        let mut opens = 0;
        let mut cleans = 0;
        let value = with_cleanup_retries(
            3,
            |_| {
                opens += 1;
                Ok(opens)
            },
            |_| {
                cleans += 1;
                if cleans < 3 {
                    return Err(ArgosError::ReadonlyRequired("transient write fence".into()))
                        .context("cleanup");
                }
                Ok(())
            },
        )
        .expect("third attempt should succeed");
        assert_eq!(value, 3);
        assert_eq!(opens, 3);
        assert_eq!(cleans, 3);
    }

    #[test]
    fn cleanup_retries_a_rollover_conflict_after_a_fresh_open() {
        let mut opens = 0;
        let mut cleans = 0;
        let value = with_cleanup_retries(
            3,
            |_| {
                opens += 1;
                Ok(opens)
            },
            |_| {
                cleans += 1;
                if cleans == 1 {
                    return Err(ArgosError::Conflict(
                        "refusing journal rollover: a newer valid checkpoint lacks a quorum".into(),
                    ))
                    .context("cleanup");
                }
                Ok(())
            },
        )
        .expect("second attempt should succeed");
        assert_eq!(value, 2);
        assert_eq!(opens, 2);
        assert_eq!(cleans, 2);
    }

    #[test]
    fn cleanup_surfaces_the_last_failure_after_all_attempts() {
        let mut cleans = 0;
        let err = with_cleanup_retries(
            3,
            |_| Ok(()),
            |_| {
                cleans += 1;
                Err(ArgosError::ReadonlyRequired(format!(
                    "persistent cleanup failure {cleans}"
                )))
                .context("cleanup")
            },
        )
        .expect_err("all attempts fail");
        assert_eq!(cleans, 3);
        assert!(format!("{err:#}").contains("persistent cleanup failure 3"));
    }

    #[test]
    fn cleanup_does_not_retry_unrelated_failures() {
        for failure in [
            ArgosError::CorruptedMetadata("invalid inode".into()),
            ArgosError::CommittedDurabilityLoss("lost committed data".into()),
        ] {
            let mut opens = 0;
            let message = failure.to_string();
            let mut failure = Some(failure);
            let err = with_cleanup_retries(
                3,
                |_| {
                    opens += 1;
                    Ok(())
                },
                |_| Err(failure.take().expect("must not retry")).context("cleanup"),
            )
            .expect_err("unexpected failure must be surfaced");
            assert_eq!(opens, 1);
            assert!(format!("{err:#}").contains(&message));
        }
    }

    #[test]
    fn cleanup_does_not_retry_failed_open() {
        let mut opens = 0;
        let err = with_cleanup_retries(
            3,
            |_| {
                opens += 1;
                Err::<(), _>(ArgosError::ReadonlyRequired("cannot open pool".into()).into())
            },
            |_| panic!("cleanup must not run without a mount"),
        )
        .expect_err("open failure must be surfaced");
        assert_eq!(opens, 1);
        assert!(format!("{err:#}").contains("cannot open pool"));
    }
}
