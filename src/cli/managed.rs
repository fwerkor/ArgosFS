//! Administration of the managed pool.
use super::*;
use crate::storage::raw::{managed_pool::ManagedPool, paged_metadata::objects::ObjectLayout};

#[derive(Args)]
pub(super) struct Selector {
    #[arg(
        long,
        value_delimiter = ',',
        required_unless_present = "devices",
        conflicts_with = "devices"
    )]
    images: Vec<PathBuf>,
    #[arg(
        long,
        value_delimiter = ',',
        required_unless_present = "images",
        conflicts_with = "images"
    )]
    devices: Vec<PathBuf>,
    #[arg(long)]
    degraded: bool,
    /// EPOCH=PATH, read passphrases from files, never process arguments.
    #[arg(long = "key-file", value_name = "EPOCH=PATH")]
    key_files: Vec<String>,
}
impl Selector {
    fn paths(&self) -> (BackendKind, &[PathBuf]) {
        if self.devices.is_empty() {
            (BackendKind::LoopBlock, &self.images)
        } else {
            (BackendKind::RawBlock, &self.devices)
        }
    }
    fn open(&self) -> Result<ManagedPool> {
        let (kind, paths) = self.paths();
        let mut pool = ManagedPool::open(kind, paths, self.degraded)?;
        for entry in &self.key_files {
            let (epoch, path) = entry
                .split_once('=')
                .context("key file must be EPOCH=PATH")?;
            let pass = zeroize::Zeroizing::new(std::fs::read_to_string(path)?);
            pool.fs
                .unlock_epoch(epoch.parse()?, pass.trim_end_matches(['\r', '\n']))?;
        }
        attach_read_caches(&mut pool, kind, paths)?;
        Ok(pool)
    }
}

#[derive(Args, Default)]
pub(super) struct LayoutArgs {
    /// Explicit data and parity shard counts for a degraded/maintenance layout.
    #[arg(long, requires = "parity_shards")]
    data_shards: Option<usize>,
    #[arg(long, requires = "data_shards")]
    parity_shards: Option<usize>,
    #[arg(long, value_delimiter = ',', requires = "data_shards")]
    members: Vec<String>,
}
impl LayoutArgs {
    fn resolve(&self, pool: &ManagedPool) -> Result<ObjectLayout> {
        let mut layout = pool.layout.clone();
        if let (Some(k), Some(m)) = (self.data_shards, self.parity_shards) {
            layout.data_shards = k;
            layout.parity_shards = m;
            layout.devices = if self.members.is_empty() {
                pool.available.clone()
            } else {
                self.members.clone()
            };
        }
        if layout.data_shards == 0
            || layout.data_shards.checked_add(layout.parity_shards) != Some(layout.devices.len())
            || layout.devices.iter().collect::<BTreeSet<_>>().len() != layout.devices.len()
            || layout.devices.iter().any(|id| !pool.available.contains(id))
        {
            bail!("explicit layout must select distinct available members matching k+m; degraded writes never silently reduce redundancy");
        }
        Ok(layout)
    }
}

