use crate::error::{ArgosError, Result};
use crate::types::{BackendKind, DiskStatus, IoMode};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{
    DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type DeviceId = String;

#[derive(Clone, Debug)]
pub struct BackendCapabilities {
    pub direct_io: bool,
    pub fallocate: bool,
    pub discard: bool,
}

#[derive(Clone, Debug)]
pub struct BackendDeviceInfo {
    pub device_id: DeviceId,
    pub path: PathBuf,
    pub capacity: u64,
    pub status: DiskStatus,
}

pub trait StorageBackend: Send + Sync {
    fn backend_kind(&self) -> BackendKind;
    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>>;
    fn read_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()>;
    /// Read scattered shard payloads without speculative readahead where supported.
    fn read_shard_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.read_at(device_id, offset, buf)
    }
    /// Transfer ownership of a read buffer so deadline workers can return it
    /// directly instead of copying completed payloads into a second buffer.
    fn read_shard_owned(
        &self,
        device_id: &DeviceId,
        offset: u64,
        mut buf: Vec<u8>,
    ) -> Result<Vec<u8>> {
        self.read_shard_at(device_id, offset, &mut buf)?;
        Ok(buf)
    }
    /// Read an explicitly sized checkpoint range without speculative readahead.
    /// Checkpoint readers already batch contiguous pages themselves.
    fn read_recovery_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.read_shard_at(device_id, offset, buf)
    }
    fn write_at(&self, device_id: &DeviceId, offset: u64, data: &[u8]) -> Result<()>;
    /// Write ordered, independently positioned ranges. A successful return
    /// covers every range; on error a prefix may have been written. The caller
    /// owns allocation rollback and the durability barrier.
    fn write_batch(&self, device_id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        for (offset, data) in writes {
            self.write_at(device_id, *offset, data)?;
        }
        Ok(())
    }
    /// Persist payload shards at physical extents. Unlike metadata writes,
    /// these extents belong to the data redundancy domain, regardless of
    /// where dynamically allocated metadata blocks reside on the device.
    fn write_shard_batch(&self, device_id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        self.write_batch(device_id, writes)
    }
    /// Share immutable payload with a timeout worker. The default retains the
    /// borrowed contract; guarded backends override it to keep the Arc alive
    /// for the whole operation without copying the payload.
    fn write_shared_shard_batch(
        &self,
        device_id: &DeviceId,
        writes: &[(u64, std::sync::Arc<[u8]>)],
    ) -> Result<()> {
        let borrowed = writes
            .iter()
            .map(|(offset, data)| (*offset, data.as_ref()))
            .collect::<Vec<_>>();
        self.write_shard_batch(device_id, &borrowed)
    }

    /// Read a metadata block shard.
    ///
    /// Metadata and payload shards share the same physical address space, so
    /// fault-injection and verification backends need this separate entry
    /// point to keep metadata I/O out of the payload redundancy domain.
    fn read_metadata_shard_at(
        &self,
        device_id: &DeviceId,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        self.read_shard_at(device_id, offset, buf)
    }
    /// Persist metadata block shards at physical extents.
    ///
    /// This mirrors [`write_shard_batch`](Self::write_shard_batch) for the
    /// metadata redundancy domain. Metadata blocks share the
    /// payload address range, so callers must not infer the domain from the
    /// physical offset.
    fn write_metadata_shard_batch(
        &self,
        device_id: &DeviceId,
        writes: &[(u64, &[u8])],
    ) -> Result<()> {
        self.write_shard_batch(device_id, writes)
    }
    /// Owned batches allow a deadline worker to transfer its payloads into
    /// the optional asynchronous backend without another copy.
    fn write_owned_batch(
        &self,
        device_id: &DeviceId,
        writes: Vec<(u64, Vec<u8>)>,
        _mode: IoMode,
    ) -> Result<()> {
        let ranges: Vec<_> = writes
            .iter()
            .map(|(offset, data)| (*offset, data.as_slice()))
            .collect();
        self.write_batch(device_id, &ranges)
    }
    fn flush_device(&self, device_id: &DeviceId) -> Result<()>;
    fn flush_all(&self) -> Result<()>;
    /// Drop cached pages for a range before a verification read.  The default
    /// is a no-op; block backends override it so a read-after-write check does
    /// not compare against the operating system's page cache.
    fn drop_cache(&self, _device_id: &DeviceId, _offset: u64, _length: u64) -> Result<()> {
        Err(ArgosError::Unsupported(
            "cache eviction is unavailable".to_string(),
        ))
    }
    fn capacity(&self, device_id: &DeviceId) -> Result<u64>;
    fn device_status(&self, device_id: &DeviceId) -> Result<DiskStatus>;
    fn capabilities(&self) -> BackendCapabilities;
}

