use crate::acl;
use crate::crypto;
use crate::fusefs;
use crate::journal;
use crate::metrics;
use crate::rootfs::{self, RootMountMode};
use crate::scan;
use crate::types::{
    BackendKind, Compression, DiskStatus, FsckReport, HealthReport, IoMode, NodeKind, StorageTier,
    TransactionReport, DEFAULT_DEFERRED_COMMIT_INTERVAL_MS,
    DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS,
};
use crate::{ArgosError, ArgosFs, AutopilotPolicy};
use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const DEFAULT_LOOP_IMAGE_SIZE: u64 = 64 * 1024 * 1024;

mod commands;
mod managed;
mod production;
mod tree;

use commands::{BackendArgs, CacheCommand, Command};

#[derive(Parser)]
#[command(name = "argosfs", version, arg_required_else_help = true)]
#[command(about = "ArgosFS self-driving erasure-coded root filesystem")]
#[command(after_help = "Command groups:
  Setup and discovery: mkfs, scan, inspect-device, inspect-pool, list-devices
  Root filesystem: mount-root, preflight-root, replay-journal, mount-recovery
  Device lifecycle: add-device, drain-device, replace-device, remove-device, reshape
  Maintenance: health, fsck, scrub, rebalance, autopilot, verify-journal, cache
  File and security tools: import-tree, export-tree, put/get/ls/stat, ACL and encryption commands

