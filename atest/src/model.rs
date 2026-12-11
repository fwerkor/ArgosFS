//! Reproducible, fault-free semantic workload with exact external state.
//! Fault-free is deliberate: an arbitrary I/O failure cannot excuse a mismatch.
use crate::certified::{self, verify_clean, MetadataFormat};
use crate::combinations::{Features, Profile};
use anyhow::{ensure, Context, Result};
use argosfs::types::{Compression, VolumeConfig};
use argosfs::{ArgosError, Volume};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Barrier;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<crate::geometry::Geometry>,
    pub version: u32,
    pub seed: u64,
    #[serde(default, skip_serializing_if = "MetadataFormat::is_default")]
    pub metadata_format: MetadataFormat,
    pub ops: Vec<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<Profile>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub directory_entries: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub topology_faults: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Operation {
    Put {
        slot: u8,
        size: u16,
        pattern: u8,
    },
    Range {
        slot: u8,
        offset: u16,
        size: u16,
        pattern: u8,
    },
    Truncate {
        slot: u8,
        size: u16,
    },
    Rename {
        from: u8,
        to: u8,
    },
    Delete {
        slot: u8,
    },
    Exchange {
        a: u8,
        b: u8,
    },
    Punch {
        slot: u8,
        offset: u16,
        size: u16,
    },
    Reopen,
    Shared,
    Links,
    History {
        seed: u64,
    },
    Topology,
    Features {
        seed: u64,
    },
    TopologyRound {
        seed: u64,
        #[serde(default)]
        mode: crate::topology::Mode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut: Option<u64>,
    },
    Capacity {
        seed: u64,
    },
    Atomic {
        operation: crate::atomic::Mutation,
        cut: u64,
    },
}

