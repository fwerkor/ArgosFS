//! Mounted workload executed inside a disposable, crash-killed child process.

use crate::fault::{FaultBackend, FaultConfig, FaultStats};
use crate::oracle::{FileRecord, Oracle};
use anyhow::{anyhow, Context, Result};
use argosfs::storage::backend::StorageBackend;
use argosfs::storage::raw::paged_metadata::objects::NamespaceKind;
use argosfs::{ArgosError, Volume};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerConfig {
    pub images: Vec<PathBuf>,
    pub oracle: PathBuf,
    pub fault_log: PathBuf,
    pub seed: u64,
    pub threads: usize,
    pub max_file_bytes: usize,
    pub files_per_epoch: usize,
    pub keep_epochs: usize,
    pub fault: FaultConfig,
    #[serde(default)]
    pub runtime: crate::certified::Runtime,
    pub ready: PathBuf,
}

struct LocalModel {
    files: BTreeMap<String, Vec<u8>>,
    verified: BTreeMap<String, u64>,
    sequence: u64,
}

impl LocalModel {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            verified: BTreeMap::new(),
            sequence: 0,
        }
    }

    fn remove(&mut self, path: &str) {
        self.files.remove(path);
        self.verified.remove(path);
    }

    fn record(&mut self, path: String, data: Vec<u8>, generation: Option<u64>) {
        self.verified.remove(&path);
        if let Some(generation) = generation {
            self.verified.insert(path.clone(), generation);
        }
        self.files.insert(path, data);
    }

    fn trusted(&self, path: &str, generation: u64) -> bool {
        self.verified.get(path) == Some(&generation)
    }

    fn name(&mut self, prefix: &str) -> String {
        let value = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        format!("{prefix}-{value:08}")
    }
}

struct LocalRng {
    state: u64,
}

impl LocalRng {
    fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    fn below(&mut self, limit: usize) -> usize {
        if limit == 0 {
            0
        } else {
            (self.next_u64() % limit as u64) as usize
        }
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max.saturating_add(1));
        let mut data = vec![0u8; len];
        for chunk in data.chunks_mut(8) {
            let value = self.next_u64().to_le_bytes();
            let copy = chunk.len().min(value.len());
            chunk[..copy].copy_from_slice(&value[..copy]);
        }
        data
    }
}

/// Open the pool with the fault backend, arm it, and run until SIGKILL.
pub fn run_worker(config: WorkerConfig) -> Result<()> {
    let stats = Arc::new(FaultStats::default());
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.fault_log)
        .with_context(|| format!("open fault log {}", config.fault_log.display()))?;
    let fault = Arc::new(FaultBackend::new(
        config.fault.clone(),
        stats.clone(),
        Some(log),
    ));

    let fs = {
        let fault = fault.clone();
        crate::certified::open_with_backend(&config.images, move |inner| {
            fault.set_inner(inner);
            fault.clone() as Arc<dyn StorageBackend>
        })
        .context("open pool with fault backend")?
    };

    ensure_dir(&fs, "/committed")?;
    ensure_dir(&fs, "/scratch")?;
    let oracle = Oracle::load(&config.oracle)?;
    cleanup_unpublished(&fs, &oracle);
    remove_tree(&fs, "/scratch");
    ensure_dir(&fs, "/scratch")?;
    fs.sync()?;
    bootstrap_oracle(&fs, &config)?;
    config.runtime.apply(
        &fs,
        config
            .oracle
            .parent()
            .context("missing fixture directory")?,
    )?;
    fault.arm();

    let committer_fs = fs.clone();
    let committer_oracle = config.oracle.clone();
    let committer_config = config.clone();
    std::thread::Builder::new()
        .name("ztest-committer".to_string())
        .spawn(move || {
            if let Err(err) = committed_loop(committer_fs, committer_oracle, committer_config) {
                eprintln!("ztest committer failed: {err:#}");
                std::process::abort();
            }
        })?;

    for thread_index in 0..config.threads.max(1) {
        let fs = fs.clone();
        let config = config.clone();
        let stats = stats.clone();
        std::thread::Builder::new()
            .name(format!("ztest-chaos-{thread_index}"))
            .spawn(move || chaos_loop(fs, config, thread_index, stats))?;
    }

    std::fs::File::create(&config.ready)?;

    // The supervisor kills this process with SIGKILL. Never return normally;
    // that would make an early exit look like a successful test.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn bootstrap_oracle(fs: &Volume, config: &WorkerConfig) -> Result<()> {
    let mut oracle = Oracle::load(&config.oracle)?;
    let epoch = oracle.next_epoch();
    let dir = epoch_dir(epoch);
    remove_tree(fs, &dir);
    let mut rng = LocalRng::new(config.seed ^ 0xB007_57A9_1234_5678 ^ epoch);
    let files = write_epoch(fs, &dir, epoch, config, &mut rng)
        .context("write bootstrap epoch before arming faults")?;
    oracle.epochs.insert(epoch, files);
    let retired = oracle.retire_epochs_before(config.keep_epochs);
    oracle
        .save(&config.oracle)
        .with_context(|| format!("save bootstrap oracle {}", config.oracle.display()))?;
    for retired_epoch in retired {
        remove_tree(fs, &epoch_dir(retired_epoch));
    }
    Ok(())
}