Use `argosfs help <COMMAND>` for command-specific options. Block-backed commands can reuse a JSON selector with `--pool-config FILE`.")]
struct Cli {
    /// Emit machine-readable JSON where the command supports structured output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

fn mkfs_commit_policy(
    backend: BackendKind,
    strict_durability: bool,
    defer_journal_flush: bool,
    defer_metadata_commit: bool,
    defer_data_flush: bool,
) -> (bool, bool, bool) {
    if strict_durability {
        return (false, false, false);
    }
    if defer_journal_flush || defer_metadata_commit || defer_data_flush {
        return (defer_journal_flush, defer_metadata_commit, defer_data_flush);
    }
    match backend {
        BackendKind::LoopBlock | BackendKind::RawBlock => (true, true, true),
        BackendKind::Host => (false, false, false),
    }
}

pub fn run() -> Result<()> {
    let Cli { command, json } = Cli::parse();
    match command {
        Command::Managed { command } => managed::run(command)?,
        Command::Mkfs {
            root,
            storage,
            image_size,
            pool_name,
            disks,
            k,
            m,
            chunk_size,
            compression,
            compression_level,
            strict_durability,
            defer_journal_flush,
            defer_metadata_commit,
            defer_data_flush,
            deferred_commit_interval_ms,
            deferred_commit_max_transactions,
            paged_metadata,
            legacy_metadata,
            force,
        } => {
            let storage = storage.resolve(BackendKind::Host)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                if legacy_metadata || paged_metadata {
                    bail!(
                        "obsolete metadata format selector; only segmented metadata is supported"
                    );
                }
                if disks.is_some()
                    || defer_journal_flush
                    || defer_metadata_commit
                    || defer_data_flush
                {
                    bail!("host disk count and obsolete journal deferral options are not valid for block pools");
                }
                let label = pool_name
                    .or_else(|| storage.pool.clone())
                    .unwrap_or_else(|| "argosfs-root".into());
                if chunk_size != 65536 {
                    bail!("the segmented engine uses fixed 64 KiB data blocks");
                }
                if force {
                    eprintln!("--force does not erase existing pools; use empty devices");
                }
                production::mkfs(
                    storage,
                    k,
                    m,
                    image_size,
                    &label,
                    compression,
                    compression_level,
                )?;
                return Ok(());
            }
            let (defer_journal_flush, defer_metadata_commit, defer_data_flush) = mkfs_commit_policy(
                storage.backend,
                strict_durability,
                defer_journal_flush,
                defer_metadata_commit,
                defer_data_flush,
            );
            let _ = (defer_journal_flush, defer_metadata_commit, defer_data_flush);
            reject_option(paged_metadata, "--paged-metadata", BackendKind::Host)?;
            reject_option(legacy_metadata, "--legacy-metadata", BackendKind::Host)?;
            reject_option(image_size.is_some(), "--image-size", BackendKind::Host)?;
            reject_option(
                pool_name.is_some() || storage.pool.is_some(),
                "--pool-name/pool config identity",
                BackendKind::Host,
            )?;
            if deferred_commit_interval_ms != DEFAULT_DEFERRED_COMMIT_INTERVAL_MS
                || deferred_commit_max_transactions != DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS
            {
                bail!("the segmented engine commits certified transactions synchronously");
            }
            let root = root.context("host mkfs requires ROOT")?;
            let count = disks.unwrap_or(6);
            if k == 0 || k.checked_add(m) != Some(count) {
                bail!("--disks must equal --k + --m for a host volume");
            }
            if chunk_size != 65536 {
                bail!("the segmented engine uses fixed 64 KiB data blocks");
            }
            production::mkfs_host(
                &root,
                count,
                k as u32,
                m as u32,
                None,
                compression,
                compression_level,
                force,
            )?;
        }
        Command::UpgradeIntegrity { .. } | Command::UpgradePagedMetadata { .. } => {
            bail!("old-format upgrades have been removed; format a fresh segmented pool");
        }
        Command::Scan { storage } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let paths = backend_paths(storage.backend, storage.images, storage.devices)?;
            let report = match storage.backend {
                BackendKind::LoopBlock => scan::scan_images(&paths),
                BackendKind::RawBlock => scan::scan_devices(&paths),
                BackendKind::Host => bail!("scan is only supported for loop/raw backends"),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for device in report {
                    println!(
                        "{} valid={} pool={} disk={} generation={} clean={}{}",
                        device.path.display(),
                        device.valid,
                        device.pool_uuid.unwrap_or_else(|| "-".to_string()),
                        device.disk_id.unwrap_or_else(|| "-".to_string()),
                        device
                            .generation
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                        device
                            .clean
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "-".to_string()),
                        device
                            .error
                            .map(|err| format!(" error={err}"))
                            .unwrap_or_default()
                    );
                }
            }
        }
        Command::InspectDevice { path, backend } => {
            let (superblock, label) = crate::raw_store::inspect_device(backend, path)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "superblock": {
                        "pool_uuid": superblock.pool_uuid.to_string(),
                        "device_uuid": superblock.device_uuid.to_string(),
                        "disk_id": superblock.disk_id,
                        "disk_index": superblock.disk_index,
                        "k": superblock.k,
                        "m": superblock.m,
                        "codec_id": superblock.codec_id(),
                        "chunk_size": superblock.chunk_size,
                        "generation": superblock.generation,
                        "clean": superblock.clean,
                        "journal": {"offset": superblock.journal.offset, "length": superblock.journal.length},
                        "metadata": {"offset": superblock.metadata.offset, "length": superblock.metadata.length},
                        "allocator": {"offset": superblock.allocator.offset, "length": superblock.allocator.length},
                        "data": {"offset": superblock.data.offset, "length": superblock.data.length},
                        "backup_superblock_offset": superblock.backup_superblock_offset,
                        "label": superblock.label
                    },
                    "label": {
                        "pool_uuid": label.pool_uuid.to_string(),
                        "device_uuid": label.device_uuid.to_string(),
                        "disk_id": label.disk_id,
                        "disk_index": label.disk_index,
                        "generation": label.generation,
                        "label": label.label
                    }
                }))?
            );
        }
        Command::InspectPool { storage } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let pool = production::open(storage, true)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "pool_uuid":pool.pool_uuid,"pool_name":pool.label(),"layout":pool.layout,
                    "available":pool.available,"epoch":pool.metadata_epoch(),"capacity":pool.fs.capacity_usage()?,
                    "metadata_backed_bytes":pool.metadata_backed_bytes()
                }))?
            );
        }
        Command::Cache { command } => run_cache_command(command, json)?,
        Command::ListDevices { storage } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let pool = production::open(storage, true)?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"members":pool.layout.devices,"available":pool.available,"capacity":pool.fs.capacity_usage()?})
                )?
            );
        }
        Command::AddDevice {
            storage,
            device,
            image_size,
            force,
        } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let backend = storage.backend;
            let _ = force;
            let pool = production::open(storage, false)?;
            production::new_member(backend, &device, image_size)?;
            let before = pool.available.clone();
            let k = u32::try_from(pool.layout.data_shards + 1)?;
            let m = u32::try_from(pool.layout.parity_shards)?;
            let pool = pool.reconfigure(&[device], &[], k, m, None)?;
            let id = pool
                .available
                .iter()
                .find(|d| !before.contains(d))
                .context("new member missing")?;
            println!("{}", json!({"disk_id":id,"epoch":pool.metadata_epoch()}));
        }
        Command::DrainDevice { storage, device } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let mut pool = production::open(storage, false)?;
            let migrated = production::evacuate(&mut pool, &device)?;
            println!("{}", json!({"disk_id":device,"migrated_objects":migrated}));
        }
        Command::ReplaceDevice {
            storage,
            old,
            new,
            image_size,
            force,
        } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let backend = storage.backend;
            let _ = force;
            let pool = production::open(storage, true)?;
            production::new_member(backend, &new, image_size)?;
            if !pool.available.contains(&old) {
                let (pool, report) = pool.replace_missing(&old, new)?;
                println!(
                    "{}",
                    json!({"disk_id":old,"epoch":pool.metadata_epoch(),"objects":report.objects})
                );
            } else {
                if pool.available.len() != pool.layout.devices.len() {
                    bail!("replacement of a present member requires complete membership");
                }
                let before = pool.available.clone();
                let k = u32::try_from(pool.layout.data_shards)?;
                let m = u32::try_from(pool.layout.parity_shards)?;
                let mut pool = pool.reconfigure(&[new], &[], k + 1, m, None)?;
                let new_id = pool
                    .available
                    .iter()
                    .find(|id| !before.contains(id))
                    .context("replacement member missing")?
                    .clone();
                let migrated = production::evacuate(&mut pool, &old)?;
                let pool = pool.reconfigure(&[], std::slice::from_ref(&old), k, m, None)?;
                println!(
                    "{}",
                    json!({"old_disk_id":old,"new_disk_id":new_id,"migrated_objects":migrated,"epoch":pool.metadata_epoch()})
                );
            }
        }
        Command::RemoveDevice { storage, device } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let mut pool = production::open(storage, false)?;
            let target = production::evacuation_layout(&pool, &device)?;
            let migrated = production::evacuate(&mut pool, &device)?;
            let pool = pool.reconfigure(
                &[],
                std::slice::from_ref(&device),
                u32::try_from(target.data_shards)?,
                u32::try_from(target.parity_shards)?,
                None,
            )?;
            println!(
                "{}",
                json!({"disk_id":device,"migrated_objects":migrated,"epoch":pool.metadata_epoch()})
            );
        }
        Command::Mount {
            root,
            mountpoint,
            foreground,
            option,
            metrics_listen,
        } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let mode = if option.iter().flat_map(|s| s.split(',')).any(|s| s == "ro") {
                    RootMountMode::ReadOnly
                } else {
                    RootMountMode::ReadWrite
                };
                let report = production::report(&pool, pool.backend_kind(), mode);
                if !report.ok {
                    bail!("mount preflight failed: {}", report.errors.join("; "));
                }
                let mut options = option;
                if !options
                    .iter()
                    .flat_map(|s| s.split(','))
                    .any(|s| matches!(s, "dev" | "nodev"))
                {
                    options.push("nodev".into());
                }
                if !options
                    .iter()
                    .flat_map(|s| s.split(','))
                    .any(|s| matches!(s, "suid" | "nosuid"))
                {
                    options.push("nosuid".into());
                }
                return production::mount_root(
                    pool,
                    mode,
                    &mountpoint,
                    &options,
                    None,
                    metrics_listen.as_deref(),
                );
            }
            fusefs::mount_with_metrics(
                root,
                mountpoint,
                foreground,
                option,
                metrics_listen.as_deref(),
            )?;
        }
        Command::MountRoot {
            storage,
            target,
            mode,
            foreground,
            option,
            metrics_listen,
            control_socket,
        } => {
            let _ = foreground;
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let backend = storage.backend;
            let pool = production::open(storage, true)?;
            let report = production::report(&pool, backend, mode);
            if !report.ok {
                bail!("root preflight failed: {}", report.errors.join("; "));
            }
            production::mount_root(
                pool,
                mode,
                &target,
                &root_mount_options(option),
                control_socket.as_deref(),
                metrics_listen.as_deref(),
            )?;
        }
        Command::PreflightRoot { storage, mode } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let backend = storage.backend;
            let pool = production::open(storage, true)?;
            let report = production::report(&pool, backend, mode);
            print_preflight_report(&report, json)?;
            if !report.ok {
                bail!("root preflight failed: {}", report.errors.join("; "));
            }
        }
        Command::ReplayJournal { storage } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let mut pool = production::open(storage, false)?;
            pool.fs.sync()?;
            println!(
                "{}",
                json!({"metadata_source":"certified-root","last_valid_txid":pool.fs.txid(),"invalid_entries":0,"replayed":false})
            );
        }
        Command::MountRecovery { storage, target } => {
            let storage = storage.resolve(BackendKind::LoopBlock)?;
            let backend = storage.backend;
            let pool = production::open(storage, true)?;
            let report = production::report(&pool, backend, RootMountMode::Recovery);
            if !report.ok {
                bail!("root preflight failed: {}", report.errors.join("; "));
            }
            production::mount_root(
                pool,
                RootMountMode::Recovery,
                &target,
                &["ro".into(), "nosuid".into(), "nodev".into()],
                None,
                None,
            )?;
        }
        Command::Put { root, local, path } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                return production::put(&mut pool, &local, &path);
            }
            let fs = ArgosFs::open(root)?;
            let data = fs::read(&local).with_context(|| format!("read {}", local.display()))?;
            let mode = fs::metadata(&local)
                .map(|m| m.permissions().mode() & 0o7777)
                .unwrap_or(0o644);
            fs.write_file(&path, &data, mode)?;
        }
        Command::Get { root, path, local } => {
            if let Some(pool) = production::open_location(&root, true)? {
                // Resolve and check source before creating/truncating host output.
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                if pool.fs.stat("live", id)?.kind
                    != crate::storage::raw::paged_metadata::objects::NamespaceKind::File
                {
                    bail!("get source is not a file");
                }
                if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent)?;
                }
                let mut out = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(local)
                    .context("get destination must not already exist")?;
                production::copy_out(&pool, &path, &mut out)?;
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            let data = fs.read_file(&path, true)?;
            if let Some(parent) = local.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(local, data)?;
        }
        Command::Cat { root, path } => {
            if let Some(pool) = production::open_location(&root, true)? {
                return production::copy_out(&pool, &path, &mut io::stdout().lock());
            }
            let fs = ArgosFs::open(root)?;
            let file_bytes = fs.read_file(&path, true)?;
            io::copy(&mut file_bytes.as_slice(), &mut io::stdout().lock())?;
        }
        Command::Ls { root, path } => {
            if let Some(pool) = production::open_location(&root, true)? {
                return production::list(&pool, &path, json);
            }
            let fs = ArgosFs::open(root)?;
            let ino = fs.resolve_path(&path, true)?;
            let entries = fs.readdir(ino)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else {
                for entry in entries
                    .into_iter()
                    .filter(|entry| entry.name != "." && entry.name != "..")
                {
                    println!(
                        "{}\t{}\t{:o}\t{}",
                        entry.attr.ino,
                        kind_name(&entry.attr.kind),
                        entry.attr.mode,
                        entry.name
                    );
                }
            }
        }
        Command::Stat { root, path } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), false)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&pool.fs.stat("live", id)?)?
                );
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&fs.attr_path(&path, false)?)?
            );
        }
        Command::Rm { root, path } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let (parent, name) = pool.fs.resolve_parent("live", path.as_bytes())?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.unlink("live", parent, name)?;
                pool.fs.maintenance_step()?;
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            match fs.unlink_path(&path) {
                Ok(()) => {}
                Err(ArgosError::IsDirectory(_)) => fs.rmdir_path(&path)?,
                Err(err) => return Err(err.into()),
            }
        }
        Command::Mkdir { root, path, mode } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let (parent, name) = pool.fs.resolve_parent("live", path.as_bytes())?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.create(
                    "live",
                    parent,
                    name,
                    crate::storage::raw::paged_metadata::objects::NamespaceKind::Directory,
                    mode,
                    unsafe { libc::geteuid() },
                    unsafe { libc::getegid() },
                )?;
                return Ok(());
            }
            ArgosFs::open(root)?.mkdir(&path, mode)?;
        }
        Command::Mknod {
            root,
            path,
            mode,
            rdev,
        } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let (parent, name) = pool.fs.resolve_parent("live", path.as_bytes())?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.mknod(
                    "live",
                    parent,
                    name,
                    mode,
                    0,
                    u32::try_from(rdev)?,
                    unsafe { libc::geteuid() },
                    unsafe { libc::getegid() },
                )?;
                return Ok(());
            }
            ArgosFs::open(root)?.mknod_path(&path, mode, rdev)?;
        }
        Command::Symlink { root, target, link } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let (parent, name) = pool.fs.resolve_parent("live", link.as_bytes())?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.symlink(
                    "live",
                    parent,
                    name,
                    target.as_bytes(),
                    unsafe { libc::geteuid() },
                    unsafe { libc::getegid() },
                )?;
                return Ok(());
            }
            ArgosFs::open(root)?.symlink_path(&target, &link)?;
        }
        Command::Rename { root, old, new } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let (a, old) = pool.fs.resolve_parent("live", old.as_bytes())?;
                let (b, new) = pool.fs.resolve_parent("live", new.as_bytes())?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.rename("live", a, old, b, new)?;
                return Ok(());
            }
            ArgosFs::open(root)?.rename_path(&old, &new)?;
        }
        Command::Chmod { root, path, mode } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.set_attributes("live", id, Some(mode), None, None)?;
                return Ok(());
            }
            ArgosFs::open(root)?.chmod_path(&path, mode)?;
        }
        Command::Truncate { root, path, size } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.truncate("live", id, size, &pool.layout)?;
                return Ok(());
            }
            ArgosFs::open(root)?.truncate_path(&path, size)?;
        }
        Command::Quota { root, path } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                let (limit_bytes, used_bytes) = pool.fs.directory_quota("live", id)?;
                println!(
                    "{}",
                    json!({"path":path,"limit_bytes":limit_bytes,"used_bytes":used_bytes,"available_bytes":limit_bytes.map(|limit|limit.saturating_sub(used_bytes))})
                );
                return Ok(());
            }
            let (limit_bytes, used_bytes) = ArgosFs::open(root)?.directory_quota(&path)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": path,
                    "limit_bytes": limit_bytes,
                    "used_bytes": used_bytes,
                    "available_bytes": limit_bytes.map(|limit| limit.saturating_sub(used_bytes)),
                }))?
            );
        }
        Command::SetQuota { root, path, size } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.set_directory_quota("live", id, Some(size))?;
                let (limit_bytes, used_bytes) = pool.fs.directory_quota("live", id)?;
                println!(
                    "{}",
                    json!({"path":path,"limit_bytes":limit_bytes,"used_bytes":used_bytes,"available_bytes":limit_bytes.map(|limit|limit.saturating_sub(used_bytes))})
                );
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            fs.set_directory_quota(&path, size)?;
            let (_, used_bytes) = fs.directory_quota(&path)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "path": path,
                    "limit_bytes": size,
                    "used_bytes": used_bytes,
                    "available_bytes": size.saturating_sub(used_bytes),
                }))?
            );
        }
        Command::ClearQuota { root, path } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.set_directory_quota("live", id, None)?;
                return Ok(());
            }
            ArgosFs::open(root)?.clear_directory_quota(&path)?;
        }
        Command::ImportTree { storage, args } => {
            let storage = storage.resolve(BackendKind::Host)?;
            let backend = storage.backend;
            let (root, source, dest) = import_args(backend, args)?;
            validate_root_backend(root.as_deref(), backend)?;
            if backend != BackendKind::Host {
                let mut pool = production::open(storage, false)?;
                production::import_tree(&mut pool, &source, &dest)?;
            } else {
                let root = root.context("host import-tree requires ROOT")?;
                let mut pool = production::open_location(&root, false)?
                    .context("ROOT is not a segmented host volume; run `argosfs mkfs` first")?;
                production::import_tree(&mut pool, &source, &dest)?;
                pool.fs.sync()?;
            }
        }
        Command::ExportTree { storage, args } => {
            let storage = storage.resolve(BackendKind::Host)?;
            let backend = storage.backend;
            let (root, dest) = export_args(backend, args)?;
            validate_root_backend(root.as_deref(), backend)?;
            if backend != BackendKind::Host {
                let pool = production::open(storage, true)?;
                production::export_tree(&pool, &dest)?;
            } else {
                let root = root.context("host export-tree requires ROOT")?;
                let pool = production::open_location(&root, true)?
                    .context("ROOT is not a segmented host volume")?;
                production::export_tree(&pool, &dest)?;
            }
        }
        Command::AddDisk {
            root,
            path,
            tier,
            weight,
            capacity_bytes,
            rebalance,
        } => {
            let id =
                ArgosFs::open(root)?.add_disk(path, tier, weight, capacity_bytes, rebalance)?;
            println!("{id}");
        }
        Command::ProbeDisks { root, disk_id } => {
            let probes = ArgosFs::open(root)?.refresh_disk_probe(disk_id.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&probes)?);
        }
        Command::RefreshSmart { root, disk_id } => {
            let updates = ArgosFs::open(root)?.refresh_smart_health(disk_id.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&updates)?);
        }
        Command::RemoveDisk { root, disk_id } => {
            let rewritten = ArgosFs::open(root)?.remove_disk(&disk_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"disk_id": disk_id, "rewritten_files": rewritten})
                )?
            );
        }
        Command::MarkDisk {
            root,
            disk_id,
            status,
        } => {
            ArgosFs::open(root)?.mark_disk(&disk_id, status)?;
        }
        Command::SetHealth {
            root,
            disk_id,
            reallocated_sectors,
            pending_sectors,
            crc_errors,
            io_errors,
            latency_ms,
            wear_percent,
            temperature_c,
            smart_status_failed,
        } => {
            let fs = ArgosFs::open(root)?;
            let meta = fs.metadata_snapshot();
            let mut health = meta
                .disks
                .get(&disk_id)
                .map(|disk| disk.health.clone())
                .with_context(|| format!("unknown disk {disk_id}"))?;
            let observations = crate::health::SmartCounterObservations {
                reallocated_sectors: reallocated_sectors.is_some(),
                crc_errors: crc_errors.is_some(),
                io_errors: io_errors.is_some(),
            };
            if let Some(value) = reallocated_sectors {
                health.reallocated_sectors = value;
            }
            if let Some(value) = pending_sectors {
                health.pending_sectors = value;
            }
            if let Some(value) = crc_errors {
                health.crc_errors = value;
            }
            if let Some(value) = io_errors {
                health.io_errors = value;
            }
            if let Some(value) = latency_ms {
                health.latency_ms = value;
            }
            if let Some(value) = wear_percent {
                health.wear_percent = value;
            }
            if let Some(value) = temperature_c {
                health.temperature_c = value;
            }
            if let Some(value) = smart_status_failed {
                health.smart_status_failed = value;
            }
            fs.set_disk_health_overrides(&disk_id, health, observations)?;
        }
        Command::Health { root } => {
            if let Some(pool) = production::open_location(&root, true)? {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"pool_uuid":pool.pool_uuid,"epoch":pool.metadata_epoch(),"members":pool.layout.devices,"available":pool.available,"degraded":pool.available.len()!=pool.layout.devices.len(),"capacity":pool.fs.capacity_usage()?,"metadata_address_bytes":pool.metadata_address_bytes(),"metadata_backed_bytes":pool.metadata_backed_bytes()})
                    )?
                );
                return Ok(());
            }
            let report = ArgosFs::open(root)?.health_report();
            print_health_report(&report, json, false)?;
        }
        Command::Fsck {
            mut root,
            storage,
            repair,
            remove_orphans,
        } => {
            let storage = storage.resolve_location(&mut root)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                let mut pool = production::open(storage, true)?;
                if repair {
                    for (_, result) in pool.fs.repair_metadata_members()? {
                        result.map_err(anyhow::Error::msg)?;
                    }
                }
                if remove_orphans {
                    if pool.available.len() != pool.layout.devices.len() {
                        bail!("orphan removal requires all configured members");
                    }
                    loop {
                        pool.ensure_metadata_headroom(512)?;
                        if pool.fs.recover_orphans("live", 128)? == 0 {
                            break;
                        }
                    }
                }
                let audit = pool.fs.audit()?;
                let scrub = if repair {
                    Some(production::scrub(&mut pool)?)
                } else {
                    None
                };
                if repair || remove_orphans {
                    pool.fs.sync()?;
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"metadata_audit":audit,"scrub":scrub}))?
                );
                if scrub.is_some_and(|p| p.failed != 0) {
                    bail!("scrub detected unrecoverable objects");
                }
                return Ok(());
            }
            let fs = open_backend(
                root,
                storage.backend,
                storage.images,
                storage.devices,
                repair || remove_orphans,
            )?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            let mut report = fs.fsck(repair, remove_orphans)?;
            if repair || remove_orphans {
                fs.sync()?;
                report.journals_reset = fs.reset_stale_journals()?;
                fs.finish_maintenance_verification(&mut report);
            }
            print_fsck_report(&report, json)?;
        }
        Command::Scrub {
            mut root,
            storage,
            member,
        } => {
            let storage = storage.resolve_location(&mut root)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                let mut pool = production::open(storage, true)?;
                if member.is_some() {
                    bail!("use managed replace-members for missing members; targeted scrub is not yet exposed");
                }
                let progress = production::scrub(&mut pool)?;
                println!("{}", serde_json::to_string_pretty(&progress)?);
                if progress.failed != 0 {
                    bail!("scrub detected unrecoverable objects");
                }
                return Ok(());
            }
            let fs = open_backend(root, storage.backend, storage.images, storage.devices, true)?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            let mut report = if let Some(member_id) = member {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event": "member-rebuild-start",
                        "member": member_id,
                        "warning": "targeted member rebuild; other shards are not verified"
                    })
                );
                fs.repair_member_shards(&member_id, |done, total, report| {
                    // Flush one durable progress record per batch. Long repairs
                    // retain useful counters even when an external timeout
                    // terminates the process before final JSON is printed.
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "event": "member-rebuild-progress",
                            "member": member_id,
                            "files_processed": done,
                            "files_total": total,
                            "files_repaired": report.repaired_files,
                            "shards_reconstructed": report.reconstructed_shards,
                            "repair_bytes_written": report.repair_bytes_written,
                            "errors": report.errors.len()
                        })
                    );
                })?
            } else {
                fs.scrub_with_progress(|done, total, report| {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "event": "full-scrub-progress",
                            "inodes_processed": done,
                            "inodes_total": total,
                            "files_checked": report.files_checked,
                            "files_repaired": report.repaired_files,
                            "shards_reconstructed": report.reconstructed_shards,
                            "repair_bytes_written": report.repair_bytes_written,
                            "errors": report.errors.len()
                        })
                    );
                })?
            };
            fs.sync()?;
            fs.finish_maintenance_verification(&mut report);
            print_fsck_report(&report, json)?;
        }
        Command::Rebalance {
            mut root,
            storage,
            member,
            max_shards,
            path,
            min_inode,
            max_inode,
            prefer_data,
        } => {
            let storage = storage.resolve_location(&mut root)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                if path.is_some()
                    || min_inode.is_some()
                    || max_inode.is_some()
                    || prefer_data
                    || max_shards.is_some()
                {
                    bail!("member/path/shard-filtered legacy rebalance is not supported by the object graph");
                }
                let mut pool = production::open(storage, false)?;
                if member
                    .as_ref()
                    .is_some_and(|id| !pool.layout.devices.contains(id))
                {
                    bail!("unknown member");
                }
                let rewritten = production::reencode(&mut pool, member.as_deref())?;
                println!(
                    "{}",
                    json!({"rewritten_objects":rewritten,"layout":pool.layout})
                );
                return Ok(());
            }
            if storage.backend == BackendKind::Host && member.is_some() {
                bail!("--member is only supported for raw/loop storage");
            }
            let fs = open_backend(root, storage.backend, storage.images, storage.devices, true)?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            if let Some(member) = member {
                let report = fs.rebalance_member_with_options(
                    &member,
                    max_shards.unwrap_or(usize::MAX),
                    &crate::volume::MemberBalanceOptions {
                        path,
                        min_inode,
                        max_inode,
                        prefer_data,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                let rewritten = fs.rebalance()?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({"rewritten_files": rewritten})
                    )?
                );
            }
        }
        Command::Reshape {
            mut root,
            storage,
            k,
            m,
            max_files,
        } => {
            let storage = storage.resolve_location(&mut root)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                if max_files.is_some() {
                    bail!("segmented reshape does not support a file-count budget");
                }
                let mut pool = production::open(storage, false)?;
                if k.checked_add(m) != Some(pool.layout.devices.len()) || k == 0 {
                    bail!("reshape must use every current member");
                }
                if pool.layout.data_shards != k || pool.layout.parity_shards != m {
                    pool =
                        pool.reconfigure(&[], &[], u32::try_from(k)?, u32::try_from(m)?, None)?;
                }
                let migrated = production::reencode(&mut pool, None)?;
                println!(
                    "{}",
                    json!({"epoch":pool.metadata_epoch(),"layout":pool.layout,"rewritten_objects":migrated})
                );
                return Ok(());
            }
            let fs = open_backend(root, storage.backend, storage.images, storage.devices, true)?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            let report = fs.reshape_layout(k, m, max_files)?;
            fs.sync()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Autopilot {
            root,
            policy,
            once,
            dry_run,
            explain,
            interval,
        } => loop {
            if let Some(mut pool) = production::open_location(&root, true)? {
                let autopilot_policy = policy
                    .as_deref()
                    .map(AutopilotPolicy::load_json)
                    .transpose()?
                    .unwrap_or_default();
                let report =
                    production::autopilot(&mut pool, &autopilot_policy, dry_run || explain)?;
                print_autopilot_report(&report, json)?;
                drop(pool);
                if once || dry_run || explain {
                    break;
                }
                thread::sleep(Duration::from_secs(interval));
                continue;
            }
            let fs = ArgosFs::open(&root)?;
            let autopilot_policy = load_autopilot_policy(&root, policy.as_deref())?;
            let report = if dry_run || explain {
                fs.autopilot_dry_run_with_policy(autopilot_policy)?
            } else {
                fs.autopilot_once_with_policy(autopilot_policy)?
            };
            print_autopilot_report(&report, json)?;
            if once {
                break;
            }
            if dry_run || explain {
                break;
            }
            thread::sleep(Duration::from_secs(interval));
        },
        Command::Snapshot { root, name } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                pool.ensure_metadata_headroom(512)?;
                pool.fs.fork_view("live", &name, false)?;
                println!("{name}");
                return Ok(());
            }
            let path = ArgosFs::open(root)?.snapshot(&name)?;
            println!("{}", path.display());
        }
        Command::EnableEncryption {
            root,
            passphrase,
            key_file,
            passphrase_stdin,
            reencrypt,
        } => {
            let passphrase =
                zeroize::Zeroizing::new(load_passphrase(passphrase, key_file, passphrase_stdin)?);
            if let Some(mut pool) = production::open_location(&root, false)? {
                if pool.fs.active_key_epoch()?.is_some() {
                    bail!("encryption is already enabled; use managed add-key-epoch for explicit rotation");
                }
                pool.ensure_metadata_headroom(512)?;
                // A populated plaintext pool is converted in place by the
                // ordinary resumable rekey sweep; an empty one simply gains
                // its first epoch.
                let layout = pool.layout.clone();
                let report = pool.fs.convert_plaintext(&passphrase, layout)?;
                pool.fs.sync()?;
                println!(
                    "{}",
                    json!({
                        "encryption_enabled": true,
                        "active_key_epoch": report.epoch,
                        "rewritten_objects": if reencrypt { report.rekeyed } else { 0 },
                        "scanned_objects": report.scanned,
                        "damaged_objects": report.damaged
                    })
                );
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            fs.enable_encryption(&passphrase)?;
            std::env::set_var("ARGOSFS_KEY", passphrase.as_str());
            let rewritten = if reencrypt { fs.rebalance()? } else { 0 };
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"encryption_enabled": true, "rewritten_files": rewritten})
                )?
            );
        }
        Command::EncryptionStatus { root } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let active = pool.fs.active_key_epoch()?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"enabled":active.is_some(),"active_key_epoch":active,"registered_key_epochs":pool.fs.registered_key_epochs()?,"locked_key_epochs":pool.fs.locked_key_epochs()?})
                    )?
                );
                return Ok(());
            }
            let meta = ArgosFs::open(root)?.metadata_snapshot();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "enabled": meta.encryption.enabled,
                    "kdf": meta.encryption.kdf,
                    "encrypted_blocks": meta
                        .inodes
                        .values()
                        .flat_map(|inode| inode.blocks.iter())
                        .filter(|block| block.encrypted)
                        .count()
                }))?
            );
        }
        Command::SetIoMode {
            root,
            storage,
            mode,
            direct_io,
            no_zero_copy,
            no_numa,
        } => {
            let storage = storage.resolve(BackendKind::Host)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            let fs = open_backend(root, storage.backend, storage.images, storage.devices, true)?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            fs.set_io_policy(
                mode,
                direct_io || mode == IoMode::Direct,
                !no_zero_copy,
                !no_numa,
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&fs.metadata_snapshot().config)?
            );
        }
        Command::Prometheus { root, listen } => {
            if let Some(pool) = production::open_location(&root, true)? {
                metrics::serve_managed(pool.fs, &listen)?;
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            metrics::serve(fs, &listen)?;
        }
        Command::SetPosixAcl {
            root,
            path,
            acl,
            default_acl,
        } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                let name = if default_acl {
                    acl::POSIX_ACL_DEFAULT_XATTR
                } else {
                    acl::POSIX_ACL_ACCESS_XATTR
                };
                pool.ensure_metadata_headroom(512)?;
                pool.fs.setxattr(
                    "live",
                    id,
                    name,
                    &acl::posix_acl_to_xattr(&acl::parse_posix_acl(&acl)?),
                )?;
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            fs.set_posix_acl_path(&path, default_acl, acl::parse_posix_acl(&acl)?)?;
        }
        Command::GetPosixAcl {
            root,
            path,
            default_acl,
        } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                let name = if default_acl {
                    acl::POSIX_ACL_DEFAULT_XATTR
                } else {
                    acl::POSIX_ACL_ACCESS_XATTR
                };
                let acl = match pool.fs.getxattr("live", id, name) {
                    Ok(bytes) => acl::parse_posix_acl_xattr(&bytes)?,
                    Err(ArgosError::NoData(_)) => Default::default(),
                    Err(e) => return Err(e.into()),
                };
                println!("{}", acl::format_posix_acl(&acl));
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            let acl = fs
                .get_posix_acl_path(&path, default_acl)?
                .unwrap_or_default();
            println!("{}", acl::format_posix_acl(&acl));
        }
        Command::SetNfs4Acl {
            root,
            path,
            acl_json,
        } => {
            if let Some(mut pool) = production::open_location(&root, false)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                pool.ensure_metadata_headroom(512)?;
                pool.fs.setxattr(
                    "live",
                    id,
                    acl::NFS4_ACL_XATTR,
                    &serde_json::to_vec(&acl::parse_nfs4_acl_json(&load_inline_or_file(
                        &acl_json,
                    )?)?)?,
                )?;
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            let acl_json = load_inline_or_file(&acl_json)?;
            fs.set_nfs4_acl_path(&path, acl::parse_nfs4_acl_json(&acl_json)?)?;
        }
        Command::GetNfs4Acl { root, path } => {
            if let Some(pool) = production::open_location(&root, true)? {
                let id = pool.fs.resolve_path("live", path.as_bytes(), true)?;
                let acl = match pool.fs.getxattr("live", id, acl::NFS4_ACL_XATTR) {
                    Ok(bytes) => serde_json::from_slice(&bytes)?,
                    Err(ArgosError::NoData(_)) => Default::default(),
                    Err(e) => return Err(e.into()),
                };
                println!("{}", acl::nfs4_to_json(&acl)?);
                return Ok(());
            }
            let fs = ArgosFs::open(root)?;
            let acl = fs.get_nfs4_acl_path(&path)?.unwrap_or_default();
            println!("{}", acl::nfs4_to_json(&acl)?);
        }
        Command::VerifyJournal { root, storage } => {
            let default_backend = if root.is_some() {
                BackendKind::Host
            } else {
                BackendKind::LoopBlock
            };
            let storage = storage.resolve(default_backend)?;
            validate_root_backend(root.as_deref(), storage.backend)?;
            if storage.backend != BackendKind::Host {
                let pool = production::open(storage, true)?;
                pool.fs.audit()?;
                println!(
                    "{}",
                    json!({"metadata_source":"certified-root","last_valid_txid":pool.fs.txid(),"invalid_entries":0,"verified":true})
                );
                return Ok(());
            }
            let fs = open_backend(
                root,
                storage.backend,
                storage.images,
                storage.devices,
                false,
            )?;
            validate_requested_pool(&fs, storage.pool.as_deref())?;
            let report = fs.transaction_report()?;
            print_transaction_report(&report, json)?;
            if report.invalid_entries > 0 || report.double_write_mismatches > 0 {
                bail!(
                    "journal verification failed: invalid_entries={} double_write_mismatches={}",
                    report.invalid_entries,
                    report.double_write_mismatches
                );
            }
        }
        Command::CompactJournal { root } => {
            if let Some(pool) = production::open_location(&root, false)? {
                let pool = pool.compact_metadata()?;
                println!(
                    "{}",
                    json!({"epoch":pool.metadata_epoch(),"txid":pool.fs.txid(),"metadata_backed_bytes":pool.metadata_backed_bytes()})
                );
                return Ok(());
            }
            journal::compact_journal(&root)?;
            let report = ArgosFs::audit_transactions(root)?;
            print_transaction_report(&report, json)?;
            if report.invalid_entries > 0 || report.double_write_mismatches > 0 {
                bail!(
                    "journal verification failed after compaction: invalid_entries={} double_write_mismatches={}",
                    report.invalid_entries,
                    report.double_write_mismatches
                );
            }
        }
    }
    Ok(())
}