#[derive(Clone)]
pub struct HostFsBackend {
    root: PathBuf,
}

impl HostFsBackend {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }
}

/// Give the host-directory backend a real byte-address space.
///
/// A host volume is a directory, but the certified metadata engine needs
/// positioned reads and writes against named members with a stable capacity.
/// Each member becomes one preallocated sparse file under `.argosfs/host/`,
/// which keeps the durability guarantees, the exclusive local lease and the
/// crash-consistency tests identical to a loop pool without requiring the
/// operator to supply images.
#[derive(Clone)]
pub struct HostMemberBackend {
    root: PathBuf,
    members: Arc<BTreeMap<DeviceId, HostMember>>,
}

#[derive(Debug, Clone)]
struct HostMember {
    path: PathBuf,
    file: Arc<File>,
    capacity: u64,
}

impl HostMemberBackend {
    pub fn directory(root: impl AsRef<Path>) -> PathBuf {
        root.as_ref().join(".argosfs/host")
    }

    /// The internal directories must be real, owner-only directories.
    /// Never follow a symlink for the reserved metadata directory itself.
    pub(crate) fn private_directory(root: &Path, create: bool) -> Result<Option<PathBuf>> {
        let mut parent = root.to_path_buf();
        for name in [".argosfs", "host"] {
            parent.push(name);
            if create {
                let result = std::fs::DirBuilder::new().mode(0o700).create(&parent);
                if let Err(err) = result {
                    if err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(err.into());
                    }
                }
            }
            let dir = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(&parent)
            {
                Ok(dir) => dir,
                Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            let meta = dir.metadata()?;
            if meta.uid() != unsafe { libc::geteuid() } {
                return Err(ArgosError::UnsafeMount(
                    "host metadata directory owner mismatch".into(),
                ));
            }
            dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(Some(parent))
    }

    /// Create (or reopen) `count` member files under the host member
    /// directory. Existing members are never resized or truncated.
    pub fn ensure(root: impl AsRef<Path>, count: usize, member_bytes: u64) -> Result<Self> {
        if count == 0 || member_bytes < 16 * 1024 * 1024 {
            return Err(ArgosError::Invalid(
                "host members need at least 16 MiB each".into(),
            ));
        }
        std::fs::create_dir_all(root.as_ref())?;
        let dir = Self::private_directory(root.as_ref(), true)?.expect("created host directory");
        let mut members = BTreeMap::new();
        for index in 0..count {
            let id = format!("disk-{index:04}");
            let path = dir.join(format!("{id}.img"));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            let length = file.metadata()?.len();
            if length == 0 {
                file.set_len(member_bytes)?;
            } else if length < 16 * 1024 * 1024 {
                return Err(ArgosError::IncompatibleFormat(format!(
                    "host member {} is too small",
                    path.display()
                )));
            }
            // A host volume is local: take the same exclusive advisory lease
            // the loop backend uses, so a second process cannot open it.
            let lock = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if lock != 0 {
                return Err(ArgosError::UnsafeMount(format!(
                    "host member {} is already in use",
                    path.display()
                )));
            }
            members.insert(
                id,
                HostMember {
                    path,
                    capacity: file.metadata()?.len(),
                    file: Arc::new(file),
                },
            );
        }
        Ok(Self {
            root: root.as_ref().to_path_buf(),
            members: Arc::new(members),
        })
    }

    fn member(&self, device_id: &DeviceId) -> Result<&HostMember> {
        self.members
            .get(device_id)
            .ok_or_else(|| ArgosError::MissingDevice(device_id.clone()))
    }
}

impl StorageBackend for HostMemberBackend {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Host
    }

    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        Ok(self
            .members
            .iter()
            .map(|(id, member)| BackendDeviceInfo {
                device_id: id.clone(),
                path: member.path.clone(),
                capacity: member.capacity,
                status: DiskStatus::Online,
            })
            .collect())
    }

    fn read_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        let member = self.member(device_id)?;
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > member.capacity)
        {
            return Err(ArgosError::Invalid("host read outside member".into()));
        }
        member.file.read_exact_at(buf, offset)?;
        Ok(())
    }

    fn write_at(&self, device_id: &DeviceId, offset: u64, data: &[u8]) -> Result<()> {
        let member = self.member(device_id)?;
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > member.capacity)
        {
            return Err(ArgosError::Invalid("host write outside member".into()));
        }
        member.file.write_all_at(data, offset)?;
        Ok(())
    }

    fn flush_device(&self, device_id: &DeviceId) -> Result<()> {
        self.member(device_id)?.file.sync_data()?;
        Ok(())
    }

    fn flush_all(&self) -> Result<()> {
        for member in self.members.values() {
            member.file.sync_data()?;
        }
        Ok(())
    }

    fn capacity(&self, device_id: &DeviceId) -> Result<u64> {
        Ok(self.member(device_id)?.capacity)
    }

    fn device_status(&self, _device_id: &DeviceId) -> Result<DiskStatus> {
        Ok(DiskStatus::Online)
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            direct_io: false,
            fallocate: true,
            discard: true,
        }
    }
}

