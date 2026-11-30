use super::*;

use super::maintenance_key::FsckKeyCache;

type FsckProgress<'a> = dyn FnMut(usize, usize, &FsckReport) + 'a;

impl ArgosFs {
    pub fn set_io_policy(
        &self,
        mode: IoMode,
        direct_io: bool,
        zero_copy: bool,
        numa_aware: bool,
    ) -> Result<()> {
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        meta.config.io_mode = mode;
        meta.config.direct_io = direct_io;
        meta.config.zero_copy = zero_copy;
        meta.config.numa_aware = numa_aware;
        self.commit_locked(
            &mut meta,
            "set-io-policy",
            json!({
                "io_mode": mode,
                "direct_io": direct_io,
                "zero_copy": zero_copy,
                "numa_aware": numa_aware
            }),
        )
    }

    pub fn io_policy(&self) -> VolumeConfig {
        self.meta.read().config.clone()
    }

    pub fn enable_encryption(&self, passphrase: &str) -> Result<()> {
        if passphrase.is_empty() {
            return Err(ArgosError::Invalid(
                "encryption passphrase must not be empty".to_string(),
            ));
        }
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        if meta.encryption.enabled {
            let _ =
                crypto::derive_key_for_config(&meta.encryption, passphrase, meta.uuid.as_bytes())?;
        } else {
            let encryption = crypto::new_encryption_config(passphrase, meta.uuid.as_bytes())?;
            // Purge before committing the configuration so a failed purge
            // cannot leave encryption enabled with stale cached plaintext.
            // The metadata write lock keeps reads out during the transition.
            self.cache.clear()?;
            meta.encryption = encryption;
            self.commit_locked(&mut meta, "enable-encryption", json!({}))?;
        }
        Ok(())
    }

    pub fn add_disk(
        &self,
        path: Option<PathBuf>,
        tier: Option<StorageTier>,
        weight: Option<f64>,
        capacity_bytes: Option<u64>,
        rebalance: bool,
    ) -> Result<String> {
        if self.paged_metadata.is_some() {
            return Err(ArgosError::Unsupported(
                "paged pool membership changes are not implemented".into(),
            ));
        }

        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        let next = meta
            .disks
            .keys()
            .filter_map(|id| id.strip_prefix("disk-")?.parse::<usize>().ok())
            .max()
            .map(|value| value + 1)
            .unwrap_or(0);
        let id = format!("disk-{next:04}");
        let stored = path.unwrap_or_else(|| PathBuf::from(format!(".argosfs/devices/{id}")));
        let disk_root = relative_or_absolute(&self.root, &stored);
        ensure_private_dir(&disk_root)?;
        ensure_private_dir(&disk_root.join("shards"))?;
        let disk_root_canonical = canonical_or_self(&disk_root);
        if meta.disks.values().any(|disk| {
            canonical_or_self(&relative_or_absolute(&self.root, &disk.path)) == disk_root_canonical
        }) {
            return Err(ArgosError::AlreadyExists(format!(
                "disk path {}",
                disk_root.display()
            )));
        }
        let probe = probe_disk_path(&disk_root, 1024 * 1024);
        let final_tier = tier.unwrap_or(probe.recommended_tier);
        let final_weight = weight.unwrap_or(probe.recommended_weight).max(0.01);
        let final_capacity = capacity_bytes.unwrap_or(probe.capacity_bytes);
        let capacity_source = if capacity_bytes.is_some() {
            CapacitySource::UserOverride
        } else {
            CapacitySource::AutoProbe
        };
        atomic_write(
            &disk_root.join("argosfs-disk.json"),
            serde_json::to_vec_pretty(&json!({
                "format": FORMAT_VERSION,
                "volume_uuid": meta.uuid,
                "disk_id": id,
                "created_at": now_f64()
            }))?
            .as_slice(),
        )?;
        let id_for_disk = id.clone();
        meta.disks.insert(
            id.clone(),
            Disk {
                id: id_for_disk,
                path: stored,
                tier: final_tier,
                weight: final_weight,
                status: DiskStatus::Online,
                manually_offline: false,
                offline_since: None,
                capacity_bytes: final_capacity,
                capacity_source,
                used_bytes: 0,
                health: HealthCounters::default(),
                class: probe.class,
                backing_device: probe.backing_device.clone(),
                backing_fs_id: probe.backing_fs_id.clone(),
                failure_domain: probe.backing_fs_id.clone().unwrap_or_else(|| id.clone()),
                sysfs_block: probe.sysfs_block.clone(),
                rotational: probe.rotational,
                numa_node: probe.numa_node,
                read_latency_ewma_ms: probe.measured_read_latency_ms,
                write_latency_ewma_ms: probe.measured_write_latency_ms,
                observed_read_mib_s: probe.measured_read_mib_s,
                observed_write_mib_s: probe.measured_write_mib_s,
                io_samples: u64::from(
                    probe.measured_read_mib_s > 0.0 || probe.measured_write_mib_s > 0.0,
                ),
                last_probe: probe,
                created_at: now_f64(),
            },
        );
        self.commit_locked(
            &mut meta,
            "add-disk",
            json!({"disk_id": id, "tier": final_tier, "weight": final_weight, "capacity_bytes": final_capacity}),
        )?;
        drop(meta);
        if rebalance {
            self.rebalance()?;
        }
        Ok(id)
    }