impl Operation {
    fn kind(&self) -> &'static str {
        match self {
            Self::Put { .. } => "put",
            Self::Range { .. } => "range",
            Self::Truncate { .. } => "truncate",
            Self::Rename { .. } => "rename",
            Self::Delete { .. } => "delete",
            Self::Exchange { .. } => "exchange",
            Self::Punch { .. } => "punch",
            Self::Reopen => "reopen",
            Self::Shared => "shared",
            Self::Links => "links",
            Self::History { .. } => "history",
            Self::Topology | Self::TopologyRound { .. } => "topology",
            Self::Features { .. } => "features",
            Self::Capacity { .. } => "capacity",
            Self::Atomic { .. } => "atomic",
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl Trace {
    pub fn generate(seed: u64, count: usize, topology: bool) -> Self {
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_add(0x9e3779b97f4a7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
            z ^ (z >> 31)
        };
        let mut ops = vec![
            Operation::Shared,
            Operation::Links,
            Operation::History { seed },
        ];
        for i in 0..count {
            let slot = (next() % 8) as u8;
            let size = (next() % 48_000) as u16;
            let pattern = next() as u8;
            ops.push(match next() % 9 {
                0 | 1 => Operation::Put {
                    slot,
                    size,
                    pattern,
                },
                2 => Operation::Range {
                    slot,
                    offset: size,
                    size: size % 8192 + 1,
                    pattern,
                },
                3 => Operation::Truncate { slot, size },
                4 => Operation::Rename {
                    from: slot,
                    to: (slot + 1 + (next() % 7) as u8) % 8,
                },
                5 => Operation::Delete { slot },
                6 => Operation::Exchange {
                    a: slot,
                    b: (slot + 1 + (next() % 7) as u8) % 8,
                },
                7 => Operation::Punch {
                    slot,
                    offset: size,
                    size: size % 8192 + 1,
                },
                _ => Operation::Reopen,
            });
            if i % 16 == 15 {
                ops.push(Operation::Reopen);
            }
        }
        if topology {
            ops.push(Operation::Topology);
        }
        for (operation, cut) in [
            (crate::atomic::Mutation::Rename, 0),
            (crate::atomic::Mutation::Rename, 4),
            (crate::atomic::Mutation::Delete, 2),
            (crate::atomic::Mutation::Delete, 64),
            (crate::atomic::Mutation::Exchange, 4),
            (crate::atomic::Mutation::Punch, 8),
            (crate::atomic::Mutation::SnapshotDelete, 4),
            (crate::atomic::Mutation::Rollback, 4),
        ] {
            ops.push(Operation::Atomic { operation, cut });
        }
        ops.push(Operation::Reopen);
        Self {
            version: 2,
            geometry: None,
            seed,
            metadata_format: MetadataFormat::default(),
            ops,
            profile: None,
            directory_entries: 0,
            topology_faults: false,
        }
    }

    pub fn with_profile(mut self, profile: Profile, topology: bool) -> Self {
        self.profile = Some(profile);
        // Preserve the original operation order and interleave feature lifetimes
        // and topology rounds with it. The serialized trace is the replay input.
        let mut ops = vec![Operation::Features { seed: self.seed }];
        let interval = if profile.encrypted() { 64 } else { 24 };
        let mut rounds = 0;
        for (i, op) in self.ops.into_iter().enumerate() {
            if matches!(op, Operation::Topology | Operation::TopologyRound { .. }) {
                continue;
            }
            ops.push(op);
            if (i + 1) % interval == 0 {
                let seed = self.seed.wrapping_add(i as u64 * 7919);
                if topology {
                    ops.push(Operation::TopologyRound {
                        seed,
                        mode: crate::topology::Mode::round(rounds),
                        cut: Some([2, 8, 16][rounds % 3]),
                    });
                    rounds += 1;
                }
                ops.push(Operation::Reopen);
                ops.push(Operation::Features { seed });
            }
        }
        if topology && rounds == 0 {
            ops.push(Operation::TopologyRound {
                seed: self.seed,
                mode: crate::topology::Mode::Returning,
                cut: Some(2),
            });
        }
        ops.push(Operation::Reopen);
        if matches!(profile, Profile::Uncompressed) {
            ops.push(Operation::Capacity { seed: self.seed });
        }
        self.ops = ops;
        self
    }
}

fn path(slot: u8) -> String {
    format!("/model/file-{slot}")
}

fn data(size: u16, pattern: u8) -> Vec<u8> {
    let mut state = u64::from(pattern) + 1;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn absent<T>(result: argosfs::Result<T>) -> Result<()> {
    ensure!(
        matches!(result, Err(ArgosError::NotFound(_))),
        "expected NotFound"
    );
    Ok(())
}

fn verify(fs: &Volume, expected: &BTreeMap<u8, Vec<u8>>) -> Result<()> {
    let dir = fs.resolve_path("/model", true)?;
    let actual = certified::names(fs, dir)?;
    let names: BTreeSet<_> = expected.keys().map(|slot| format!("file-{slot}")).collect();
    ensure!(
        actual == names,
        "namespace mismatch: {actual:?} != {names:?}"
    );
    for (slot, bytes) in expected {
        ensure!(
            fs.read_file(path(*slot), false)? == *bytes,
            "content mismatch at slot {slot}"
        );
    }
    Ok(())
}

fn shared(fs: &Volume) -> Result<()> {
    // All writes target one inode. Disjoint regions must all survive, and
    // overlapping full-region writes must be one complete legal last writer.
    const WIDTH: usize = 8192;
    const THREADS: usize = 4;
    fs.write_file("/shared", &vec![0; WIDTH * (THREADS + 1)], 0o644)?;
    let ino = fs.resolve_path("/shared", true)?;
    let barrier = Barrier::new(THREADS);
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        for i in 0..THREADS {
            let barrier = &barrier;
            handles.push(scope.spawn(move || -> Result<()> {
                barrier.wait();
                let bytes = vec![i as u8 + 1; WIDTH];
                ensure!(
                    fs.write_inode_range(ino, (i * WIDTH) as u64, &bytes)? == WIDTH,
                    "short shared write"
                );
                ensure!(
                    fs.write_inode_range(ino, (THREADS * WIDTH) as u64, &bytes)? == WIDTH,
                    "short overlap write"
                );
                Ok(())
            }));
        }
        for handle in handles {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("shared writer panic"))??;
        }
        Ok(())
    })?;
    fs.sync()?;
    let actual = fs.read_file("/shared", false)?;
    ensure!(actual.len() == WIDTH * (THREADS + 1), "shared file length");
    for i in 0..THREADS {
        ensure!(
            actual[i * WIDTH..(i + 1) * WIDTH]
                .iter()
                .all(|b| *b == i as u8 + 1),
            "lost disjoint write"
        );
    }
    let overlap = &actual[THREADS * WIDTH..];
    ensure!(
        (1..=THREADS as u8).contains(&overlap[0]) && overlap.iter().all(|b| *b == overlap[0]),
        "torn overlapping write"
    );
    fs.unlink_path("/shared")?;
    fs.write_file("/race-source", b"rename winner", 0o644)?;
    let barrier = Barrier::new(THREADS);
    let winner = std::thread::scope(|scope| -> Result<usize> {
        let mut handles = Vec::new();
        for i in 0..THREADS {
            let barrier = &barrier;
            handles.push(scope.spawn(move || {
                barrier.wait();
                (i, fs.rename_path("/race-source", format!("/race-{i}")))
            }));
        }
        let mut winner = None;
        for handle in handles {
            let (i, result) = handle
                .join()
                .map_err(|_| anyhow::anyhow!("rename racer panic"))?;
            match result {
                Ok(()) => ensure!(
                    winner.replace(i).is_none(),
                    "multiple successful renames of one source"
                ),
                Err(ArgosError::NotFound(_)) => {}
                Err(err) => return Err(err.into()),
            }
        }
        winner.context("no successful rename")
    })?;
    absent(fs.resolve_path("/race-source", false))?;
    for i in 0..THREADS {
        let path = format!("/race-{i}");
        if i == winner {
            ensure!(
                fs.read_file(&path, false)? == b"rename winner",
                "rename race corrupted data"
            );
            fs.unlink_path(&path)?;
        } else {
            absent(fs.resolve_path(&path, false))?;
        }
    }
    Ok(())
}