impl std::fmt::Debug for HostMemberBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostMemberBackend")
            .field("root", &self.root)
            .field("members", &self.members.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl StorageBackend for HostFsBackend {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Host
    }

    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        Ok(Vec::new())
    }

    fn read_at(&self, _device_id: &DeviceId, _offset: u64, _buf: &mut [u8]) -> Result<()> {
        Err(ArgosError::Unsupported(format!(
            "host backend at {} does not expose raw read_at",
            self.root.display()
        )))
    }

    fn write_at(&self, _device_id: &DeviceId, _offset: u64, _data: &[u8]) -> Result<()> {
        Err(ArgosError::Unsupported(format!(
            "host backend at {} does not expose raw write_at",
            self.root.display()
        )))
    }

    fn flush_device(&self, _device_id: &DeviceId) -> Result<()> {
        Ok(())
    }

    fn flush_all(&self) -> Result<()> {
        Ok(())
    }

    fn capacity(&self, _device_id: &DeviceId) -> Result<u64> {
        Err(ArgosError::Unsupported(
            "host backend capacity is tracked in metadata".to_string(),
        ))
    }

    fn device_status(&self, _device_id: &DeviceId) -> Result<DiskStatus> {
        Ok(DiskStatus::Online)
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            direct_io: false,
            fallocate: true,
            discard: false,
        }
    }
}

#[derive(Clone)]
pub struct FileBlockBackend {
    kind: BackendKind,
    devices: Arc<BTreeMap<DeviceId, BlockDevice>>,
}

#[derive(Debug)]
struct BlockDevice {
    path: PathBuf,
    file: File,
    /// Independent read-only handle for scattered shard reads.
    shard_file: Option<File>,
    capacity: u64,
}

impl FileBlockBackend {
    pub fn open_loop(paths: &[PathBuf], write: bool) -> Result<Self> {
        Self::open(paths, BackendKind::LoopBlock, write)
    }

    pub fn open_raw(paths: &[PathBuf], write: bool) -> Result<Self> {
        Self::open(paths, BackendKind::RawBlock, write)
    }

    pub fn open_with_ids(
        kind: BackendKind,
        devices: Vec<(DeviceId, PathBuf)>,
        write: bool,
    ) -> Result<Self> {
        Self::open_with_ids_mode(kind, devices, write, false)
    }

    /// Local regular-file pool lease. All ordinary FileBlockBackend
    /// opens of those files hold a shared lock, so this exclusive open
    /// conflicts even with a legacy reader. Do not use for raw devices:
    /// device aliases and other hosts require stronger fencing.
    pub fn open_loop_exclusive(devices: Vec<(DeviceId, PathBuf)>) -> Result<Self> {
        Self::open_with_ids_mode(BackendKind::LoopBlock, devices, true, true)
    }

    pub(crate) fn open_host_exclusive(devices: Vec<(DeviceId, PathBuf)>) -> Result<Self> {
        Self::open_with_ids_mode(BackendKind::Host, devices, true, true)
    }