fn require_paths(paths: Vec<PathBuf>, message: &str) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        bail!("{message}");
    }
    Ok(paths)
}

fn load_autopilot_policy(root: &Path, requested: Option<&Path>) -> Result<AutopilotPolicy> {
    if let Some(path) = requested {
        return Ok(AutopilotPolicy::load_json(path)?);
    }
    let default_path = AutopilotPolicy::default_path(root);
    Ok(AutopilotPolicy::load_optional_json(&default_path)?.unwrap_or_default())
}

fn backend_paths(
    backend: BackendKind,
    images: Vec<PathBuf>,
    devices: Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    match backend {
        BackendKind::Host => bail!("host backend uses a volume ROOT, not --images/--devices"),
        BackendKind::LoopBlock => require_paths(images, "loop backend requires --images"),
        BackendKind::RawBlock => {
            if devices.is_empty() {
                let discovered = scan::discover_raw_devices();
                if discovered.is_empty() {
                    bail!("raw scan found no /dev/disk/by-id or /dev/disk/by-uuid candidates; pass --devices explicitly");
                }
                Ok(discovered)
            } else {
                Ok(devices)
            }
        }
    }
}

fn run_cache_command(command: CacheCommand, json: bool) -> Result<()> {
    match command {
        CacheCommand::Info { cache_dir, storage } => {
            let (base, attached) = cache_context(cache_dir, &storage)?;
            let dirs = crate::cache::list_cache_dirs(&base)?;
            let total_files: u64 = dirs.iter().map(|dir| dir.files).sum();
            let total_bytes: u64 = dirs.iter().map(|dir| dir.bytes).sum();
            if structured_json_requested(json) {
                let pools: Vec<_> = dirs
                    .iter()
                    .map(|dir| {
                        json!({
                            "pool_uuid": dir.pool_uuid,
                            "path": dir.path,
                            "files": dir.files,
                            "bytes": dir.bytes,
                            "attached": attached
                                .as_ref()
                                .map(|set| set.contains(&dir.pool_uuid)),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "cache_dir": base,
                        "total_files": total_files,
                        "total_bytes": total_bytes,
                        "pools": pools,
                    }))?
                );
            } else {
                println!("cache dir: {}", base.display());
                println!("{:<38} {:>8} {:>14}  attached", "pool", "files", "bytes");
                for dir in &dirs {
                    let attached = match &attached {
                        Some(set) => set.contains(&dir.pool_uuid).to_string(),
                        None => "unknown".to_string(),
                    };
                    println!(
                        "{:<38} {:>8} {:>14}  {}",
                        dir.pool_uuid, dir.files, dir.bytes, attached
                    );
                }
                println!("total: {} files, {} bytes", total_files, total_bytes);
            }
        }
        CacheCommand::Clear { pool, cache_dir } => {
            let base = cache_dir.unwrap_or_else(ArgosFs::default_cache_base);
            let removed = crate::cache::clear_cache_dir(&base, &pool)?;
            if structured_json_requested(json) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "cache_dir": base,
                        "pool_uuid": pool,
                        "removed": removed.as_ref().map(|dir| json!({
                            "path": dir.path,
                            "files": dir.files,
                            "bytes": dir.bytes,
                        })),
                    }))?
                );
            } else if let Some(dir) = removed {
                println!(
                    "removed {} ({} files, {} bytes)",
                    dir.path.display(),
                    dir.files,
                    dir.bytes
                );
            } else {
                println!(
                    "no cache directory for pool {pool} under {}",
                    base.display()
                );
            }
        }
        CacheCommand::Gc {
            cache_dir,
            keep,
            storage,
        } => {
            let (base, attached) = cache_context(cache_dir, &storage)?;
            let mut keep_set: BTreeSet<String> = keep.into_iter().collect();
            if let Some(attached) = attached {
                keep_set.extend(attached);
            }
            if keep_set.is_empty() {
                bail!(
                    "refusing to remove every cache directory; pass --keep, --devices, or --images"
                );
            }
            let removed = crate::cache::gc_cache_dirs(&base, &keep_set)?;
            if structured_json_requested(json) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "cache_dir": base,
                        "kept": keep_set,
                        "removed": removed
                            .iter()
                            .map(|dir| json!({
                                "pool_uuid": dir.pool_uuid,
                                "path": dir.path,
                                "files": dir.files,
                                "bytes": dir.bytes,
                            }))
                            .collect::<Vec<_>>(),
                    }))?
                );
            } else {
                for dir in &removed {
                    println!(
                        "removed {} ({} files, {} bytes)",
                        dir.path.display(),
                        dir.files,
                        dir.bytes
                    );
                }
                println!(
                    "removed {} cache director{}",
                    removed.len(),
                    if removed.len() == 1 { "y" } else { "ies" }
                );
            }
        }
    }
    Ok(())
}