fn links(fs: &Volume) -> Result<()> {
    fs.write_file("/link-source", b"link identity", 0o644)?;
    let ino = fs.resolve_path("/link-source", true)?;
    let root = fs.resolve_path("/", true)?;
    fs.link_at(ino, root, OsStr::new("link-alias"))?;
    fs.symlink_path("/link-alias", "/link-symbolic")?;
    fs.rename_path("/link-source", "/link-moved")?;
    absent(fs.resolve_path("/link-source", false))?;
    ensure!(
        fs.resolve_path("/link-alias", true)? == ino,
        "hard link identity changed"
    );
    ensure!(
        fs.resolve_path("/link-moved", true)? == ino,
        "rename identity changed"
    );
    fs.unlink_path("/link-moved")?;
    ensure!(
        fs.read_file("/link-alias", false)? == b"link identity",
        "unlink destroyed hard link"
    );
    ensure!(
        fs.read_file("/link-symbolic", true)? == b"link identity",
        "symlink resolution"
    );
    fs.unlink_path("/link-alias")?;
    absent(fs.resolve_path("/link-symbolic", true))?;
    fs.unlink_path("/link-symbolic")?;
    Ok(())
}

pub fn execute(trace: &Trace, dir: &Path) -> Result<()> {
    ensure!(trace.version == 2, "unsupported trace version");
    ensure!(
        trace.directory_entries <= 4096,
        "directory entry count exceeds 4096"
    );
    fs::create_dir(dir)?;
    let dir = fs::canonicalize(dir)?;
    let mut config = VolumeConfig {
        k: 3,
        m: 2,
        chunk_size: 32 * 1024,
        compression: Compression::Lz4,
        l2_cache_bytes: 0,
        ..VolumeConfig::default()
    };
    if let Some(profile) = trace.profile {
        profile.configure(&mut config);
    }
    let image_size = if trace
        .ops
        .iter()
        .any(|op| matches!(op, Operation::Topology | Operation::TopologyRound { .. }))
    {
        2 * 1024 * 1024 * 1024
    } else {
        128 * 1024 * 1024
    };
    let geometry = trace
        .geometry
        .clone()
        .unwrap_or_else(|| crate::geometry::Geometry::uniform(config.k, config.m, image_size));
    geometry.validate()?;
    config.k = geometry.k;
    config.m = geometry.m;
    let mut images: Vec<_> = (0..geometry.image_sizes.len())
        .map(|i| dir.join(format!("disk{i}.img")))
        .collect();
    let runtime = certified::Runtime::from_config(&config);
    let mut fs = certified::create_sized(
        &images,
        config,
        &geometry.image_sizes,
        "atest-model",
        trace.metadata_format,
    )?;
    if trace.profile.is_some_and(Profile::encrypted) {
        fs.enable_encryption(crate::combinations::TEST_KEY)?;
    }
    runtime.apply(&fs, &dir)?;
    fs.mkdir("/model", 0o755)?;
    let mut features: Option<Features> = None;
    let mut history: Option<crate::history::History> = None;
    let mut expected = BTreeMap::<u8, Vec<u8>>::new();
    for (index, op) in trace.ops.iter().enumerate() {
        let result = (|| -> Result<()> {
            match *op {
                Operation::Put {
                    slot,
                    size,
                    pattern,
                } => {
                    let bytes = data(size, pattern);
                    fs.write_file(path(slot), &bytes, 0o644)?;
                    expected.insert(slot, bytes);
                }
                Operation::Range {
                    slot,
                    offset,
                    size,
                    pattern,
                } => {
                    if let Some(bytes) = expected.get_mut(&slot) {
                        let payload = data(size, pattern);
                        let ino = fs.resolve_path(path(slot), true)?;
                        ensure!(
                            fs.write_inode_range(ino, offset as u64, &payload)? == payload.len(),
                            "short range write"
                        );
                        let start = offset as usize;
                        bytes.resize(bytes.len().max(start + payload.len()), 0);
                        bytes[start..start + payload.len()].copy_from_slice(&payload);
                    } else {
                        absent(fs.resolve_path(path(slot), true))?;
                    }
                }
                Operation::Truncate { slot, size } => {
                    if let Some(bytes) = expected.get_mut(&slot) {
                        fs.truncate_path(path(slot), size as u64)?;
                        bytes.resize(size as usize, 0);
                    } else {
                        absent(fs.truncate_path(path(slot), size as u64))?;
                    }
                }
                Operation::Rename { from, to } => {
                    if let Some(bytes) = expected.remove(&from) {
                        fs.rename_path(path(from), path(to))?;
                        expected.insert(to, bytes);
                    } else {
                        absent(fs.rename_path(path(from), path(to)))?;
                    }
                }
                Operation::Delete { slot } => {
                    if expected.remove(&slot).is_some() {
                        fs.unlink_path(path(slot))?;
                    } else {
                        absent(fs.unlink_path(path(slot)))?;
                    }
                }
                Operation::Exchange { a, b } => {
                    if expected.contains_key(&a) && expected.contains_key(&b) {
                        fs.exchange_paths(path(a), path(b))?;
                        if a != b {
                            let left = expected.remove(&a).unwrap();
                            let right = expected.insert(b, left).unwrap();
                            expected.insert(a, right);
                        }
                    } else {
                        absent(fs.exchange_paths(path(a), path(b)))?;
                    }
                }
                Operation::Punch { slot, offset, size } => {
                    if let Some(bytes) = expected.get_mut(&slot) {
                        let ino = fs.resolve_path(path(slot), true)?;
                        fs.transact(|p| {
                            p.fs.punch_hole("live", ino, offset as u64, size as u64, &p.layout)
                        })?;
                        let start = (offset as usize).min(bytes.len());
                        let end = (start + size as usize).min(bytes.len());
                        bytes[start..end].fill(0);
                    } else {
                        absent(fs.resolve_path(path(slot), true))?;
                    }
                }
                Operation::Reopen
                | Operation::Topology
                | Operation::TopologyRound { .. }
                | Operation::History { .. }
                | Operation::Features { .. }
                | Operation::Capacity { .. }
                | Operation::Atomic { .. } => {}
                Operation::Shared => shared(&fs)?,
                Operation::Links => links(&fs)?,
            }
            verify(&fs, &expected)
        })();
        result.with_context(|| format!("{} operation {index}", op.kind()))?;
        if matches!(op, Operation::Reopen) {
            fs.sync()?;
            let txid = fs.txid();
            drop(fs);
            fs = certified::open(&images).context("reopen operation")?;
            runtime.apply(&fs, &dir)?;
            ensure!(fs.txid() >= txid, "durable transaction ID regressed");
            verify(&fs, &expected).context("reopen operation")?;
            verify_clean(&fs).context("reopen operation")?;
        } else if matches!(op, Operation::Topology | Operation::TopologyRound { .. }) {
            let (seed, mode, cut) = match op {
                Operation::TopologyRound { seed, mode, cut } => (*seed, Some(*mode), *cut),
                _ => (trace.seed, None, None),
            };
            fs = crate::topology::exercise(
                fs,
                &mut images,
                &dir,
                seed,
                index,
                crate::topology::Plan {
                    mode,
                    cut,
                    media_faults: trace.topology_faults,
                    heterogeneous: trace.geometry.is_some(),
                },
                |pool| {
                    verify(pool, &expected)?;
                    if let Some(features) = &features {
                        features.verify(pool)?;
                    }
                    if let Some(history) = &history {
                        history.verify(pool)?;
                    }
                    Ok(())
                },
            )
            .context("topology operation")?;
            runtime.apply(&fs, &dir)?;
            verify(&fs, &expected).context("topology operation")?;
        } else if let Operation::Atomic { operation, cut } = *op {
            fs = crate::atomic::exercise(fs, &images, &dir, index, operation, cut)
                .context("atomic operation")?;
            runtime.apply(&fs, &dir)?;
            verify(&fs, &expected).context("atomic operation")?;
        } else if let Operation::Capacity { seed } = *op {
            let capacity_dir = dir.join(format!("capacity-{index:05}"));
            crate::combinations::capacity(&capacity_dir, seed, trace.metadata_format)
                .context("capacity operation")?;
            std::fs::remove_dir_all(capacity_dir)?;
        } else if let Operation::History { seed } = *op {
            if let Some(old) = history.take() {
                old.remove(&fs)?;
            }
            history =
                Some(crate::history::History::create(&fs, seed).context("history operation")?);
        } else if let Operation::Features { seed } = *op {
            if let Some(old) = features.take() {
                old.remove(&fs).context("features operation cleanup")?;
            }
            features = Some(
                Features::create(
                    &fs,
                    seed,
                    trace.profile.is_some_and(Profile::encrypted),
                    trace.directory_entries,
                )
                .context("features operation")?,
            );
        }
        if let Some(history) = &history {
            if matches!(
                op,
                Operation::Reopen
                    | Operation::Topology
                    | Operation::TopologyRound { .. }
                    | Operation::Atomic { .. }
            ) {
                history.verify(&fs).context("history operation")?;
            }
        }
        if let Some(features) = &features {
            if matches!(
                op,
                Operation::Reopen
                    | Operation::Topology
                    | Operation::TopologyRound { .. }
                    | Operation::Features { .. }
                    | Operation::Atomic { .. }
            ) {
                features
                    .verify(&fs)
                    .with_context(|| format!("{} operation feature state", op.kind()))?;
            }
        }
    }
    if let Some(history) = history {
        history.remove(&fs).context("history cleanup")?;
    }
    if let Some(features) = features {
        features.remove(&fs).context("final feature cleanup")?;
    }
    fs.sync()?;
    trace
        .metadata_format
        .verify(&fs)
        .context("final invariant")?;
    verify_clean(&fs).context("final invariant")?;
    Ok(())
}