    pub(crate) fn harden_host_members(&self) -> Result<()> {
        if self.kind == BackendKind::Host {
            for device in self.devices.values() {
                let meta = device.file.metadata()?;
                if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
                    return Err(ArgosError::UnsafeMount(
                        "host member owner/type mismatch".into(),
                    ));
                }
                device
                    .file
                    .set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(())
    }

    /// Linux kernel exclusive block-device claim, held for the complete
    /// handle lifetime. This is local exclusion, not distributed fencing.
    pub fn open_raw_exclusive(devices: Vec<(DeviceId, PathBuf)>) -> Result<Self> {
        Self::open_with_ids_mode(BackendKind::RawBlock, devices, true, true)
    }
    /// Remap already locked file descriptions to their verified disk IDs.
    /// Never release/reopen between identity discovery and metadata open.
    pub(crate) fn relabel(self, ids: BTreeMap<DeviceId, DeviceId>) -> Result<Self> {
        let devices = Arc::try_unwrap(self.devices)
            .map_err(|_| ArgosError::Invalid("cannot relabel shared backend".into()))?;
        if ids.len() != devices.len() {
            return Err(ArgosError::Invalid(
                "backend identity count mismatch".into(),
            ));
        }
        let mut result = BTreeMap::new();
        for (old, device) in devices {
            let id = ids
                .get(&old)
                .ok_or_else(|| ArgosError::Invalid("missing backend identity".into()))?;
            if result.insert(id.clone(), device).is_some() {
                return Err(ArgosError::Invalid("duplicate backend identity".into()));
            }
        }
        Ok(Self {
            kind: self.kind,
            devices: Arc::new(result),
        })
    }
    /// Duplicate the already claimed file descriptions, preserving the
    /// original local exclusive lease. Never reopen by pathname.
    fn duplicate_device(device: &BlockDevice) -> Result<BlockDevice> {
        Ok(BlockDevice {
            path: device.path.clone(),
            file: device.file.try_clone()?,
            shard_file: device
                .shard_file
                .as_ref()
                .map(File::try_clone)
                .transpose()?,
            capacity: device.capacity,
        })
    }
    pub(crate) fn join_claimed(&self, other: &Self) -> Result<Self> {
        if self.kind != other.kind {
            return Err(ArgosError::Invalid("mixed backend types".into()));
        }
        let mut devices = BTreeMap::new();
        for (id, device) in self.devices.iter().chain(other.devices.iter()) {
            if devices
                .insert(id.clone(), Self::duplicate_device(device)?)
                .is_some()
            {
                return Err(ArgosError::Invalid(
                    "duplicate member ID in topology".into(),
                ));
            }
        }
        Ok(Self {
            kind: self.kind,
            devices: Arc::new(devices),
        })
    }
    /// Build the union for a slot-preserving replacement. The supplied
    /// backend maps every replaced slot to its new device, including slots
    /// that are still present in `self`. Unlike `join_claimed`, an ID in
    /// `replacements` overrides the existing device instead of colliding
    /// with it, so the old and new incarnation never need to be addressable
    /// at the same time.
    pub(crate) fn with_claimed_replacements(&self, replacements: &Self) -> Result<Self> {
        if self.kind != replacements.kind {
            return Err(ArgosError::Invalid("mixed backend types".into()));
        }
        let mut devices = BTreeMap::new();
        for (id, device) in self.devices.iter() {
            devices.insert(id.clone(), Self::duplicate_device(device)?);
        }
        for (id, device) in replacements.devices.iter() {
            devices.insert(id.clone(), Self::duplicate_device(device)?);
        }
        Ok(Self {
            kind: self.kind,
            devices: Arc::new(devices),
        })
    }
    /// Refresh sizes on the already leased file descriptions. Never reopen
    /// by pathname (which could refer to a different device).
    pub(crate) fn refresh_claimed_capacities(&self) -> Result<Self> {
        let mut devices = BTreeMap::new();
        for (id, device) in self.devices.iter() {
            let mut next = Self::duplicate_device(device)?;
            next.capacity = detect_capacity(&mut next.file)?;
            if next.capacity < device.capacity {
                return Err(ArgosError::UnsafeMount(format!("member {id} shrank")));
            }
            devices.insert(id.clone(), next);
        }
        Ok(Self {
            kind: self.kind,
            devices: Arc::new(devices),
        })
    }

    pub(crate) fn subset_claimed(&self, ids: &BTreeSet<String>) -> Result<Self> {
        let mut devices = BTreeMap::new();
        for id in ids {
            let device = self
                .devices
                .get(id)
                .ok_or_else(|| ArgosError::MissingDevice(id.clone()))?;
            devices.insert(id.clone(), Self::duplicate_device(device)?);
        }
        Ok(Self {
            kind: self.kind,
            devices: Arc::new(devices),
        })
    }
    fn open_with_ids_mode(
        kind: BackendKind,
        devices: Vec<(DeviceId, PathBuf)>,
        write: bool,
        exclusive: bool,
    ) -> Result<Self> {
        let random_data_reads = kind == BackendKind::RawBlock;
        let mut map = BTreeMap::new();
        for (device_id, path) in devices {
            let device = open_block_device(&path, write, random_data_reads, exclusive)?;
            if map.insert(device_id, device).is_some() {
                return Err(ArgosError::Invalid("duplicate device ID".into()));
            }
        }
        Ok(Self {
            kind,
            devices: Arc::new(map),
        })
    }

    fn open(paths: &[PathBuf], kind: BackendKind, write: bool) -> Result<Self> {
        let random_data_reads = kind == BackendKind::RawBlock;
        let mut map = BTreeMap::new();
        for (index, path) in paths.iter().enumerate() {
            let id = format!("disk-{index:04}");
            let device = open_block_device(path, write, random_data_reads, false)?;
            map.insert(id, device);
        }
        Ok(Self {
            kind,
            devices: Arc::new(map),
        })
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.devices
            .values()
            .map(|device| device.path.clone())
            .collect()
    }

    fn device(&self, device_id: &DeviceId) -> Result<&BlockDevice> {
        self.devices
            .get(device_id)
            .ok_or_else(|| ArgosError::MissingDevice(device_id.clone()))
    }
}

impl StorageBackend for FileBlockBackend {
    fn backend_kind(&self) -> BackendKind {
        self.kind
    }

    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        Ok(self
            .devices
            .iter()
            .map(|(device_id, device)| BackendDeviceInfo {
                device_id: device_id.clone(),
                path: device.path.clone(),
                capacity: device.capacity,
                status: DiskStatus::Online,
            })
            .collect())
    }