fn cache_context(
    cache_dir: Option<PathBuf>,
    storage: &BackendArgs,
) -> Result<(PathBuf, Option<BTreeSet<String>>)> {
    let (backend, paths) = cache_storage(storage)?;
    let base = match cache_dir {
        Some(dir) => dir,
        None => match backend {
            BackendKind::LoopBlock => ArgosFs::loop_cache_base(&paths),
            BackendKind::RawBlock | BackendKind::Host => ArgosFs::default_cache_base(),
        },
    };
    let attached = if paths.is_empty() {
        None
    } else {
        let scanned = match backend {
            BackendKind::LoopBlock => scan::scan_images(&paths),
            BackendKind::RawBlock => scan::scan_devices(&paths),
            BackendKind::Host => Vec::new(),
        };
        Some(
            scanned
                .into_iter()
                .filter_map(|device| device.pool_uuid)
                .collect(),
        )
    };
    Ok((base, attached))
}

fn cache_storage(storage: &BackendArgs) -> Result<(BackendKind, Vec<PathBuf>)> {
    if storage.images.is_empty() && storage.devices.is_empty() && storage.pool_config.is_none() {
        return Ok((BackendKind::RawBlock, Vec::new()));
    }
    let resolved = storage.clone().resolve(BackendKind::RawBlock)?;
    let paths = match resolved.backend {
        BackendKind::LoopBlock => resolved.images,
        BackendKind::RawBlock | BackendKind::Host => resolved.devices,
    };
    Ok((resolved.backend, paths))
}