fn committed_loop(fs: Volume, oracle_path: PathBuf, config: WorkerConfig) -> Result<()> {
    let mut oracle = Oracle::load(&oracle_path)?;
    let mut rng = LocalRng::new(config.seed ^ 0xC0DE_1234_5678_9ABC);
    loop {
        let epoch = oracle.next_epoch();
        let dir = epoch_dir(epoch);
        // A previous attempt may have crashed before publishing this epoch.
        remove_tree(&fs, &dir);
        match write_epoch(&fs, &dir, epoch, &config, &mut rng) {
            Ok(files) => {
                oracle.epochs.insert(epoch, files);
                let retired = oracle.retire_epochs_before(config.keep_epochs);
                oracle
                    .save(&oracle_path)
                    .with_context(|| format!("save oracle {}", oracle_path.display()))?;
                // Publish first, then delete. A crash between the two leaves
                // harmless extra files, never a missing committed file.
                for retired_epoch in retired {
                    remove_tree(&fs, &epoch_dir(retired_epoch));
                }
            }
            Err(err) => {
                eprintln!("ztest: epoch {epoch} not published: {err:#}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

fn write_epoch(
    fs: &Volume,
    dir: &str,
    _epoch: u64,
    config: &WorkerConfig,
    rng: &mut LocalRng,
) -> Result<BTreeMap<String, FileRecord>> {
    ensure_dir(fs, dir)?;
    let mut records = BTreeMap::new();
    let file_count = config.files_per_epoch.max(1);
    for index in 0..file_count {
        let subdir = if index % 3 == 0 {
            let path = format!("{dir}/sub-{:02}", index / 3);
            ensure_dir(fs, &path)?;
            path
        } else {
            dir.to_string()
        };
        let path = format!("{subdir}/file-{index:03}.bin");
        let data = rng.bytes(config.max_file_bytes);
        fs.write_file(&path, &data, 0o644)
            .with_context(|| format!("write committed file {path}"))?;
        records.insert(path, FileRecord::for_bytes(&data));
    }
    fs.sync().context("sync committed epoch")?;
    Ok(records)
}

fn chaos_loop(fs: Volume, config: WorkerConfig, thread_index: usize, stats: Arc<FaultStats>) -> ! {
    let mut rng = LocalRng::new(
        config
            .seed
            .wrapping_add((thread_index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
    );
    let root = format!("/scratch/s{:016x}-t{thread_index:02}", config.seed);
    let _ = fs.mkdir(&root, 0o755);
    let mut model = LocalModel::new();
    let generation = || stats.snapshot().injected();

    loop {
        match rng.below(12) {
            0 | 1 => {
                let name = model.name("file");
                let path = format!("{root}/{name}");
                let data = rng.bytes(config.max_file_bytes);
                let before = generation();
                if fs.write_file(&path, &data, 0o644).is_ok() {
                    let after = generation();
                    model.record(path, data, (before == after).then_some(after));
                }
            }
            2 | 3 => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let data = rng.bytes(config.max_file_bytes);
                    let before = generation();
                    if fs.write_file(&path, &data, 0o644).is_ok() {
                        let after = generation();
                        model.record(path, data, (before == after).then_some(after));
                    } else {
                        // A failed write can have an indeterminate outcome.
                        model.remove(&path);
                    }
                }
            }
            4 | 5 => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let before = generation();
                    let result = fs.read_file(&path, true);
                    let after = generation();
                    // No new fault since a verified state means no legitimate
                    // excuse for wrong bytes or an unexpected read error.
                    let strict = before == after && model.trusted(&path, before);
                    match result {
                        Ok(data) if model.files.get(&path) == Some(&data) => {
                            if before == after {
                                model.verified.insert(path, after);
                            }
                        }
                        Ok(_) if strict => {
                            panic!("scratch content mismatch without intervening fault: {path}")
                        }
                        Err(argosfs::ArgosError::IndeterminateCommit(_)) if before > 0 => {
                            // An earlier injected fault fenced the handle (e.g. during
                            // deferred payload readback); wait for supervisor SIGKILL.
                            model.remove(&path);
                        }
                        Err(err) if strict => {
                            panic!("scratch read failed without intervening fault: {path}: {err}")
                        }
                        result => {
                            eprintln!(
                                "ztest: ambiguous scratch result for {path}: {}",
                                if result.is_ok() {
                                    "content mismatch"
                                } else {
                                    "read failure"
                                }
                            );
                            model.remove(&path);
                        }
                    }
                }
            }
            6 => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let append = rng.bytes(4096);
                    let before = generation();
                    let trusted = model.trusted(&path, before);
                    let offset = model.files[&path].len() as u64;
                    let result = fs
                        .resolve_path(&path, true)
                        .and_then(|ino| fs.write_inode_range(ino, offset, &append));
                    let after = generation();
                    match result {
                        Ok(n) if n == append.len() => {
                            model
                                .files
                                .get_mut(&path)
                                .unwrap()
                                .extend_from_slice(&append);
                            model.verified.remove(&path);
                            if trusted && before == after {
                                model.verified.insert(path, after);
                            }
                        }
                        Ok(n) if trusted && before == after => {
                            panic!("short scratch write without intervening fault: {path}: {n}")
                        }
                        _ => model.remove(&path),
                    }
                }
            }
            7 => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let size = rng.below(config.max_file_bytes.saturating_add(1)) as u64;
                    let before = generation();
                    let trusted = model.trusted(&path, before);
                    if fs.truncate_path(&path, size).is_ok() {
                        let after = generation();
                        model.files.get_mut(&path).unwrap().resize(size as usize, 0);
                        model.verified.remove(&path);
                        if trusted && before == after {
                            model.verified.insert(path, after);
                        }
                    } else {
                        model.remove(&path);
                    }
                }
            }
            8 => {
                if let Some(old_path) = pick(&model.files, &mut rng) {
                    let name = model.name("moved");
                    let new_path = format!("{root}/{name}");
                    let before = generation();
                    let trusted = model.trusted(&old_path, before);
                    if fs.rename_path(&old_path, &new_path).is_ok() {
                        let after = generation();
                        let data = model.files.remove(&old_path).unwrap();
                        model.verified.remove(&old_path);
                        model.record(
                            new_path,
                            data,
                            (trusted && before == after).then_some(after),
                        );
                    } else {
                        model.remove(&old_path);
                    }
                }
            }
            9 => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let _ = fs.unlink_path(&path);
                    model.remove(&path);
                }
            }
            10 => {
                let name = model.name("dir");
                let _ = fs.mkdir(format!("{root}/{name}"), 0o755);
            }
            _ => {
                if let Some(path) = pick(&model.files, &mut rng) {
                    let name = model.name("link");
                    let link = format!("{root}/{name}");
                    let _ = fs.symlink_path(&path, &link);
                    let _ = fs.unlink_path(&link);
                }
            }
        }
    }
}