    fn read_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        read_exact_at(&self.device(device_id)?.file, device_id, offset, buf)
    }

    fn read_shard_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        let device = self.device(device_id)?;
        read_exact_at(
            device.shard_file.as_ref().unwrap_or(&device.file),
            device_id,
            offset,
            buf,
        )
    }

    fn write_at(&self, device_id: &DeviceId, offset: u64, mut data: &[u8]) -> Result<()> {
        let device = self.device(device_id)?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| ArgosError::Invalid("write offset overflow".to_string()))?;
        if end > device.capacity {
            return Err(ArgosError::DiskFull {
                disk_id: device_id.clone(),
                required: data.len() as u64,
                available: device.capacity.saturating_sub(offset),
            });
        }
        let mut cursor = offset;
        while !data.is_empty() {
            let written = device.file.write_at(data, cursor)?;
            if written == 0 {
                return Err(ArgosError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    format!("short write on {device_id} at offset {cursor}"),
                )));
            }
            cursor = cursor.saturating_add(written as u64);
            data = &data[written..];
        }
        Ok(())
    }

    fn write_batch(&self, device_id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        let device = self.device(device_id)?;
        // Validate the complete batch before modifying any range.
        for (offset, data) in writes {
            let end = offset
                .checked_add(data.len() as u64)
                .ok_or_else(|| ArgosError::Invalid("write offset overflow".into()))?;
            if end > device.capacity {
                return Err(ArgosError::DiskFull {
                    disk_id: device_id.clone(),
                    required: data.len() as u64,
                    available: device.capacity.saturating_sub(*offset),
                });
            }
        }
        #[cfg(target_os = "linux")]
        {
            let mut index = 0;
            while index < writes.len() {
                let (offset, data) = writes[index];
                if data.is_empty() {
                    index += 1;
                    continue;
                }
                let mut end = offset + data.len() as u64;
                let mut next = index + 1;
                // Preserve submission order, including overlaps. Only
                // adjacent ranges can share one positioned vectored syscall.
                while next < writes.len() && next - index < 64 {
                    let (start, data) = writes[next];
                    if start != end || data.is_empty() {
                        break;
                    }
                    end += data.len() as u64;
                    next += 1;
                }
                if next == index + 1 {
                    self.write_at(device_id, offset, data)?;
                } else {
                    write_contiguous_ranges(&device.file, offset, &writes[index..next])?;
                }
                index = next;
            }
        }
        #[cfg(not(target_os = "linux"))]
        for (offset, data) in writes {
            self.write_at(device_id, *offset, data)?;
        }
        Ok(())
    }

    fn write_owned_batch(
        &self,
        device_id: &DeviceId,
        mut writes: Vec<(u64, Vec<u8>)>,
        mode: IoMode,
    ) -> Result<()> {
        let device = self.device(device_id)?;
        #[cfg(target_os = "linux")]
        if matches!(mode, IoMode::Buffered | IoMode::IoUring) {
            // Asynchronous submission is limited to disjoint, bounded
            // ranges. Contiguous ranges already benefit from pwritev.
            if super::raw_uring::eligible(&writes, device.capacity)
                && super::raw_uring::write(&device.file, &mut writes)?
            {
                return Ok(());
            }
        }
        let _ = (&device, mode);
        let ranges: Vec<_> = writes
            .iter()
            .map(|(offset, data)| (*offset, data.as_slice()))
            .collect();
        self.write_batch(device_id, &ranges)
    }

    fn flush_device(&self, device_id: &DeviceId) -> Result<()> {
        self.device(device_id)?.file.sync_all()?;
        Ok(())
    }

    fn flush_all(&self) -> Result<()> {
        for device_id in self.devices.keys() {
            self.flush_device(device_id)?;
        }
        Ok(())
    }

    fn capacity(&self, device_id: &DeviceId) -> Result<u64> {
        Ok(self.device(device_id)?.capacity)
    }

    fn device_status(&self, device_id: &DeviceId) -> Result<DiskStatus> {
        let _ = self.device(device_id)?;
        Ok(DiskStatus::Online)
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            direct_io: false,
            fallocate: true,
            discard: self.kind == BackendKind::RawBlock,
        }
    }

    #[cfg(target_os = "linux")]
    fn drop_cache(&self, device_id: &DeviceId, offset: u64, length: u64) -> Result<()> {
        use std::os::unix::io::AsRawFd;
        let device = self.device(device_id)?;
        // DONTNEED only discards clean, full pages; shard payloads may have
        // a short final block. The verifier explicitly flushes before this.
        let length = length.saturating_add(4095) & !4095;
        let status = unsafe {
            libc::posix_fadvise(
                device.file.as_raw_fd(),
                offset as libc::off_t,
                length as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            )
        };
        if status != 0 {
            return Err(ArgosError::Unsupported(format!(
                "page-cache eviction failed on {device_id}: {}",
                std::io::Error::from_raw_os_error(status)
            )));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn write_contiguous_ranges(file: &File, mut offset: u64, writes: &[(u64, &[u8])]) -> Result<()> {
    let mut index = 0;
    let mut consumed = 0;
    while index < writes.len() {
        let mut vectors = Vec::with_capacity(writes.len() - index);
        for (i, (_, data)) in writes[index..].iter().enumerate() {
            let data = if i == 0 { &data[consumed..] } else { data };
            vectors.push(libc::iovec {
                iov_base: data.as_ptr().cast_mut().cast(),
                iov_len: data.len(),
            });
        }
        let position = libc::off_t::try_from(offset)
            .map_err(|_| ArgosError::Invalid("write offset exceeds off_t".into()))?;
        // SAFETY: the slice payloads and iovec array live through this
        // synchronous syscall; pwritev only reads the buffers.
        let result = unsafe {
            libc::pwritev(
                file.as_raw_fd(),
                vectors.as_ptr(),
                vectors.len() as i32,
                position,
            )
        };
        if result < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        if result == 0 {
            return Err(
                std::io::Error::new(std::io::ErrorKind::WriteZero, "short vectored write").into(),
            );
        }
        let mut written = result as usize;
        offset += written as u64;
        while index < writes.len() {
            let remaining = writes[index].1.len() - consumed;
            if written < remaining {
                consumed += written;
                break;
            }
            written -= remaining;
            index += 1;
            consumed = 0;
        }
    }
    Ok(())
}

fn read_exact_at(file: &File, device_id: &DeviceId, offset: u64, mut buf: &mut [u8]) -> Result<()> {
    let mut cursor = offset;
    while !buf.is_empty() {
        let read = file.read_at(buf, cursor)?;
        if read == 0 {
            return Err(ArgosError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("short read on {device_id} at offset {cursor}"),
            )));
        }
        cursor = cursor.saturating_add(read as u64);
        let (_, rest) = buf.split_at_mut(read);
        buf = rest;
    }
    Ok(())
}