    pub fn add_block_device(&self, path: PathBuf, image_size: u64, force: bool) -> Result<String> {
        if self.paged_metadata.is_some() {
            self.sync()?;
        }

        let kind = self.metadata_snapshot().backend;
        if kind == BackendKind::Host {
            return Err(ArgosError::Unsupported(
                "add-device is only for loop/raw block pools; use add-disk for host volumes"
                    .to_string(),
            ));
        }
        if self.paged_metadata.is_some() {
            let canonical = canonical_or_self(&path);
            if self.meta.read().disks.values().any(|disk| {
                disk.status != DiskStatus::Removed && canonical_or_self(&disk.path) == canonical
            }) {
                return Err(ArgosError::AlreadyExists(
                    "cannot format an active paged pool member".into(),
                ));
            }
        }
        if kind == BackendKind::LoopBlock {
            prepare_loop_images(std::slice::from_ref(&path), image_size, force)?;
        }
        let new_backend_file = match kind {
            BackendKind::LoopBlock => {
                FileBlockBackend::open_loop(std::slice::from_ref(&path), true)?
            }
            BackendKind::RawBlock => FileBlockBackend::open_raw(std::slice::from_ref(&path), true)?,
            BackendKind::Host => unreachable!(),
        };
        let info = new_backend_file
            .list_devices()?
            .into_iter()
            .next()
            .ok_or_else(|| ArgosError::MissingDevice(path.display().to_string()))?;
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        if self.paged_metadata.is_some() {
            self.commit_deferred_locked(&mut meta, false)?;
        }
        let before = self.paged_metadata.is_some().then(|| meta.clone());
        let next = meta
            .disks
            .keys()
            .filter_map(|id| id.strip_prefix("disk-")?.parse::<usize>().ok())
            .max()
            .map(|value| value + 1)
            .unwrap_or(0);
        let id = format!("disk-{next:04}");
        let pool_uuid = Uuid::parse_str(&meta.uuid)
            .map_err(|err| ArgosError::Invalid(format!("invalid pool UUID: {err}")))?;
        let layout = current_write_layout(&meta)?;
        let mut sb = raw_store::superblock_for_device_with_layout(
            pool_uuid,
            next,
            &id,
            layout.k,
            layout.m,
            meta.config.chunk_size,
            info.capacity,
            &meta.raw_pool.pool_name,
            self.paged_metadata.is_some(),
        )?;
        // A member joining an upgraded pool must reject older writers from
        // its very first persistent superblock. This includes both backup
        // and primary copies written by initialize_pool below.
        for member in &self.metadata_superblocks_locked(&meta)? {
            sb.required_feature_flags |= member.required_feature_flags;
        }
        let new_backend_with_id =
            FileBlockBackend::open_with_ids(kind, vec![(id.clone(), path.clone())], true)?;
        raw_store::preflight_devices_empty(&new_backend_with_id, std::slice::from_ref(&sb), force)?;

        let created_at = now_f64();
        meta.raw_pool.allocators.insert(
            id.clone(),
            allocator::init_allocator(sb.data.offset, sb.data.length, raw_format::RAW_BLOCK_SIZE),
        );
        meta.disks.insert(
            id.clone(),
            Disk {
                id: id.clone(),
                path: info.path,
                tier: StorageTier::Warm,
                weight: 1.0,
                status: DiskStatus::Online,
                manually_offline: false,
                offline_since: None,
                capacity_bytes: info.capacity,
                capacity_source: CapacitySource::UserOverride,
                used_bytes: 0,
                health: HealthCounters::default(),
                class: DiskClass::Unknown,
                backing_device: None,
                backing_fs_id: None,
                failure_domain: format!("raw-device-{next:04}"),
                sysfs_block: None,
                rotational: None,
                numa_node: None,
                read_latency_ewma_ms: 0.0,
                write_latency_ewma_ms: 0.0,
                observed_read_mib_s: 0.0,
                observed_write_mib_s: 0.0,
                io_samples: 0,
                last_probe: DiskProbe::default(),
                created_at,
            },
        );
        if let Some(before) = before {
            let result = (|| {
                // Clear any previous configuration records before publishing
                // this new device identity, including forced replacement.
                raw_store::clear_paged_manifest(&new_backend_with_id, &sb)?;
                raw_store::initialize_member_headers(
                    &new_backend_with_id,
                    std::slice::from_ref(&sb),
                )?;
                self.reconfigure_paged_locked(&mut meta, &before)
            })();
            if let Err(err) = result {
                *meta = before;
                self.fence_on_quorum_loss(&err);
                return Err(err);
            }
            return Ok(id);
        }
        let mut bootstrap_metadata = meta.clone();
        let previous_meta_hash = bootstrap_metadata.integrity.meta_hash.clone();
        journal::prepare_metadata_integrity_with_previous(
            &mut bootstrap_metadata,
            previous_meta_hash,
        )?;
        raw_store::initialize_pool(
            Arc::new(new_backend_with_id),
            std::slice::from_ref(&sb),
            &mut bootstrap_metadata,
            true,
        )?;
        self.commit_locked(
            &mut meta,
            "add-device",
            json!({"disk_id": id, "path": path, "backend": kind.as_str()}),
        )?;
        Ok(id)
    }

    pub fn mark_disk(&self, disk_id: &str, status: DiskStatus) -> Result<()> {
        if self.paged_metadata.is_some() && status == DiskStatus::Removed {
            return self.remove_disk(disk_id).map(|_| ());
        }

        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        let disk = meta
            .disks
            .get_mut(disk_id)
            .ok_or_else(|| ArgosError::NotFound(disk_id.to_string()))?;
        if self.paged_metadata.is_some() && disk.status == DiskStatus::Removed {
            return Err(ArgosError::Unsupported(
                "retired paged members must be added as a new device identity".into(),
            ));
        }
        disk.status = status;
        disk.manually_offline = status == DiskStatus::Offline;
        disk.offline_since = if status == DiskStatus::Offline {
            Some(now_f64())
        } else {
            None
        };
        self.commit_locked(
            &mut meta,
            "mark-disk",
            json!({"disk_id": disk_id, "status": status}),
        )
    }