fn open_backend(
    _root: Option<PathBuf>,
    backend: BackendKind,
    images: Vec<PathBuf>,
    devices: Vec<PathBuf>,
    write: bool,
) -> Result<ArgosFs> {
    Ok(match backend {
        BackendKind::Host => {
            // host volumes are segmented pools now; a directory that this
            // function can open is one the retired format wrote
            bail!(
                "this command has no segmented implementation for host volumes; \
                 use the managed pool commands or supply --backend loop/raw"
            )
        }
        BackendKind::LoopBlock => ArgosFs::open_loop(
            &require_paths(images, "loop backend requires --images")?,
            write,
        )?,
        BackendKind::RawBlock => ArgosFs::open_raw(
            &require_paths(devices, "raw backend requires --devices")?,
            write,
        )?,
    })
}

fn import_args(
    backend: BackendKind,
    args: Vec<PathBuf>,
) -> Result<(Option<PathBuf>, PathBuf, String)> {
    match backend {
        BackendKind::Host => {
            if args.len() < 2 || args.len() > 3 {
                bail!("host import-tree syntax: import-tree ROOT SOURCE [DEST]");
            }
            let dest = args
                .get(2)
                .map(|path| path_to_cli_string(path))
                .unwrap_or_else(|| "/".to_string());
            Ok((Some(args[0].clone()), args[1].clone(), dest))
        }
        BackendKind::LoopBlock | BackendKind::RawBlock => {
            if args.is_empty() || args.len() > 2 {
                bail!("block import-tree syntax: import-tree --backend loop|raw --images/--devices SOURCE [DEST]");
            }
            let dest = args
                .get(1)
                .map(|path| path_to_cli_string(path))
                .unwrap_or_else(|| "/".to_string());
            Ok((None, args[0].clone(), dest))
        }
    }
}