#[derive(Subcommand)]
pub(super) enum ManagedCommand {
    /// Format fresh, empty devices; existing pools are never overwritten.
    Mkfs {
        #[command(flatten)]
        storage: Selector,
        #[arg(long)]
        data_shards: Option<u32>,
        #[arg(long)]
        parity_shards: Option<u32>,
        /// Repeatable independent redundancy group as K+M (paths are consumed in order).
        #[arg(long = "vdev", value_name = "K+M")]
        vdevs: Vec<String>,
        #[arg(long, default_value = "argosfs")]
        label: String,
        #[arg(long, default_value = "64KiB", value_parser = parse_byte_size_u64)]
        chunk_size: u64,
        /// Maximum age of pending deferred metadata before a background commit.
        #[arg(long, default_value_t = DEFAULT_DEFERRED_COMMIT_INTERVAL_MS)]
        deferred_commit_interval_ms: u64,
        /// Maximum foreground metadata transactions in one deferred group.
        #[arg(long, default_value_t = DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS)]
        deferred_commit_max_transactions: u64,
        #[arg(long)]
        encrypt_key_file: Option<PathBuf>,
    },
    /// Mount a selected managed view (read-only unless --write is supplied).
    Mount {
        #[command(flatten)]
        storage: Selector,
        #[command(flatten)]
        layout: LayoutArgs,
        mountpoint: PathBuf,
        #[arg(long, default_value = "live")]
        view: String,
        #[arg(long)]
        write: bool,
        /// Authorize ordered NFSv4 ACLs in userspace (no kernel POSIX ACL).
        #[arg(long)]
        nfs4_acl: bool,
        /// Local admin socket inside an owner-only directory.
        #[arg(long, requires = "write")]
        control_socket: Option<PathBuf>,
        /// Expose live mount metrics via HTTP (recommend binding to loopback).
        #[arg(long, value_name = "ADDR")]
        metrics_listen: Option<String>,
        /// Override the pool's deferred commit interval for this mount.
        #[arg(long)]
        deferred_commit_interval_ms: Option<u64>,
        /// Override the pool's deferred commit max-transactions limit for this mount.
        #[arg(long)]
        deferred_commit_max_transactions: Option<u64>,
    },
    /// Send a command to a mounted managed pool (same local UID).
    Control {
        #[arg(long)]
        socket: PathBuf,
        #[command(subcommand)]
        command: crate::frontend::managed_writable::ControlRequest,
    },
    /// Admit larger physical devices without changing member identities.
    GrowMembers {
        #[command(flatten)]
        storage: Selector,
    },
    /// Select the digest for new metadata blocks and objects without rewriting old objects.
    SetDigestAlgorithm {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, value_parser = ["blake3", "sha256"])]
        algorithm: String,
    },
    /// Reclaim retired data and metadata blocks back to the shared allocator.
    ReclaimMetadata {
        #[command(flatten)]
        storage: Selector,
    },
    /// Add a new independent k+m vdev to a complete pool.
    AddVdev {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, value_delimiter = ',')]
        add: Vec<PathBuf>,
        #[arg(long)]
        data_shards: u32,
        #[arg(long)]
        parity_shards: u32,
        #[arg(long)]
        offline_confirmed: bool,
    },
    /// Offline joint-quorum add/remove. Removed members must be evacuated.
    Reconfigure {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, value_delimiter = ',')]
        add: Vec<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        remove: Vec<String>,
        #[arg(long)]
        data_shards: u32,
        #[arg(long)]
        parity_shards: u32,
        #[arg(long)]
        offline_confirmed: bool,
    },
    /// Reconstruct a missing member onto a blank device, preserving its logical slot.
    ReplaceMissing {
        #[command(flatten)]
        storage: Selector,
        #[arg(long)]
        disk: String,
        #[arg(long)]
        replacement: PathBuf,
        #[arg(long)]
        offline_confirmed: bool,
    },
    /// Replace all missing members together, preserving logical slots.
    ReplaceMembers {
        #[command(flatten)]
        storage: Selector,
        /// Repeat ID=PATH for each missing member.
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        #[arg(long)]
        offline_confirmed: bool,
    },
    /// Read the pool identity and authenticated capacity counters.
    Info {
        #[command(flatten)]
        storage: Selector,
    },
    /// Full independent namespace, object and allocator audit.
    Audit {
        #[command(flatten)]
        storage: Selector,
    },
    Snapshot {
        #[command(flatten)]
        storage: Selector,
        name: String,
        #[arg(long, default_value = "live")]
        source: String,
    },
    Clone {
        #[command(flatten)]
        storage: Selector,
        source: String,
        name: String,
    },
    Rollback {
        #[command(flatten)]
        storage: Selector,
        source: String,
        #[arg(long, default_value = "live")]
        destination: String,
    },
    DeleteView {
        #[command(flatten)]
        storage: Selector,
        name: String,
    },
    /// Read the persistent quota of a directory by view and inode ID.
    Quota {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, default_value = "live")]
        view: String,
        inode: u64,
    },
    /// Set an exact logical-byte quota (distinct file identities per subtree).
    SetQuota {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, default_value = "live")]
        view: String,
        inode: u64,
        bytes: u64,
    },
    ClearQuota {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, default_value = "live")]
        view: String,
        inode: u64,
    },
    /// One bounded persistent GC step.
    Collect {
        #[command(flatten)]
        storage: Selector,
    },
    /// Repair stale metadata replicas; does not alter membership.
    RepairMetadata {
        #[command(flatten)]
        storage: Selector,
    },
    StartScrub {
        #[command(flatten)]
        storage: Selector,
        #[command(flatten)]
        layout: LayoutArgs,
        #[arg(long)]
        repair: bool,
    },
    ScrubStep {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, default_value_t = 16)]
        budget: usize,
    },
    ScrubStatus {
        #[command(flatten)]
        storage: Selector,
    },
    StartEvacuation {
        #[command(flatten)]
        storage: Selector,
        #[command(flatten)]
        layout: LayoutArgs,
        disk: String,
    },
    EvacuationStep {
        #[command(flatten)]
        storage: Selector,
        #[arg(long, default_value_t = 16)]
        budget: usize,
    },
    EvacuationStatus {
        #[command(flatten)]
        storage: Selector,
    },
    CancelEvacuation {
        #[command(flatten)]
        storage: Selector,
    },
    CancelScrub {
        #[command(flatten)]
        storage: Selector,
    },
    AddKeyEpoch {
        #[command(flatten)]
        storage: Selector,
        passphrase_file: PathBuf,
    },
    /// Encrypt a pool that already holds plaintext objects.
    ///
    /// Registers the first key epoch and rewrites every existing object under
    /// it. Resumable: an interrupted sweep keeps its durable cursor.
    ConvertPlaintext {
        #[command(flatten)]
        storage: Selector,
        passphrase_file: PathBuf,
        #[command(flatten)]
        layout: LayoutArgs,
    },
    /// Remove an unused, non-active epoch after the recovery-root barrier.
    RetireKeyEpoch {
        #[command(flatten)]
        storage: Selector,
        epoch: u64,
    },
    StartRekey {
        #[command(flatten)]
        storage: Selector,
        #[command(flatten)]
        layout: LayoutArgs,
    },
}
pub(super) fn run(command: ManagedCommand) -> Result<()> {
    match command {
        ManagedCommand::Mkfs {
            storage,
            data_shards,
            parity_shards,
            vdevs,
            label,
            chunk_size,
            deferred_commit_interval_ms,
            deferred_commit_max_transactions,
            encrypt_key_file,
        } => {
            if storage.degraded || !storage.key_files.is_empty() {
                bail!("mkfs does not accept degraded or existing key epochs");
            }
            let passphrase = encrypt_key_file
                .map(std::fs::read_to_string)
                .transpose()?
                .map(zeroize::Zeroizing::new);
            if passphrase
                .as_ref()
                .is_some_and(|p| p.trim_end_matches(['\r', '\n']).is_empty())
            {
                bail!("empty encryption passphrase");
            }
            let (kind, paths) = storage.paths();
            let mut pool = if vdevs.is_empty() {
                let k =
                    data_shards.context("mkfs requires --data-shards/--parity-shards or --vdev")?;
                let m = parity_shards
                    .context("mkfs requires --data-shards/--parity-shards or --vdev")?;
                ManagedPool::format_with_block_size(kind, paths, k, m, &label, chunk_size)?
            } else {
                if data_shards.is_some() || parity_shards.is_some() {
                    bail!("use either --vdev groups or --data-shards/--parity-shards");
                }
                let mut groups = Vec::new();
                let mut offset = 0usize;
                for spec in &vdevs {
                    let (k_s, m_s) = spec.split_once('+').context("--vdev must be K+M")?;
                    let k: u32 = k_s.parse().context("invalid vdev data shard count")?;
                    let m: u32 = m_s.parse().context("invalid vdev parity shard count")?;
                    let count = k as usize + m as usize;
                    if count == 0 || offset + count > paths.len() {
                        bail!("vdev group sizes do not match supplied images");
                    }
                    groups.push((paths[offset..offset + count].to_vec(), k, m));
                    offset += count;
                }
                if offset != paths.len() {
                    bail!("vdev groups must consume every supplied image");
                }
                ManagedPool::format_vdevs_with_block_size(kind, &groups, &label, chunk_size)?
            };
            let deferred_policy = DeferredCommitPolicy {
                interval_ms: deferred_commit_interval_ms,
                max_transactions: deferred_commit_max_transactions,
            };
            deferred_policy.validate().map_err(|e| anyhow::anyhow!(e))?;
            if deferred_policy != DeferredCommitPolicy::default() {
                pool.fs.set_deferred_commit_policy(deferred_policy)?;
            }
            if let Some(pass) = passphrase {
                pool.fs.add_key_epoch(pass.trim_end_matches(['\r', '\n']))?;
            }
            pool.fs.sync()?;
            println!(
                "{}",
                json!({
                    "pool_uuid": pool.pool_uuid,
                    "format": "block-tree"
                })
            );
        }
        ManagedCommand::Mount {
            storage,
            layout,
            mountpoint,
            view,
            write,
            nfs4_acl,
            control_socket,
            metrics_listen,
            deferred_commit_interval_ms,
            deferred_commit_max_transactions,
        } => {
            let mut pool = storage.open()?;
            if write {
                let layout = layout.resolve(&pool)?;
                pool.fs.set_metadata_write_layout(&layout)?;
                crate::frontend::managed_writable::mount_pool_with_commit_options(
                    pool,
                    view,
                    layout,
                    mountpoint,
                    control_socket.as_deref(),
                    !nfs4_acl,
                    metrics_listen.as_deref(),
                    deferred_commit_interval_ms,
                    deferred_commit_max_transactions,
                )?;
            } else {
                crate::frontend::managed_readonly::mount(
                    pool.fs,
                    view,
                    mountpoint,
                    !nfs4_acl,
                    metrics_listen.as_deref(),
                )?;
            }
        }
        ManagedCommand::Control { socket, command } => {
            let result = crate::frontend::managed_writable::control_request(&socket, &command)?;
            println!("{}", result);
        }
        ManagedCommand::GrowMembers { storage } => {
            let pool = storage.open()?.grow_members()?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"capacity":pool.fs.capacity_usage()?})
            );
        }
        ManagedCommand::SetDigestAlgorithm { storage, algorithm } => {
            let mut pool = storage.open()?;
            pool.fs.set_digest_algorithm(&algorithm)?;
            println!("{}", json!({"digest_algorithm":algorithm}));
        }
        ManagedCommand::ReclaimMetadata { storage } => {
            let pool = storage.open()?.reclaim_metadata()?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"capacity":pool.fs.capacity_usage()?})
            );
        }
        ManagedCommand::AddVdev {
            storage,
            add,
            data_shards,
            parity_shards,
            offline_confirmed,
        } => {
            if !offline_confirmed {
                bail!("adding a vdev requires --offline-confirmed and exclusive access");
            }
            let pool = storage.open()?.add_vdev(&add, data_shards, parity_shards)?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"available":pool.available,"layout":pool.layout,"vdevs":pool.vdevs()})
            );
        }
        ManagedCommand::Reconfigure {
            storage,
            add,
            remove,
            data_shards,
            parity_shards,
            offline_confirmed,
        } => {
            if !offline_confirmed {
                bail!("reconfiguration requires --offline-confirmed and exclusive access to the complete old/new member set");
            }
            let pool = storage
                .open()?
                .reconfigure(&add, &remove, data_shards, parity_shards)?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"available":pool.available,"layout":pool.layout,"arenas":pool.metadata_arenas()})
            );
        }
        ManagedCommand::ReplaceMissing {
            storage,
            disk,
            replacement,
            offline_confirmed,
        } => {
            if !offline_confirmed || !storage.degraded {
                bail!("replacement requires --offline-confirmed and --degraded");
            }
            let (pool, report) = storage.open()?.replace_missing(&disk, replacement)?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"available":pool.available,"rebuild":report})
            );
        }
        ManagedCommand::ReplaceMembers {
            storage,
            members,
            offline_confirmed,
        } => {
            if !offline_confirmed || !storage.degraded {
                bail!("replacement requires --offline-confirmed and --degraded");
            }
            let replacements = members
                .into_iter()
                .map(|entry| {
                    let (id, path) = entry.split_once('=').context("member must be ID=PATH")?;
                    Ok((id.to_owned(), PathBuf::from(path)))
                })
                .collect::<Result<Vec<_>>>()?;
            let (pool, report) = storage.open()?.replace_missing_members(replacements)?;
            println!(
                "{}",
                json!({"epoch":pool.metadata_epoch(),"available":pool.available,"rebuild":report})
            );
        }
        ManagedCommand::Info { storage } => {
            let pool = storage.open()?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"pool_uuid":pool.pool_uuid,"available":pool.available,"layout":pool.layout,"vdevs":pool.vdevs(),"vdev_layouts":pool.vdev_layouts(),"txid":pool.fs.txid(),"metadata_epoch":pool.metadata_epoch(),"metadata_arenas":pool.metadata_arenas(),"active_key_epoch":pool.fs.active_key_epoch()?,"deferred_commit_policy":pool.fs.deferred_commit_policy()?,"capacity":pool.fs.capacity_usage()?})
                )?
            );
        }
        ManagedCommand::Audit { storage } => println!("{:#?}", storage.open()?.fs.audit()?),
        ManagedCommand::Snapshot {
            storage,
            name,
            source,
        } => {
            storage.open()?.fs.fork_view(&source, &name, false)?;
        }
        ManagedCommand::Clone {
            storage,
            source,
            name,
        } => {
            storage.open()?.fs.fork_view(&source, &name, true)?;
        }
        ManagedCommand::Rollback {
            storage,
            source,
            destination,
        } => storage.open()?.fs.rollback(&destination, &source)?,
        ManagedCommand::DeleteView { storage, name } => storage.open()?.fs.delete_view(&name)?,
        ManagedCommand::Quota {
            storage,
            view,
            inode,
        } => {
            let (limit, used) = storage.open()?.fs.directory_quota(&view, inode)?;
            println!("{}", json!({"inode":inode,"limit":limit,"used":used}));
        }
        ManagedCommand::SetQuota {
            storage,
            view,
            inode,
            bytes,
        } => storage
            .open()?
            .fs
            .set_directory_quota(&view, inode, Some(bytes))?,
        ManagedCommand::ClearQuota {
            storage,
            view,
            inode,
        } => storage.open()?.fs.set_directory_quota(&view, inode, None)?,
        ManagedCommand::Collect { storage } => {
            println!("{}", storage.open()?.fs.collect_all()?)
        }
        ManagedCommand::RepairMetadata { storage } => {
            let result = storage.open()?.fs.repair_metadata_members()?;
            println!("{result:#?}");
            if result.values().any(std::result::Result::is_err) {
                bail!("one or more metadata repairs failed");
            }
        }
        ManagedCommand::StartScrub {
            storage,
            layout,
            repair,
        } => {
            let mut pool = storage.open()?;
            let layout = if repair {
                Some(layout.resolve(&pool)?)
            } else {
                None
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&pool.fs.start_scrub(layout)?)?
            );
        }
        ManagedCommand::ScrubStep { storage, budget } => {
            let (progress, page) = storage.open()?.fs.scrub_step(budget)?;
            println!("{}", serde_json::to_string_pretty(&progress)?);
            if !page.failures.is_empty() {
                bail!("scrub found object failures: {:?}", page.failures);
            }
        }
        ManagedCommand::ScrubStatus { storage } => println!(
            "{}",
            serde_json::to_string_pretty(&storage.open()?.fs.scrub_progress()?)?
        ),
        ManagedCommand::StartEvacuation {
            storage,
            layout,
            disk,
        } => {
            let mut pool = storage.open()?;
            let layout = layout.resolve(&pool)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&pool.fs.start_evacuation(&disk, layout)?)?
            );
        }
        ManagedCommand::EvacuationStep { storage, budget } => println!(
            "{}",
            serde_json::to_string_pretty(&storage.open()?.fs.evacuation_step(budget)?)?
        ),
        ManagedCommand::EvacuationStatus { storage } => println!(
            "{}",
            serde_json::to_string_pretty(&storage.open()?.fs.evacuation_progress()?)?
        ),
        ManagedCommand::CancelEvacuation { storage } => storage.open()?.fs.cancel_evacuation()?,
        ManagedCommand::CancelScrub { storage } => storage.open()?.fs.cancel_scrub()?,
        ManagedCommand::AddKeyEpoch {
            storage,
            passphrase_file,
        } => {
            let pass = zeroize::Zeroizing::new(std::fs::read_to_string(passphrase_file)?);
            println!(
                "{}",
                storage
                    .open()?
                    .fs
                    .add_key_epoch(pass.trim_end_matches(['\r', '\n']))?
            );
        }
        ManagedCommand::RetireKeyEpoch { storage, epoch } => {
            storage.open()?.fs.retire_key_epoch(epoch)?
        }
        ManagedCommand::ConvertPlaintext {
            storage,
            passphrase_file,
            layout,
        } => {
            let pass = zeroize::Zeroizing::new(std::fs::read_to_string(passphrase_file)?);
            let mut pool = storage.open()?;
            let layout = layout.resolve(&pool)?;
            let report = pool
                .fs
                .convert_plaintext(pass.trim_end_matches(['\r', '\n']), layout)?;
            pool.fs.sync()?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        ManagedCommand::StartRekey { storage, layout } => {
            let mut pool = storage.open()?;
            let layout = layout.resolve(&pool)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&pool.fs.start_rekey(layout)?)?
            );
        }
    }
    Ok(())
}