    pub fn set_disk_health(&self, disk_id: &str, values: HealthCounters) -> Result<()> {
        self.set_disk_health_with_observations(
            disk_id,
            values,
            SmartCounterObservations::all(),
            true,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_disk_health_overrides(
        &self,
        disk_id: &str,
        values: HealthCounters,
        observations: SmartCounterObservations,
    ) -> Result<()> {
        self.set_disk_health_with_observations(disk_id, values, observations, false)
    }

    fn set_disk_health_with_observations(
        &self,
        disk_id: &str,
        mut values: HealthCounters,
        observations: SmartCounterObservations,
        allow_explicit_smart_reset: bool,
    ) -> Result<()> {
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        let disk = meta
            .disks
            .get_mut(disk_id)
            .ok_or_else(|| ArgosError::NotFound(disk_id.to_string()))?;
        let previous = disk.health.clone();
        let explicit_smart_reset = allow_explicit_smart_reset
            && values.reallocated_sectors == 0
            && values.pending_sectors == 0
            && values.crc_errors == 0
            && values.io_errors == 0
            && values.latency_ms == 0.0
            && values.wear_percent == 0.0
            && values.temperature_c == 0.0
            && !values.smart_status_failed
            && values.last_smart_refresh_at <= 0.0
            && values.smart_device_type.is_empty()
            && values.smart_fields_observed.is_empty()
            && values.smart_fields_missing.is_empty()
            && values.smart_evidence_score <= 0.0
            && values.smart_evidence_updated_at <= 0.0;
        if explicit_smart_reset {
            values.recent_reallocated_delta = 0;
            values.recent_reallocated_delta_at = 0.0;
            values.recent_crc_delta = 0;
            values.recent_crc_delta_at = 0.0;
            values.recent_io_error_delta = 0;
            values.recent_io_error_delta_at = 0.0;
            values.smart_evidence_score = 0.0;
            values.smart_evidence_updated_at = now_f64();
        } else {
            update_smart_evidence_for_observations(
                &previous,
                &mut values,
                now_f64(),
                false,
                observations,
            );
        }
        if values.latency_ms > 0.0 {
            disk.read_latency_ewma_ms = values.latency_ms;
            disk.write_latency_ewma_ms = values.latency_ms;
        }
        disk.health = values;
        self.commit_locked(&mut meta, "set-health", json!({"disk_id": disk_id}))
    }

    pub fn refresh_disk_probe(&self, disk_id: Option<&str>) -> Result<Vec<DiskProbe>> {
        self.refresh_disk_probe_with_policy(disk_id, true)
    }

    pub(super) fn refresh_disk_probe_observations(
        &self,
        disk_id: Option<&str>,
    ) -> Result<Vec<DiskProbe>> {
        self.refresh_disk_probe_with_policy(disk_id, false)
    }

    pub(super) fn refresh_disk_probe_with_policy(
        &self,
        disk_id: Option<&str>,
        apply_recommendations: bool,
    ) -> Result<Vec<DiskProbe>> {
        let targets = {
            let meta = self.meta.read();
            meta.disks
                .keys()
                .filter(|id| disk_id.map(|wanted| wanted == id.as_str()).unwrap_or(true))
                .cloned()
                .collect::<Vec<_>>()
        };
        if targets.is_empty() {
            return Err(ArgosError::NotFound(
                disk_id.unwrap_or("no disks").to_string(),
            ));
        }
        {
            let meta = self.meta.read();
            self.ensure_block_backend_writable_locked(&meta)?;
        }
        let mut probes = Vec::new();
        let mut meta = self.meta.write();
        for id in targets {
            let disk_path = {
                let disk = meta
                    .disks
                    .get(&id)
                    .ok_or_else(|| ArgosError::NotFound(id.clone()))?;
                relative_or_absolute(&self.root, &disk.path)
            };
            let probe = probe_disk_path(&disk_path, 1024 * 1024);
            if let Some(disk) = meta.disks.get_mut(&id) {
                disk.class = probe.class;
                disk.backing_device = probe.backing_device.clone();
                disk.backing_fs_id = probe.backing_fs_id.clone();
                disk.failure_domain = probe
                    .backing_fs_id
                    .clone()
                    .unwrap_or_else(|| disk.id.clone());
                disk.sysfs_block = probe.sysfs_block.clone();
                disk.rotational = probe.rotational;
                disk.numa_node = probe.numa_node;
                if disk.capacity_source == CapacitySource::AutoProbe {
                    disk.capacity_bytes = probe.capacity_bytes;
                }
                if apply_recommendations {
                    disk.weight = probe.recommended_weight;
                    disk.tier = probe.recommended_tier;
                }
                disk.read_latency_ewma_ms = probe.measured_read_latency_ms;
                disk.write_latency_ewma_ms = probe.measured_write_latency_ms;
                disk.observed_read_mib_s = probe.measured_read_mib_s;
                disk.observed_write_mib_s = probe.measured_write_mib_s;
                disk.io_samples = disk.io_samples.saturating_add(1);
                disk.last_probe = probe.clone();
            }
            probes.push(probe);
        }
        self.commit_locked(
            &mut meta,
            "refresh-probe",
            json!({"disk_id": disk_id, "count": probes.len()}),
        )?;
        Ok(probes)
    }

    pub fn refresh_smart_health(
        &self,
        disk_id: Option<&str>,
    ) -> Result<Vec<(String, HealthCounters)>> {
        let targets = {
            let meta = self.meta.read();
            meta.disks
                .iter()
                .filter(|(id, _)| disk_id.map(|wanted| wanted == id.as_str()).unwrap_or(true))
                .map(|(id, disk)| (id.clone(), disk.clone()))
                .collect::<Vec<_>>()
        };
        if targets.is_empty() {
            return Err(ArgosError::NotFound(
                disk_id.unwrap_or("no disks").to_string(),
            ));
        }
        {
            let meta = self.meta.read();
            self.ensure_block_backend_writable_locked(&meta)?;
        }
        let mut updates = Vec::new();
        let mut errors = Vec::new();
        for (id, disk) in targets {
            match refresh_smart(&disk) {
                Ok(health) => updates.push((id, health)),
                Err(err) => errors.push(json!({"disk_id": id, "error": err.to_string()})),
            }
        }
        if updates.is_empty() && !errors.is_empty() {
            return Err(ArgosError::Unsupported(format!(
                "SMART refresh failed for all selected disks: {}",
                serde_json::to_string(&errors)?
            )));
        }
        let mut meta = self.meta.write();
        for (id, health) in &updates {
            if let Some(disk) = meta.disks.get_mut(id) {
                disk.health = health.clone();
            }
        }
        self.commit_locked(
            &mut meta,
            "refresh-smart",
            json!({"disk_id": disk_id, "count": updates.len(), "errors": errors}),
        )?;
        Ok(updates)
    }

    pub fn drain_disk(&self, disk_id: &str) -> Result<u64> {
        {
            let mut meta = self.meta.write();
            self.ensure_block_backend_writable_locked(&meta)?;
            if meta
                .raw_pool
                .snapshot_state
                .as_ref()
                .is_some_and(|state| state.pins.contains_key(disk_id))
            {
                return Err(ArgosError::Unsupported(
                    "historical data relocation is required before member evacuation".into(),
                ));
            }
            if !meta.disks.contains_key(disk_id) {
                return Err(ArgosError::NotFound(disk_id.to_string()));
            }
            let have = meta
                .disks
                .iter()
                .filter(|(id, disk)| id.as_str() != disk_id && disk.status == DiskStatus::Online)
                .count();
            let need = max_layout_total(&meta)?;
            if have < need {
                return Err(ArgosError::NotEnoughDisks { need, have });
            }
            let disk = meta
                .disks
                .get_mut(disk_id)
                .ok_or_else(|| ArgosError::NotFound(disk_id.to_string()))?;
            // Keep an already unavailable member unavailable while its shards are
            // reconstructed onto the remaining devices. Marking an offline disk
            // as draining makes raw metadata commits try to reopen its vanished
            // path before the rewrite can start.
            if matches!(disk.status, DiskStatus::Online | DiskStatus::Degraded) {
                disk.status = DiskStatus::Draining;
            }
            self.commit_locked(&mut meta, "drain-start", json!({"disk_id": disk_id}))?;
        }
        let targets = {
            let meta = self.meta.read();
            meta.inodes
                .iter()
                .filter_map(|(ino, inode)| {
                    if inode.kind == NodeKind::File
                        && inode
                            .blocks
                            .iter()
                            .any(|block| block.shards.iter().any(|shard| shard.disk_id == disk_id))
                    {
                        Some(*ino)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut rewritten = 0;
        let mut exclude = BTreeSet::new();
        exclude.insert(disk_id.to_string());
        for ino in targets {
            let inode_lock = self.inode_lock(ino);
            let _inode_guard = inode_lock.write();
            let data = match self.read_inode(ino, 0, u64::MAX as usize, false) {
                Ok(data) => data,
                Err(ArgosError::NotFound(_)) if !self.meta.read().inodes.contains_key(&ino) => {
                    continue
                }
                Err(err) => return Err(err),
            };
            maintenance_after_read_delay();
            let mut meta = self.meta.write();
            // Unlink/rename replacement may remove the inode even while
            // the data mutex is held. Never recreate or rewrite a dead file.
            if !meta.inodes.contains_key(&ino) {
                continue;
            }
            self.replace_inode_data_locked(
                &mut meta,
                ino,
                &data,
                "drain-rewrite",
                json!({"disk_id": disk_id}),
                true,
                &exclude,
            )?;
            rewritten += 1;
        }
        let mut meta = self.meta.write();
        self.commit_locked(
            &mut meta,
            "drain-done",
            json!({"disk_id": disk_id, "rewritten_files": rewritten}),
        )?;
        Ok(rewritten)
    }

    pub fn remove_disk(&self, disk_id: &str) -> Result<u64> {
        if self
            .meta
            .read()
            .raw_pool
            .snapshot_state
            .as_ref()
            .is_some_and(|state| state.pins.contains_key(disk_id))
        {
            return Err(ArgosError::Unsupported(
                "historical data relocation is required before member evacuation".into(),
            ));
        }
        let rewritten = self.drain_disk(disk_id)?;
        if self.paged_metadata.is_some() {
            self.sync()?;
        }
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        if self.paged_metadata.is_some() {
            self.commit_deferred_locked(&mut meta, false)?;
        }
        let before = self.paged_metadata.is_some().then(|| meta.clone());
        let disk = meta
            .disks
            .get_mut(disk_id)
            .ok_or_else(|| ArgosError::NotFound(disk_id.to_string()))?;
        disk.status = DiskStatus::Removed;
        disk.offline_since = None;
        if let Some(before) = before {
            if let Err(err) = self.reconfigure_paged_locked(&mut meta, &before) {
                *meta = before;
                self.fence_on_quorum_loss(&err);
                return Err(err);
            }
            return Ok(rewritten);
        }
        self.commit_locked(
            &mut meta,
            "remove-disk",
            json!({"disk_id": disk_id, "rewritten_files": rewritten}),
        )?;
        Ok(rewritten)
    }

    /// The metadata write lock serializes topology against normal data and
    /// metadata commits. The old page-store handle stays alive until the
    /// joint configuration certificate is durable.
    fn reconfigure_paged_locked(&self, meta: &mut Metadata, before: &Metadata) -> Result<()> {
        self.reconfigure_paged_with_growth_locked(meta, before, None)
    }

    /// Experimental full-COW arena growth through the same joint-quorum
    /// protocol. This is not yet a user-facing online expansion API.
    #[cfg(test)]
    pub(super) fn grow_v3_metadata_arena(&self, size: u64) -> Result<()> {
        self.sync()?;
        let mut meta = self.meta.write();
        self.ensure_block_backend_writable_locked(&meta)?;
        self.commit_deferred_locked(&mut meta, false)?;
        let before = meta.clone();
        if let Err(err) = self.reconfigure_paged_with_growth_locked(&mut meta, &before, Some(size))
        {
            *meta = before;
            self.fence_on_quorum_loss(&err);
            return Err(err);
        }
        Ok(())
    }

    fn reconfigure_paged_with_growth_locked(
        &self,
        meta: &mut Metadata,
        before: &Metadata,
        grow: Option<u64>,
    ) -> Result<()> {
        let handle = self
            .paged_metadata
            .as_ref()
            .ok_or_else(|| ArgosError::Unsupported("not a paged pool".into()))?;
        let mut store = handle.lock();
        let base = store.snapshot();
        let expected_pool = Uuid::parse_str(&meta.uuid)
            .map_err(|err| ArgosError::Invalid(format!("invalid pool UUID: {err}")))?;
        let mut superblocks = Vec::new();
        let mut seen = BTreeSet::new();
        // Removed members must participate in the old configuration barrier
        // when reachable. Do not use the post-removal active set alone.
        for (id, disk) in &meta.disks {
            if disk.status == DiskStatus::Removed
                && before
                    .disks
                    .get(id)
                    .is_none_or(|old| old.status == DiskStatus::Removed)
            {
                continue;
            }
            if self.is_device_quarantined(id) {
                continue;
            }
            if let Ok((sb, _)) = raw_store::inspect_device(meta.backend, disk.path.clone()) {
                if sb.pool_uuid != expected_pool
                    || sb.disk_id != *id
                    || !seen.insert(sb.device_uuid)
                {
                    return Err(ArgosError::Conflict(
                        "paged topology device identity mismatch".into(),
                    ));
                }
                superblocks.push(sb);
            }
        }
        let backend = self.metadata_block_backend_locked(meta, &superblocks, true)?;
        let unavailable = self.quarantined_devices.lock().clone();
        self.validate_data_durability_locked(meta, &unavailable)?;
        let new_store = if let Some(size) = grow {
            raw_store::grow_paged_metadata(
                backend,
                &superblocks,
                &base,
                meta,
                &store.events(),
                Some(size),
            )?
        } else {
            raw_store::reconfigure_paged_metadata(
                backend,
                &superblocks,
                &base,
                meta,
                &store.events(),
            )?
        };
        *store = new_store;
        drop(store);
        let mut state = self.deferred_commit.lock();
        *state = DeferredCommitState::new(meta);
        drop(state);
        self.publish_capacity_snapshot_locked(meta);
        Ok(())
    }

    pub fn rebalance(&self) -> Result<u64> {
        self.rebalance_limited(usize::MAX, None)
            .map(|(rewritten, _)| rewritten)
    }

    pub fn reshape_layout(
        &self,
        target_k: usize,
        target_m: usize,
        max_files: Option<usize>,
    ) -> Result<ReshapeReport> {
        if target_k == 0 {
            return Err(ArgosError::Invalid("target k must be positive".to_string()));
        }
        let max_files = max_files.unwrap_or(usize::MAX);
        let (reshape_id, target_layout) = {
            let mut meta = self.meta.write();
            self.ensure_block_backend_writable_locked(&meta)?;
            normalize_metadata_layouts(&mut meta);
            let have = meta
                .disks
                .values()
                .filter(|disk| disk.status == DiskStatus::Online)
                .count();
            let need = checked_layout_total(target_k, target_m)?;
            if have < need {
                return Err(ArgosError::NotEnoughDisks { need, have });
            }
            let _ = RsCodec::new(target_k, target_m)?;
            let chunk_size = meta.config.chunk_size;
            let target_layout =
                find_or_insert_layout_locked(&mut meta, target_k, target_m, chunk_size);
            let restart = meta
                .reshape
                .as_ref()
                .map(|state| state.target_layout != target_layout)
                .unwrap_or(true);
            if restart {
                let from_layouts = meta
                    .inodes
                    .values()
                    .flat_map(|inode| inode.blocks.iter())
                    .map(|block| block_layout_id(block).to_string())
                    .filter(|layout| layout != &target_layout)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                let reshape_id = format!("reshape-{:016x}", meta.txid + 1);
                meta.current_write_layout = target_layout.clone();
                meta.config.k = target_k;
                meta.config.m = target_m;
                meta.reshape = Some(ReshapeState {
                    id: reshape_id.clone(),
                    target_layout: target_layout.clone(),
                    from_layouts,
                    cursor: None,
                    rewritten_files: 0,
                    complete: false,
                });
                self.commit_locked(
                    &mut meta,
                    "reshape-start",
                    json!({"target_layout": target_layout.clone(), "k": target_k, "m": target_m}),
                )?;
                (reshape_id, meta.current_write_layout.clone())
            } else {
                let state = meta.reshape.as_ref().expect("reshape state exists").clone();
                meta.current_write_layout = state.target_layout.clone();
                let layout = layout_by_id(&meta, &state.target_layout)?;
                meta.config.k = layout.k;
                meta.config.m = layout.m;
                (state.id.clone(), state.target_layout.clone())
            }
        };

        let mut rewritten_now = 0u64;
        while rewritten_now < max_files as u64 {
            let Some(ino) = self.next_reshape_inode(&target_layout) else {
                break;
            };
            let inode_lock = self.inode_lock(ino);
            let _inode_guard = inode_lock.write();
            let data = match self.read_inode(ino, 0, u64::MAX as usize, true) {
                Ok(data) => data,
                Err(ArgosError::NotFound(_)) if !self.meta.read().inodes.contains_key(&ino) => {
                    continue
                }
                Err(err) => return Err(err),
            };
            maintenance_after_read_delay();
            let mut meta = self.meta.write();
            // Unlink/rename replacement may remove the inode even while
            // the data mutex is held. Never recreate or rewrite a dead file.
            if !meta.inodes.contains_key(&ino) {
                continue;
            }
            self.replace_inode_data_locked(
                &mut meta,
                ino,
                &data,
                "reshape-rewrite",
                json!({"inode": ino, "target_layout": target_layout.clone()}),
                true,
                &BTreeSet::new(),
            )?;
            if let Some(state) = meta.reshape.as_mut() {
                if state.target_layout == target_layout {
                    state.cursor = Some(ino);
                    state.rewritten_files = state.rewritten_files.saturating_add(1);
                }
            }
            self.commit_locked(
                &mut meta,
                "reshape-progress",
                json!({"inode": ino, "target_layout": target_layout.clone()}),
            )?;
            rewritten_now = rewritten_now.saturating_add(1);
        }

        let remaining = self.reshape_remaining_files(&target_layout);
        let mut meta = self.meta.write();
        let (state_rewritten, complete) = if remaining == 0 {
            let state_rewritten = meta
                .reshape
                .as_ref()
                .map(|state| state.rewritten_files)
                .unwrap_or(rewritten_now);
            for (layout_id, layout) in &mut meta.layouts {
                if layout_id != &target_layout {
                    layout.sealed = true;
                }
            }
            if let Some(state) = meta.reshape.as_mut() {
                state.complete = true;
            }
            self.commit_locked(
                &mut meta,
                "reshape-complete",
                json!({"target_layout": target_layout.clone(), "rewritten_files": state_rewritten}),
            )?;
            meta.reshape = None;
            self.commit_locked(
                &mut meta,
                "reshape-state-clear",
                json!({"target_layout": target_layout.clone()}),
            )?;
            (state_rewritten, true)
        } else {
            (
                meta.reshape
                    .as_ref()
                    .map(|state| state.rewritten_files)
                    .unwrap_or(rewritten_now),
                false,
            )
        };
        let layout = layout_by_id(&meta, &target_layout)?;
        Ok(ReshapeReport {
            reshape_id,
            target_layout,
            target_k: layout.k,
            target_m: layout.m,
            rewritten_files: state_rewritten,
            remaining_files: remaining as u64,
            complete,
        })
    }

    pub(super) fn next_reshape_inode(&self, target_layout: &str) -> Option<InodeId> {
        let meta = self.meta.read();
        let found = meta.inodes.iter().find_map(|(ino, inode)| {
            (inode.kind == NodeKind::File
                && inode
                    .blocks
                    .iter()
                    .any(|block| block_layout_id(block) != target_layout))
            .then_some(*ino)
        });
        found
    }

    pub(super) fn reshape_remaining_files(&self, target_layout: &str) -> usize {
        let meta = self.meta.read();
        meta.inodes
            .values()
            .filter(|inode| {
                inode.kind == NodeKind::File
                    && inode
                        .blocks
                        .iter()
                        .any(|block| block_layout_id(block) != target_layout)
            })
            .count()
    }

    pub(super) fn rebalance_limited(
        &self,
        max_files: usize,
        cursor: Option<InodeId>,
    ) -> Result<(u64, Option<InodeId>)> {
        if max_files == 0 {
            return Ok((0, cursor));
        }
        let targets = self.file_window(cursor, max_files);
        {
            let meta = self.meta.read();
            self.ensure_block_backend_writable_locked(&meta)?;
        }
        let mut rewritten = 0;
        let mut next_cursor = cursor;
        for ino in targets {
            let inode_lock = self.inode_lock(ino);
            let _inode_guard = inode_lock.write();
            next_cursor = Some(ino);
            let data = match self.read_inode(ino, 0, u64::MAX as usize, true) {
                Ok(data) => data,
                Err(ArgosError::NotFound(_)) if !self.meta.read().inodes.contains_key(&ino) => {
                    continue
                }
                Err(err) => return Err(err),
            };
            maintenance_after_read_delay();
            let mut meta = self.meta.write();
            // Unlink/rename replacement may remove the inode even while
            // the data mutex is held. Never recreate or rewrite a dead file.
            if !meta.inodes.contains_key(&ino) {
                continue;
            }
            // Fold queued read traffic into the inode before hot/cold tier
            // classification. Common reads retain their shared guard.
            self.drain_read_advisory_locked(&mut meta);
            if let Some(inode) = meta.inodes.get_mut(&ino) {
                classify_inode(inode);
            }
            self.replace_inode_data_locked(
                &mut meta,
                ino,
                &data,
                "rebalance-rewrite",
                json!({"inode": ino}),
                true,
                &BTreeSet::new(),
            )?;
            rewritten += 1;
        }
        let mut meta = self.meta.write();
        self.commit_locked(
            &mut meta,
            "rebalance-done",
            json!({"rewritten_files": rewritten}),
        )?;
        Ok((rewritten, next_cursor))
    }

    pub(super) fn scrub_limited(
        &self,
        max_files: usize,
        cursor: Option<InodeId>,
    ) -> (FsckReport, Option<InodeId>) {
        let mut report = FsckReport::default();
        let repair_before = self.runtime.repair_counters.snapshot();
        if max_files == 0 {
            return (report, cursor);
        }
        let retries_before = self
            .runtime
            .read_retries_seen
            .load(std::sync::atomic::Ordering::Relaxed);
        let recovered_before = self
            .runtime
            .read_recovered
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut next_cursor = cursor;
        for ino in self.file_window(cursor, max_files) {
            let inode_lock = self.inode_lock(ino);
            let _inode_guard = inode_lock.write();
            next_cursor = Some(ino);
            if !self.meta.read().inodes.contains_key(&ino) {
                continue;
            }
            report.files_checked += 1;
            match self.read_inode_with_damage_report_for_scrub(ino, 0, u64::MAX as usize, true) {
                Ok((_, damaged, repaired)) => {
                    // A member that is absent from the scan is reported as
                    // missing, but it is not damaged data: the file was
                    // recovered from the remaining shards and the member may
                    // return.  Failed/removed members and real damage still
                    // count as damaged.  The grace period lets a briefly
                    // absent reader come back before scrub rebuilds.
                    let has_repairable_damage = {
                        let meta = self.meta.read();
                        damaged.iter().any(|entry| {
                            !super::data_plane::damage_is_transient_offline_member(
                                self, &meta, entry, true,
                            )
                        })
                    };
                    if has_repairable_damage {
                        report.damaged_files += 1;
                    }
                    report.checksum_errors += damaged
                        .iter()
                        .filter(|entry| entry.contains(":checksum:"))
                        .count() as u64;
                    report.missing_shards += damaged
                        .iter()
                        .filter(|entry| {
                            entry.contains(":missing:")
                                || entry.contains(":missing-disk")
                                || entry.contains(":unavailable")
                        })
                        .count() as u64;
                    if repaired {
                        report.repaired_files += 1;
                    }
                }
                Err(ArgosError::NotFound(_)) if !self.meta.read().inodes.contains_key(&ino) => {
                    report.files_checked -= 1;
                }
                Err(err) => {
                    report.unrecoverable_files += 1;
                    report.errors.push(format!("inode {ino}: {err}"));
                }
            }
        }
        report.shard_read_retries = self
            .runtime
            .read_retries_seen
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(retries_before);
        report.shard_read_recovered = self
            .runtime
            .read_recovered
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(recovered_before);
        self.runtime
            .repair_counters
            .add_to_report(&mut report, repair_before);
        (report, next_cursor)
    }

    pub fn health_report(&self) -> HealthReport {
        let meta = self.meta.read();
        let mut live_disks = meta.disks.clone();
        self.runtime.read_advisory.project_disks(&mut live_disks);
        let disks = live_disks
            .values()
            .map(|disk| risk_report(disk, &relative_or_absolute(&self.root, &disk.path)))
            .collect();
        HealthReport {
            volume_uuid: meta.uuid.clone(),
            txid: meta.txid,
            files: meta
                .inodes
                .values()
                .filter(|inode| inode.kind == NodeKind::File)
                .count(),
            directories: meta
                .inodes
                .values()
                .filter(|inode| inode.kind == NodeKind::Directory)
                .count(),
            symlinks: meta
                .inodes
                .values()
                .filter(|inode| inode.kind == NodeKind::Symlink)
                .count(),
            specials: meta
                .inodes
                .values()
                .filter(|inode| inode.kind == NodeKind::Special)
                .count(),
            disks,
            cache: self.cache.stats(),
            io_mode: meta.config.io_mode,
            encryption_enabled: meta.encryption.enabled,
            metadata_inodes: meta.inodes.len(),
            metadata_estimated_rss_bytes: metadata_budget::estimated_rss_bytes(meta.inodes.len()),
            metadata_inode_limit: metadata_budget::inode_limit(meta.backend).ok().flatten(),
        }
    }

    pub fn fsck(&self, repair: bool, remove_orphans: bool) -> Result<FsckReport> {
        let inodes = self.metadata_snapshot().inodes.keys().copied().collect();
        self.fsck_inodes(inodes, repair, remove_orphans, None)
    }

    /// Full scrub with bounded progress callbacks. Unlike member recovery,
    /// all files and all physical shards are checked, including healthy ones.
    pub fn scrub_with_progress(
        &self,
        mut progress: impl FnMut(usize, usize, &FsckReport),
    ) -> Result<FsckReport> {
        let inodes = self.meta.read().inodes.keys().copied().collect();
        self.fsck_inodes(inodes, true, true, Some(&mut progress))
    }

    fn fsck_inodes(
        &self,
        inodes: Vec<InodeId>,
        repair: bool,
        remove_orphans: bool,
        mut progress: Option<&mut FsckProgress<'_>>,
    ) -> Result<FsckReport> {
        let mut report = FsckReport::default();
        self.audit_snapshot_data(&mut report)?;
        // The filesystem encryption configuration is stable during a scrub.
        // Argon2id derivation is intentionally amortized over encrypted files,
        // while every stripe still validates its own authenticated contents.
        let mut decrypt_key_cache = FsckKeyCache::default();
        let repair_before = self.runtime.repair_counters.snapshot();
        let retries_before = self
            .runtime
            .read_retries_seen
            .load(std::sync::atomic::Ordering::Relaxed);
        let recovered_before = self
            .runtime
            .read_recovered
            .load(std::sync::atomic::Ordering::Relaxed);
        let total = inodes.len();
        for (position, ino) in inodes.into_iter().enumerate() {
            if position > 0 && position.is_multiple_of(1024) {
                self.runtime
                    .repair_counters
                    .add_to_report(&mut report, repair_before);
                if let Some(callback) = progress.as_mut() {
                    callback(position, total, &report);
                }
            }
            let kind = self
                .meta
                .read()
                .inodes
                .get(&ino)
                .map(|inode| inode.kind.clone());
            match kind {
                Some(NodeKind::Directory) => {
                    let meta = self.meta.read();
                    let Some(inode) = meta.inodes.get(&ino) else {
                        continue;
                    };
                    report.directories_checked += 1;
                    for child in inode.entries.values() {
                        if !meta.inodes.contains_key(child) {
                            report
                                .errors
                                .push(format!("directory {ino} references missing inode {child}"));
                        }
                    }
                }
                Some(NodeKind::File) => {
                    let inode_lock = self.inode_lock(ino);
                    let _inode_guard = inode_lock.write();
                    // A writer may have changed the inode after the ID scan.
                    // The inode lock is held before reading *any* repair state.
                    let inode = {
                        let meta = self.meta.read();
                        meta.inodes
                            .get(&ino)
                            .filter(|i| i.kind == NodeKind::File)
                            .cloned()
                    };
                    let Some(inode) = inode else {
                        continue;
                    };
                    report.files_checked += 1;
                    if inode.inline_data.is_some() {
                        if let Err(err) = decode_inline_data(&inode) {
                            report.damaged_files += 1;
                            report.unrecoverable_files += 1;
                            report.errors.push(format!("inode {ino}: {err}"));
                            continue;
                        }
                        if inode.blocks.is_empty() {
                            continue;
                        }
                    }
                    // Derive once per encryption configuration during this
                    // scrub, rather than repeating Argon2id for each inode.
                    // Keep the derivation outside the metadata write lock.
                    // A changed encryption configuration invalidates the key.
                    let decrypt_key = if inode.blocks.iter().any(|block| block.encrypted) {
                        let meta = self.meta.read();
                        match decrypt_key_cache.get_or_derive(&meta.encryption, &meta.uuid, || {
                            self.encryption_key_locked(&meta)
                        }) {
                            Ok(key) => Some(key),
                            Err(err) => {
                                report.unrecoverable_files += 1;
                                report.errors.push(format!("inode {ino}: {err}"));
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    let mut damaged_blocks = Vec::new();
                    let mut unrecoverable_blocks = Vec::new();
                    let mut meta = self.meta.write();
                    if !meta.inodes.contains_key(&ino) {
                        report.files_checked -= 1;
                        continue;
                    }
                    for block in &inode.blocks {
                        let mut block_damaged = false;
                        let mut available_slots = BTreeSet::new();
                        let layout = match layout_by_id(&meta, block_layout_id(block)) {
                            Ok(layout) => layout,
                            Err(err) => {
                                unrecoverable_blocks
                                    .push(format!("stripe {}: {err}", block.stripe_id));
                                continue;
                            }
                        };
                        let total_slots = match layout_total(&layout) {
                            Ok(total) => total,
                            Err(err) => {
                                unrecoverable_blocks
                                    .push(format!("stripe {}: {err}", block.stripe_id));
                                continue;
                            }
                        };
                        let mut pending = Vec::with_capacity(block.shards.len());
                        for shard in &block.shards {
                            // Do not read a shard from a member that is
                            // merely absent from the scan.  Its data is
                            // reconstructed from parity and the member may
                            // return; counting it as damage would rewrite
                            // every file in a pool with one card out.  After
                            // the grace period (USB mode defaults it to one
                            // minute) scrub rebuilds the shards.  Failed and
                            // removed members go through the normal repair
                            // path immediately.
                            if let Some(disk) = meta.disks.get(&shard.disk_id) {
                                match disk.status {
                                    DiskStatus::Offline if !offline_member_due_for_repair(disk) => {
                                        report.missing_shards += 1;
                                        continue;
                                    }
                                    DiskStatus::Offline
                                    | DiskStatus::Failed
                                    | DiskStatus::Removed => {
                                        // A retired/failed shard is unavailable even if its
                                        // old backing path still happens to be readable.
                                        report.missing_shards += 1;
                                        block_damaged = true;
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                            if meta.backend != BackendKind::Host
                                && self.is_device_quarantined(&shard.disk_id)
                                && !self.quarantined_member_due_for_repair(&shard.disk_id)
                            {
                                report.missing_shards += 1;
                                continue;
                            }
                            pending.push(shard);
                        }
                        self.read_verified_shards_batched(&meta, &pending, |shard, result| {
                            match result {
                                Ok(Some(_)) => {
                                    if shard.slot < total_slots {
                                        available_slots.insert(shard.slot);
                                    }
                                }
                                Ok(None) => {
                                    report.checksum_errors += 1;
                                    block_damaged = true;
                                }
                                Err(_) => {
                                    report.missing_shards += 1;
                                    // A fatal I/O failure during this scan may
                                    // have just quarantined an unplugged device.
                                    // Do not rebuild it during the grace period.
                                    if meta.backend == BackendKind::Host
                                        || !self.is_device_quarantined(&shard.disk_id)
                                        || self.quarantined_member_due_for_repair(&shard.disk_id)
                                    {
                                        block_damaged = true;
                                    }
                                }
                            }
                        });
                        if available_slots.len() < layout.k {
                            unrecoverable_blocks.push(format!(
                                "stripe {} has {}/{} verified shards available",
                                block.stripe_id,
                                available_slots.len(),
                                layout.k
                            ));
                            continue;
                        }
                        // Shard checksums do not prove that reconstruction,
                        // decompression, decryption and the raw block checksum
                        // are valid. Validate each stripe with bounded memory,
                        // including stripes with no damaged shards.
                        let mut decode_damage = Vec::new();
                        if let Err(err) = self.decode_block_locked(
                            &mut meta,
                            block,
                            decrypt_key,
                            &mut decode_damage,
                        ) {
                            unrecoverable_blocks.push(format!("stripe {}: {err}", block.stripe_id));
                        } else if block_damaged {
                            damaged_blocks.push(block);
                        }
                    }
                    drop(meta);
                    if !unrecoverable_blocks.is_empty() {
                        report.damaged_files += 1;
                        report.unrecoverable_files += 1;
                        report.errors.extend(
                            unrecoverable_blocks
                                .into_iter()
                                .map(|error| format!("inode {ino}: {error}")),
                        );
                        continue;
                    }
                    if !damaged_blocks.is_empty() {
                        report.damaged_files += 1;
                        // Each damaged stripe was checked against its raw
                        // checksum above. Publish only reconstructed physical
                        // shards; never re-encode or replace healthy extents.
                        if repair {
                            let stripes = damaged_blocks
                                .iter()
                                .map(|block| block.stripe_id.clone())
                                .collect::<BTreeSet<_>>();
                            maintenance_after_read_delay();
                            let mut meta = self.meta.write();
                            if !meta.inodes.contains_key(&ino) {
                                continue;
                            }
                            match self.repair_inode_shards_locked(
                                &mut meta,
                                ino,
                                Some(&stripes),
                                true,
                                "fsck-repair",
                            ) {
                                Ok(count) if count > 0 => report.repaired_files += 1,
                                Ok(_) => {}
                                Err(err) => {
                                    report
                                        .errors
                                        .push(format!("inode {ino}: repair deferred: {err}"));
                                }
                            }
                        }
                    }
                }
                Some(NodeKind::Symlink | NodeKind::Special) | None => {}
            }
        }
        self.runtime
            .repair_counters
            .add_to_report(&mut report, repair_before);
        if let Some(callback) = progress.as_mut() {
            callback(total, total, &report);
        }
        let meta = self.meta.read();
        if meta.backend == BackendKind::Host {
            let refs = meta
                .inodes
                .values()
                .flat_map(|inode| inode.blocks.iter())
                .flat_map(|block| block.shards.iter())
                .map(|shard| (shard.disk_id.clone(), shard.relpath.clone()))
                .collect::<BTreeSet<_>>();
            maintenance_after_read_delay();
            for (disk_id, disk) in &meta.disks {
                let disk_root = relative_or_absolute(&self.root, &disk.path);
                let shard_root = disk_root.join("shards");
                if !shard_root.exists() {
                    continue;
                }
                for entry in walkdir::WalkDir::new(&shard_root)
                    .into_iter()
                    .filter_map(|entry| entry.ok())
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let rel = entry.path().strip_prefix(&disk_root).unwrap().to_path_buf();
                    if !refs.contains(&(disk_id.clone(), rel.clone())) {
                        report.orphan_shards += 1;
                        if remove_orphans {
                            fs::remove_file(entry.path())?;
                            report.removed_orphans += 1;
                        }
                    }
                }
            }
        } else if !repair && !remove_orphans {
            // A live deferred transaction still owns its retired extents until
            // the journal commits. Do not misclassify these as allocator leaks.
            let state = self.deferred_commit.lock();
            match raw_orphan_plans(&meta, &state.pending_reclaims) {
                Ok(plans) => {
                    report.orphan_extent_bytes = plans.iter().map(|(_, bytes, _)| *bytes).sum()
                }
                Err(err) => report.errors.push(err.to_string()),
            }
        }
        drop(meta);
        if repair || remove_orphans {
            let mut meta = self.meta.write();
            // The exclusive mutation barrier drains in-flight reservations.
            // Publish deferred reclamation before using referenced bytes as
            // allocation authority; otherwise old extents can be freed twice.
            // A read-only check has no local deferred writes to publish.
            if meta.backend != BackendKind::Host
                && self.backend_writable
                && (meta.config.defer_metadata_commit || bulk_import_enabled())
            {
                self.commit_deferred_locked(&mut meta, false)?;
            }
            let before = meta.clone();
            let mut metadata_changed = report.removed_orphans > 0;
            if meta.backend != BackendKind::Host {
                let plans = {
                    let state = self.deferred_commit.lock();
                    raw_orphan_plans(&meta, &state.pending_reclaims)
                };
                match plans {
                    Ok(plans) => {
                        report.orphan_extent_bytes = plans.iter().map(|(_, bytes, _)| *bytes).sum();
                        if remove_orphans && report.errors.is_empty() {
                            for (disk_id, bytes, replacement) in plans {
                                if meta
                                    .disks
                                    .get(&disk_id)
                                    .is_some_and(|disk| disk.status == DiskStatus::Online)
                                    && !self.is_device_quarantined(&disk_id)
                                {
                                    if let Some(replacement) = replacement {
                                        meta.raw_pool.allocators.insert(disk_id, replacement);
                                        report.reclaimed_extent_bytes += bytes;
                                        metadata_changed = true;
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => report.errors.push(err.to_string()),
                }
            }
            let referenced_usage = referenced_disk_usage(&meta);
            for (disk_id, disk) in meta.disks.iter_mut() {
                let used_bytes = referenced_usage.get(disk_id).copied().unwrap_or(0);
                if disk.used_bytes != used_bytes {
                    disk.used_bytes = used_bytes;
                    metadata_changed = true;
                }
            }
            if metadata_changed {
                if let Err(err) = self.ensure_block_backend_writable_locked(&meta) {
                    *meta = before;
                    return Err(err);
                }
                if let Err(err) = self.commit_locked_with_previous(
                    &mut meta,
                    Some(&before),
                    "fsck",
                    json!({"report": report}),
                ) {
                    // Raw commits with a caller-owned snapshot leave rollback
                    // to the caller. Conflicts already reload durable metadata.
                    if meta.backend != BackendKind::Host
                        && !Self::transaction_error_is_committed(&err)
                        && !matches!(err, ArgosError::Conflict(_))
                    {
                        *meta = before;
                    }
                    return Err(err);
                }
                if meta.backend != BackendKind::Host
                    && (meta.config.defer_metadata_commit || bulk_import_enabled())
                {
                    self.commit_deferred_locked(&mut meta, false)?;
                }
            }
        }
        report.shard_read_retries = self
            .runtime
            .read_retries_seen
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(retries_before);
        report.shard_read_recovered = self
            .runtime
            .read_recovered
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_sub(recovered_before);
        self.runtime
            .repair_counters
            .add_to_report(&mut report, repair_before);
        Ok(report)
    }

    /// Rebuild only shards referenced on an unavailable member. This is a
    /// targeted recovery operation, not a replacement for a complete scrub:
    /// unrelated members and unreferenced/orphaned extents are not checked.
    ///
    /// Select candidate inodes from the mount's incrementally maintained
    /// member/stripe catalog, including uncommitted edits. The checkpoint
    /// carries this derived index; legacy checkpoints rebuild it on open. Revalidate each inode under its lock:
    /// another writer may replace its blocks after worklist construction.
    pub fn repair_member_shards(
        &self,
        disk_id: &str,
        mut progress: impl FnMut(usize, usize, &FsckReport),
    ) -> Result<FsckReport> {
        let targets = {
            let meta = self.meta.read();
            self.ensure_block_backend_writable_locked(&meta)?;
            if meta
                .raw_pool
                .snapshot_state
                .as_ref()
                .is_some_and(|state| state.pins.contains_key(disk_id))
            {
                return Err(ArgosError::Unsupported("historical object relocation is required before claiming member repair complete".into()));
            }
            let member = meta
                .disks
                .get(disk_id)
                .ok_or_else(|| ArgosError::NotFound(format!("disk {disk_id}")))?;
            let offline_ready =
                member.status == DiskStatus::Offline && offline_member_due_for_repair(member);
            let quarantined_ready = meta.backend != BackendKind::Host
                && self.is_device_quarantined(disk_id)
                && self.quarantined_member_due_for_repair(disk_id);
            if !matches!(member.status, DiskStatus::Failed | DiskStatus::Removed)
                && !offline_ready
                && !quarantined_ready
            {
                return Err(ArgosError::Invalid(format!(
                    "member {disk_id} is not eligible for rebuild (online or within offline grace)"
                )));
            }
            let targets = meta
                .inodes
                .member_stripes(disk_id)
                .into_iter()
                .filter(|(ino, _)| {
                    meta.inodes
                        .get(ino)
                        .is_some_and(|inode| inode.kind == NodeKind::File)
                })
                .collect::<Vec<_>>();
            targets
        };

        let repair_before = self.runtime.repair_counters.snapshot();
        let retries_before = self.runtime.read_retries_seen.load(Ordering::Relaxed);
        let recovered_before = self.runtime.read_recovered.load(Ordering::Relaxed);
        let mut report = FsckReport::default();
        // Like full fsck, a targeted recovery shares one authenticated
        // volume key among all affected encrypted files in this pass.
        let mut decrypt_key_cache = FsckKeyCache::default();
        let total = targets.len();
        for (index, (ino, stripes)) in targets.into_iter().enumerate() {
            let lock = self.inode_lock(ino);
            let _guard = lock.write();
            let mut meta = self.meta.write();
            // A concurrent writer might have removed this file or moved a
            // stripe: do not apply stale worklist entries to its new blocks.
            let live = meta
                .inodes
                .get(&ino)
                .filter(|inode| inode.kind == NodeKind::File);
            let live_stripes = live
                .map(|inode| {
                    inode
                        .blocks
                        .iter()
                        .filter(|block| {
                            stripes.contains(&block.stripe_id)
                                && block.shards.iter().any(|shard| shard.disk_id == disk_id)
                        })
                        .map(|block| block.stripe_id.clone())
                        .collect::<BTreeSet<_>>()
                })
                .unwrap_or_default();
            if !live_stripes.is_empty() {
                report.files_checked += 1;
                report.missing_shards += meta.inodes[&ino]
                    .blocks
                    .iter()
                    .filter(|block| live_stripes.contains(&block.stripe_id))
                    .flat_map(|block| &block.shards)
                    .filter(|shard| shard.disk_id == disk_id)
                    .count() as u64;
                let needs_key = meta.inodes[&ino]
                    .blocks
                    .iter()
                    .any(|block| live_stripes.contains(&block.stripe_id) && block.encrypted);
                let repair = (|| -> Result<u64> {
                    let key = if needs_key {
                        Some(decrypt_key_cache.get_or_derive(
                            &meta.encryption,
                            &meta.uuid,
                            || self.encryption_key_locked(&meta),
                        )?)
                    } else {
                        None
                    };
                    self.repair_inode_shards_with_key_locked(
                        &mut meta,
                        ino,
                        Some(&live_stripes),
                        true,
                        "member-rebuild",
                        key,
                    )
                })();
                match repair {
                    Ok(count) if count > 0 => {
                        report.damaged_files += 1;
                        report.repaired_files += 1;
                    }
                    Ok(_) => {}
                    Err(err @ ArgosError::UnrecoverableStripe { .. }) => {
                        report.damaged_files += 1;
                        report.unrecoverable_files += 1;
                        report.errors.push(format!("inode {ino}: {err}"));
                    }
                    Err(err) => {
                        // Only a proven unrecoverable stripe counts as data
                        // loss. Placement, capacity and transient I/O errors
                        // leave the degraded stripe available for a later
                        // retry, as full scrub does for deferred repairs.
                        report.damaged_files += 1;
                        report
                            .errors
                            .push(format!("inode {ino}: repair deferred: {err}"));
                    }
                }
            }
            drop(meta);
            if (index + 1).is_multiple_of(128) || index + 1 == total {
                self.runtime
                    .repair_counters
                    .add_to_report(&mut report, repair_before);
                progress(index + 1, total, &report);
            }
        }
        report.shard_read_retries = self
            .runtime
            .read_retries_seen
            .load(Ordering::Relaxed)
            .saturating_sub(retries_before);
        report.shard_read_recovered = self
            .runtime
            .read_recovered
            .load(Ordering::Relaxed)
            .saturating_sub(recovered_before);
        self.runtime
            .repair_counters
            .add_to_report(&mut report, repair_before);
        Ok(report)
    }

    pub fn scrub(&self) -> Result<FsckReport> {
        self.fsck(true, true)
    }
}

type RawOrphanPlan = (String, u64, Option<RawAllocatorState>);

fn raw_orphan_plans(meta: &Metadata, pending: &[FileBlock]) -> Result<Vec<RawOrphanPlan>> {
    let mut extents = BTreeMap::<String, Vec<PhysicalExtent>>::new();
    for shard in meta
        .inodes
        .values()
        .flat_map(|inode| inode.blocks.iter())
        .chain(pending.iter())
        .flat_map(|block| block.shards.iter())
    {
        match &shard.location {
            Some(ShardLocation::RawExtent(extent))
                if extent.disk_id == shard.disk_id
                    && meta.raw_pool.allocators.contains_key(&extent.disk_id) =>
            {
                extents
                    .entry(extent.disk_id.clone())
                    .or_default()
                    .push(extent.clone());
            }
            _ => {
                return Err(ArgosError::CorruptedMetadata(format!(
                    "missing or inconsistent raw extent for {} slot {}",
                    shard.disk_id, shard.slot
                )))
            }
        }
    }
    if let Some(state) = &meta.raw_pool.snapshot_state {
        for (id, pins) in &state.pins {
            if !meta.raw_pool.allocators.contains_key(id) {
                return Err(ArgosError::CorruptedMetadata(
                    "missing snapshot pin allocator".into(),
                ));
            }
            let allocated = extents.entry(id.clone()).or_default();
            let live = allocated
                .iter()
                .map(|extent| (extent.offset, extent))
                .collect::<BTreeMap<_, _>>();
            let mut historical = Vec::new();
            for (&offset, pin) in pins {
                match live.get(&offset) {
                    Some(extent) if **extent != pin.extent => {
                        return Err(ArgosError::CorruptedMetadata(
                            "snapshot pin aliases live allocation".into(),
                        ))
                    }
                    Some(_) => {}
                    None => historical.push(pin.extent.clone()),
                }
            }
            allocated.extend(historical);
        }
    }
    let mut plans = Vec::new();
    for (disk_id, state) in &meta.raw_pool.allocators {
        let (bytes, repaired) =
            allocator::orphan_reclaim_plan(state, extents.remove(disk_id).unwrap_or_default())?;
        plans.push((disk_id.clone(), bytes, repaired));
    }
    Ok(plans)
}

fn maintenance_after_read_delay() {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("ARGOSFS_TEST_MAINTENANCE_AFTER_READ_DELAY_MS") {
        if let Ok(milliseconds) = value.parse::<u64>() {
            if milliseconds > 0 {
                std::thread::sleep(std::time::Duration::from_millis(milliseconds));
            }
        }
    }
}

#[cfg(test)]
#[path = "maintenance_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "maintenance_member_tests.rs"]
mod member_tests;