fn export_args(backend: BackendKind, args: Vec<PathBuf>) -> Result<(Option<PathBuf>, PathBuf)> {
    match backend {
        BackendKind::Host => {
            if args.len() != 2 {
                bail!("host export-tree syntax: export-tree ROOT DEST");
            }
            Ok((Some(args[0].clone()), args[1].clone()))
        }
        BackendKind::LoopBlock | BackendKind::RawBlock => {
            if args.len() != 1 {
                bail!("block export-tree syntax: export-tree --backend loop|raw --images/--devices DEST");
            }
            Ok((None, args[0].clone()))
        }
    }
}

fn path_to_cli_string(path: &Path) -> String {
    path.as_os_str().to_string_lossy().to_string()
}

fn validate_requested_pool(fs: &ArgosFs, pool: Option<&str>) -> Result<()> {
    let Some(pool) = pool else {
        return Ok(());
    };
    let meta = fs.metadata_snapshot();
    if meta.uuid == pool || meta.raw_pool.pool_name == pool {
        Ok(())
    } else {
        bail!(
            "opened ArgosFS pool is {} ({}) but --pool requested {pool}",
            meta.uuid,
            meta.raw_pool.pool_name
        )
    }
}

fn root_mount_options(mut options: Vec<String>) -> Vec<String> {
    let has_acl = options
        .iter()
        .any(|option| option == "allow_other" || option == "allow_root");
    if !has_acl {
        options.push("allow_other".to_string());
    }
    // fuser defaults FUSE mounts to nosuid. A system root must explicitly
    // opt back into suid semantics so the VFS can honor setuid/setgid bits
    // and security.capability file capabilities (for example snap-confine).
    let has_suid_policy = options
        .iter()
        .any(|option| option == "suid" || option == "nosuid");
    if !has_suid_policy && unsafe { libc::geteuid() } == 0 {
        options.push("suid".to_string());
    }
    options
}