fn same_open_device(first: &File, second: &File) -> Result<bool> {
    let a = first.metadata()?;
    let b = second.metadata()?;
    Ok(a.dev() == b.dev() && a.ino() == b.ino() && a.rdev() == b.rdev())
}

fn open_block_device(
    path: &Path,
    write: bool,
    random_data_reads: bool,
    exclusive: bool,
) -> Result<BlockDevice> {
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    if exclusive && random_data_reads {
        #[cfg(target_os = "linux")]
        options.custom_flags(libc::O_EXCL);
        #[cfg(not(target_os = "linux"))]
        return Err(ArgosError::Unsupported(
            "raw exclusive lease requires Linux".into(),
        ));
    }
    let mut file = options.open(path)?;
    if random_data_reads && exclusive {
        // The exclusive raw lease has no separate random-read shard handle.
        // Shard reads on the leased handle are layout-directed, so disable
        // generic block-device readahead; the object layer performs its own
        // bounded readahead. Non-exclusive opens keep the dedicated
        // `shard_file` below so bulk metadata reads retain readahead.
        advise_random_access(&file);
    }
    let metadata = file.metadata()?;
    let regular = metadata.is_file();
    if exclusive
        && ((!random_data_reads && !regular)
            || (random_data_reads && !metadata.file_type().is_block_device()))
    {
        return Err(ArgosError::Unsupported(
            "exclusive backend device type mismatch".into(),
        ));
    }
    if regular || metadata.file_type().is_block_device() {
        let mode = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        // A newly attached block device can briefly be held by udev/blkid.
        // A bounded retry still requires the real exclusive lease; ordinary
        // image locks and permanent contention remain fail-closed.
        let block = metadata.file_type().is_block_device();
        // A parallel subprocess may also briefly inherit an image's
        // close-on-exec file description during fork/exec. Keep that
        // tolerance short; a live second writer still cannot acquire it.
        let (attempts, delay) = if block { (20, 100) } else { (5, 20) };
        for attempt in 0..=attempts {
            if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock || attempt == attempts {
                return Err(ArgosError::Io(error));
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
    }
    let shard_file = if random_data_reads && !exclusive {
        match File::open(path) {
            Ok(shard) if same_open_device(&file, &shard).unwrap_or(false) => {
                advise_random_access(&shard);
                Some(shard)
            }
            _ => None,
        }
    } else {
        None
    };
    let capacity = detect_capacity(&mut file)?;
    Ok(BlockDevice {
        path: path.to_path_buf(),
        file,
        shard_file,
        capacity,
    })
}

#[cfg(target_os = "linux")]
fn advise_random_access(file: &File) {
    // Best effort: a kernel or filesystem without advice support just keeps
    // its default readahead.
    let _ = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
}

#[cfg(not(target_os = "linux"))]
fn advise_random_access(_file: &File) {}

fn detect_capacity(file: &mut File) -> Result<u64> {
    let len = file.metadata()?.len();
    if len != 0 {
        return Ok(len);
    }

    if let Some(bytes) = block_device_capacity(file)? {
        return Ok(bytes);
    }

    Ok(file.seek(SeekFrom::End(0))?)
}

#[cfg(target_os = "linux")]
fn block_device_capacity(file: &File) -> Result<Option<u64>> {
    const BLKGETSIZE64: u64 = 0x8008_1272;

    let mut bytes = 0u64;
    let result = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64 as _, &mut bytes) };
    if result == 0 && bytes != 0 {
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

#[cfg(not(target_os = "linux"))]
fn block_device_capacity(_file: &File) -> Result<Option<u64>> {
    Ok(None)
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