fn pick(values: &BTreeMap<String, Vec<u8>>, rng: &mut LocalRng) -> Option<String> {
    if values.is_empty() {
        return None;
    }
    let index = rng.below(values.len());
    values.keys().nth(index).cloned()
}

pub fn ensure_dir(fs: &Volume, path: &str) -> Result<()> {
    match fs.mkdir(path, 0o755) {
        Ok(_) | Err(ArgosError::AlreadyExists(_)) => Ok(()),
        Err(err) => Err(anyhow!("mkdir {path}: {err}")),
    }
}

pub fn epoch_dir(epoch: u64) -> String {
    format!("/committed/epoch-{epoch:06}")
}

/// Remove committed epoch directories that the durable oracle does not name.
/// This cleans up partial epochs from a crash and retired epochs from a crash
/// between the oracle rename and the delete loop.
pub fn cleanup_unpublished(fs: &Volume, oracle: &Oracle) {
    let _ = cleanup_unpublished_inner(fs, oracle, true);
}

pub fn cleanup_unpublished_checked(fs: &Volume, oracle: &Oracle) -> Result<()> {
    cleanup_unpublished_inner(fs, oracle, false)
}

fn cleanup_unpublished_inner(fs: &Volume, oracle: &Oracle, best_effort: bool) -> Result<()> {
    let root = "/committed";
    let ino = fs.resolve_path(root, true)?;
    for (name, _) in fs.readdir(ino)? {
        let name = String::from_utf8(name)?;
        let Some(epoch) = name
            .strip_prefix("epoch-")
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        if !oracle.epochs.contains_key(&epoch) {
            let result = remove_tree_inner(fs, &format!("{root}/{name}"), best_effort);
            if !best_effort {
                result?;
            }
        }
    }
    Ok(())
}