fn load_passphrase(
    passphrase: Option<String>,
    key_file: Option<PathBuf>,
    passphrase_stdin: bool,
) -> Result<String> {
    if passphrase.is_some() as u8 + key_file.is_some() as u8 + passphrase_stdin as u8 > 1 {
        bail!("choose only one of --passphrase, --key-file, or --passphrase-stdin");
    }
    if let Some(passphrase) = passphrase {
        eprintln!("warning: --passphrase is visible in argv and shell history; prefer --key-file or --passphrase-stdin");
        return Ok(passphrase);
    }
    if let Some(path) = key_file {
        return Ok(fs::read_to_string(path)?
            .trim_end_matches(['\r', '\n'])
            .to_string());
    }
    if passphrase_stdin {
        let mut passphrase = String::new();
        io::stdin().read_to_string(&mut passphrase)?;
        return Ok(passphrase.trim_end_matches(['\r', '\n']).to_string());
    }
    crypto::passphrase_from_env()?
        .context("provide --key-file, --passphrase-stdin, ARGOSFS_KEY, ARGOSFS_KEY_FILE, or testing-only --passphrase")
}

fn load_inline_or_file(value: &str) -> Result<String> {
    if let Some(path) = value.strip_prefix('@') {
        Ok(fs::read_to_string(path)?)
    } else {
        Ok(value.to_string())
    }
}

fn kind_name(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::File => "file",
        NodeKind::Directory => "dir",
        NodeKind::Symlink => "symlink",
        NodeKind::Special => "special",
    }
}

fn print_autopilot_report(report: &serde_json::Value, explicit_json: bool) -> Result<()> {
    if explicit_json {
        println!("{}", serde_json::to_string(report)?);
        return Ok(());
    }
    if !io::stdout().is_terminal() {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }

    for line in autopilot_summary_lines(report) {
        println!("{line}");
    }
    Ok(())
}