fn signature(error: &anyhow::Error) -> String {
    // Include the operation category but not the changing trace index.
    let context = error.to_string();
    let category = context.split_whitespace().next().unwrap_or_default();
    format!("{category}: {}", error.root_cause())
}

pub fn run(trace: Trace, dir: &Path, minimize: bool) -> Result<()> {
    fs::create_dir(dir)?;
    fs::write(dir.join("trace.json"), serde_json::to_vec_pretty(&trace)?)?;
    let initial = dir.join("initial");
    let error = match execute(&trace, &initial) {
        Ok(()) => {
            fs::remove_dir_all(initial)?;
            eprintln!(
                "atest model: {} trace operations verified (seed {})",
                trace.ops.len(),
                trace.seed
            );
            return Ok(());
        }
        Err(error) => error,
    };
    if minimize
        && (error.to_string().contains("operation") || error.to_string() == "final invariant")
    {
        let target = signature(&error);
        let mut reduced = trace;
        let mut granularity = 2;
        let mut attempt = 0;
        while !reduced.ops.is_empty() && attempt < 128 {
            let chunk = reduced.ops.len().div_ceil(granularity);
            let mut improved = false;
            for start in (0..reduced.ops.len()).step_by(chunk) {
                if attempt >= 128 {
                    break;
                }
                let mut candidate = reduced.clone();
                candidate
                    .ops
                    .drain(start..(start + chunk).min(candidate.ops.len()));
                attempt += 1;
                let trial = dir.join(format!("trial-{attempt}"));
                let result = execute(&candidate, &trial);
                if trial.exists() {
                    fs::remove_dir_all(&trial)?;
                }
                if result.as_ref().is_err_and(|err| signature(err) == target) {
                    let confirm = dir.join(format!("confirm-{attempt}"));
                    let reproduced = execute(&candidate, &confirm);
                    if confirm.exists() {
                        fs::remove_dir_all(&confirm)?;
                    }
                    if !reproduced
                        .as_ref()
                        .is_err_and(|err| signature(err) == target)
                    {
                        continue;
                    }
                    reduced = candidate;
                    granularity = granularity.saturating_sub(1).max(2);
                    improved = true;
                    break;
                }
                if attempt >= 128 {
                    break;
                }
            }
            if !improved {
                if granularity >= reduced.ops.len() {
                    break;
                }
                granularity = (granularity * 2).min(reduced.ops.len());
            }
        }
        fs::write(
            dir.join("minimized.json"),
            serde_json::to_vec_pretty(&reduced)?,
        )?;
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_trace_preserves_profiles_and_topology_modes() {
        let mut trace = Trace::generate(356, 72, true).with_profile(Profile::ZstdDeferred, true);
        trace.directory_entries = 12;
        trace.geometry = Some(crate::geometry::Geometry::generate(
            356,
            crate::geometry::GeometryMode::Wide,
        ));
        let encoded = serde_json::to_vec(&trace).unwrap();
        let decoded: Trace = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
        assert_eq!(decoded.directory_entries, 12);
        assert_eq!(decoded.geometry, trace.geometry);
        let cuts: Vec<_> = decoded
            .ops
            .iter()
            .filter_map(|op| match op {
                Operation::TopologyRound { cut, .. } => *cut,
                _ => None,
            })
            .collect();
        assert_eq!(cuts, [2, 8, 16]);
        let old_round: Operation =
            serde_json::from_str(r#"{"TopologyRound":{"seed":356,"mode":"Returning"}}"#).unwrap();
        assert!(matches!(
            old_round,
            Operation::TopologyRound { cut: None, .. }
        ));
        for mode in [
            crate::topology::Mode::Missing,
            crate::topology::Mode::Returning,
            crate::topology::Mode::OnlineDrain,
        ] {
            assert!(decoded.ops.iter().any(|op| match op {
                Operation::TopologyRound { mode: actual, .. } =>
                    std::mem::discriminant(actual) == std::mem::discriminant(&mode),
                _ => false,
            }));
        }
    }

    #[test]
    fn metadata_format_survives_trace_replay() {
        let mut trace = Trace::generate(356, 16, false);
        let old = serde_json::to_value(&trace).unwrap();
        assert!(old.get("metadata_format").is_none());
        assert!(old.get("geometry").is_none());
        assert_eq!(
            serde_json::from_value::<Trace>(old)
                .unwrap()
                .metadata_format,
            MetadataFormat::Replicated
        );
        trace.metadata_format = MetadataFormat::Ec;
        let decoded: Trace = serde_json::from_slice(&serde_json::to_vec(&trace).unwrap()).unwrap();
        assert_eq!(decoded.metadata_format, MetadataFormat::Ec);
    }

    #[test]
    fn generated_trace_roundtrips_and_reproduces() {
        let trace = Trace::generate(356, 32, true);
        let encoded = serde_json::to_vec(&trace).unwrap();
        let decoded: Trace = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(serde_json::to_vec(&decoded).unwrap(), encoded);
        assert_eq!(
            serde_json::to_vec(&Trace::generate(356, 32, true)).unwrap(),
            encoded
        );
        assert_ne!(
            serde_json::to_vec(&Trace::generate(357, 32, true)).unwrap(),
            encoded
        );
    }
}