pub fn remove_tree(fs: &Volume, path: &str) {
    let _ = remove_tree_inner(fs, path, true);
}

pub fn remove_tree_checked(fs: &Volume, path: &str) -> Result<()> {
    remove_tree_inner(fs, path, false)
}

fn remove_tree_inner(fs: &Volume, path: &str, best_effort: bool) -> Result<()> {
    let attr = match fs.attr_path(path, false) {
        Ok(attr) => attr,
        Err(ArgosError::NotFound(_)) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    match attr.kind {
        NamespaceKind::Directory => {
            let entries = match fs.readdir(attr.id) {
                Ok(entries) => entries,
                Err(_) if best_effort => Vec::new(),
                Err(err) => return Err(err.into()),
            };
            for (name, _) in entries {
                let name = String::from_utf8(name)?;
                let result = remove_tree_inner(fs, &format!("{path}/{name}"), best_effort);
                if !best_effort {
                    result?;
                }
            }
            fs.rmdir_path(path)?;
        }
        _ => {
            fs.unlink_path(path)?;
        }
    }
    Ok(())
}

/// Verify the durable oracle after a crash. Returns a list of violated paths.
pub fn verify_oracle(fs: &Volume, oracle: &Oracle) -> Vec<String> {
    let mut failures = Vec::new();
    for (path, record) in oracle.all_files() {
        match fs.read_file(path, false) {
            Ok(data) => {
                if !record.matches(&data) {
                    failures.push(format!(
                        "{path}: content mismatch ({} bytes, expected {})",
                        data.len(),
                        record.size
                    ));
                }
            }
            Err(err) => failures.push(format!("{path}: {err}")),
        }
    }
    failures
}