fn autopilot_summary_lines(report: &serde_json::Value) -> Vec<String> {
    let health = report.get("health").unwrap_or(&serde_json::Value::Null);
    let volume = health
        .get("volume_uuid")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let txid = health
        .get("txid")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    let adaptive_mode = report
        .pointer("/planner/adaptive_mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let stopped = report
        .pointer("/planner/stopped_for_conflict")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    if let Some(decisions) = report
        .get("decisions")
        .and_then(serde_json::Value::as_array)
    {
        let mut lines = vec![format!(
            "autopilot volume={volume} txid={txid} decisions={} mode={adaptive_mode} stopped_for_conflict={stopped}",
            decisions.len()
        )];
        for decision in decisions {
            let target = decision
                .get("target")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let action = decision
                .get("chosen_action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let utility = decision
                .get("expected_utility")
                .and_then(serde_json::Value::as_f64);
            let rejected = decision
                .get("rejected_actions")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut line = match utility {
                Some(utility) => format!("  {target}: {action} (expected_utility={utility:.2})"),
                None => format!("  {target}: {action}"),
            };
            if let Some(first_rejection) = rejected.first() {
                let rejected_action = first_rejection
                    .get("action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("candidate");
                let reason = first_rejection
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("rejected by policy");
                line.push_str(&format!("; {rejected_action} rejected: {reason}"));
                if rejected.len() > 1 {
                    line.push_str(&format!(" (+{} more)", rejected.len() - 1));
                }
            }
            lines.push(line);
        }
        return lines;
    }

    let actions = report
        .get("actions")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = vec![format!(
        "autopilot volume={volume} txid={txid} actions={} mode={adaptive_mode} stopped_for_conflict={stopped}",
        actions.len()
    )];
    for action in actions {
        let name = action
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let detail = action
            .get("error")
            .or_else(|| action.get("reason"))
            .and_then(serde_json::Value::as_str);
        lines.push(match detail {
            Some(detail) => format!("  {name}: {detail}"),
            None => format!("  {name}"),
        });
    }
    lines
}

fn structured_json_requested(explicit_json: bool) -> bool {
    explicit_json || !io::stdout().is_terminal()
}

fn print_health_report(
    report: &HealthReport,
    explicit_json: bool,
    json_when_redirected: bool,
) -> Result<()> {
    if explicit_json || (json_when_redirected && !io::stdout().is_terminal()) {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "volume {}: txid={} files={} directories={} devices={} io={:?} encryption={}",
        report.volume_uuid,
        report.txid,
        report.files,
        report.directories,
        report.disks.len(),
        report.io_mode,
        report.encryption_enabled
    );
    println!(
        "  metadata inodes={} estimated_rss={} MiB inode_limit={}",
        report.metadata_inodes,
        report.metadata_estimated_rss_bytes / (1024 * 1024),
        report
            .metadata_inode_limit
            .map_or_else(|| "unlimited".to_string(), |n| n.to_string())
    );
    for disk in &report.disks {
        println!(
            "  {} status={:?} tier={:?} used={}/{} risk={:.2} predicted_failure={}",
            disk.id,
            disk.status,
            disk.tier,
            disk.used_bytes,
            disk.capacity_bytes,
            disk.risk_score,
            disk.predicted_failure
        );
    }
    Ok(())
}

fn print_fsck_report(report: &FsckReport, explicit_json: bool) -> Result<()> {
    if structured_json_requested(explicit_json) {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "checked files={} directories={} damaged={} repaired={} unrecoverable={} missing_shards={} checksum_errors={} shard_read_retries={} shard_read_recovered={} orphans={} orphan_extent_bytes={} reclaimed_extent_bytes={} journals_reset={} write_verify_checks={} write_verify_retries={} write_verify_failures={} write_verify_skipped={}",
        report.files_checked,
        report.directories_checked,
        report.damaged_files,
        report.repaired_files,
        report.unrecoverable_files,
        report.missing_shards,
        report.checksum_errors,
        report.shard_read_retries,
        report.shard_read_recovered,
        report.orphan_shards,
        report.orphan_extent_bytes,
        report.reclaimed_extent_bytes,
        report.journals_reset,
        report.write_verify_checks,
        report.write_verify_retries,
        report.write_verify_failures,
        report.write_verify_skipped
    );
    for error in &report.errors {
        eprintln!("error: {error}");
    }
    Ok(())
}

fn print_transaction_report(report: &TransactionReport, explicit_json: bool) -> Result<()> {
    if structured_json_requested(explicit_json) {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "journal valid={} invalid={} last_txid={} generation={} replayed={} metadata_source={} quorum={}",
        report.valid_entries,
        report.invalid_entries,
        report.last_valid_txid,
        report.last_valid_generation,
        report.replayed,
        report.selected_metadata_source,
        report
            .raw_journal_quorum
            .map(|value| value.to_string())
            .unwrap_or_else(|| "n/a".to_string())
    );
    for error in &report.errors {
        eprintln!("error: {error}");
    }
    Ok(())
}

fn print_preflight_report(report: &rootfs::RootPreflightReport, explicit_json: bool) -> Result<()> {
    if structured_json_requested(explicit_json) {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "preflight ok={} backend={:?} mode={} available={}/{} degraded={} recommended_mode={}",
        report.ok,
        report.backend,
        report.mode,
        report.available_devices,
        report.total_devices,
        report.degraded,
        report.recommended_mode
    );
    for issue in &report.issues {
        println!("  {} [{}] {}", issue.severity, issue.code, issue.message);
    }
    Ok(())
}

fn validate_root_backend(root: Option<&Path>, backend: BackendKind) -> Result<()> {
    match (backend, root) {
        (BackendKind::Host, None) => bail!(
            "host backend requires ROOT; use --images, --devices, or --pool-config for a block-backed volume"
        ),
        (BackendKind::LoopBlock | BackendKind::RawBlock, Some(_)) => bail!(
            "ROOT is only valid for the host backend and cannot be combined with a loop/raw selector"
        ),
        _ => Ok(()),
    }
}

fn reject_option(present: bool, option: &str, backend: BackendKind) -> Result<()> {
    if present {
        bail!("{option} is not valid for the {} backend", backend.as_str());
    }
    Ok(())
}

fn block_image_size(backend: BackendKind, requested: Option<u64>) -> Result<u64> {
    match backend {
        BackendKind::LoopBlock => Ok(requested.unwrap_or(DEFAULT_LOOP_IMAGE_SIZE)),
        BackendKind::RawBlock => {
            reject_option(requested.is_some(), "--image-size", backend)?;
            Ok(0)
        }
        BackendKind::Host => bail!("device lifecycle commands require the loop or raw backend"),
    }
}

fn parse_byte_size_u64(value: &str) -> std::result::Result<u64, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("size cannot be empty".to_string());
    }
    let split = value
        .find(|ch: char| !ch.is_ascii_digit() && ch != '_')
        .unwrap_or(value.len());
    let number = value[..split].replace('_', "");
    if number.is_empty() {
        return Err(format!("invalid size: {value}"));
    }
    let suffix = value[split..].trim().to_ascii_lowercase();
    let multiplier = match suffix.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "t" | "tb" => 1_000_000_000_000,
        "ki" | "kib" => 1_u64 << 10,
        "mi" | "mib" => 1_u64 << 20,
        "gi" | "gib" => 1_u64 << 30,
        "ti" | "tib" => 1_u64 << 40,
        _ => {
            return Err(format!(
                "unknown size suffix {suffix:?}; use bytes, KiB, MiB, GiB, TiB, KB, MB, GB, or TB"
            ))
        }
    };
    number
        .parse::<u64>()
        .map_err(|err| format!("invalid size {value:?}: {err}"))?
        .checked_mul(multiplier)
        .ok_or_else(|| format!("size {value:?} is too large"))
}

fn parse_byte_size_usize(value: &str) -> std::result::Result<usize, String> {
    let parsed = parse_byte_size_u64(value)?;
    usize::try_from(parsed).map_err(|_| format!("size {value:?} does not fit this platform"))
}

fn parse_u32_auto(value: &str) -> std::result::Result<u32, String> {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix("0o") {
        u32::from_str_radix(rest, 8).map_err(|err| err.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("0x") {
        u32::from_str_radix(rest, 16).map_err(|err| err.to_string())
    } else if trimmed.chars().all(|ch| matches!(ch, '0'..='7')) && trimmed.len() >= 3 {
        u32::from_str_radix(trimmed, 8).map_err(|err| err.to_string())
    } else {
        trimmed.parse::<u32>().map_err(|err| err.to_string())
    }
}

fn parse_u64_auto(value: &str) -> std::result::Result<u64, String> {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix("0o") {
        u64::from_str_radix(rest, 8).map_err(|err| err.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("0x") {
        u64::from_str_radix(rest, 16).map_err(|err| err.to_string())
    } else if trimmed.chars().all(|ch| matches!(ch, '0'..='7')) && trimmed.len() >= 3 {
        u64::from_str_radix(trimmed, 8).map_err(|err| err.to_string())
    } else {
        trimmed.parse::<u64>().map_err(|err| err.to_string())
    }
}

#[cfg(test)]
mod tests;
