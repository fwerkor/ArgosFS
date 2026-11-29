use super::inodes::TrackedInodes;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const FORMAT_VERSION: &str = "argosfs-rust-v1";
pub const RAW_FORMAT_VERSION: u32 = 1;
pub const DEFAULT_DEFERRED_COMMIT_INTERVAL_MS: u64 = 5_000;
pub const DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS: u64 = 128;
pub type InodeId = u64;

fn default_deferred_commit_interval_ms() -> u64 {
    DEFAULT_DEFERRED_COMMIT_INTERVAL_MS
}

fn default_deferred_commit_max_transactions() -> u64 {
    DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS
}

fn bool_is_false(value: &bool) -> bool {
    !*value
}

fn f64_is_zero(value: &f64) -> bool {
    *value == 0.0
}

fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FaultPoint {
    BeforeDataWrite,
    AfterDataWriteBeforeFlush,
    AfterDataFlushBeforeJournalCommit,
    AfterJournalCommitBeforeMetadataCommit,
    AfterMetadataCommitBeforeSuperblockUpdate,
    AfterPartialJournalFanout,
    DuringReplay,
}

impl FaultPoint {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BeforeDataWrite => "before-data-write",
            Self::AfterDataWriteBeforeFlush => "after-data-write-before-flush",
            Self::AfterDataFlushBeforeJournalCommit => "after-data-flush-before-journal-commit",
            Self::AfterJournalCommitBeforeMetadataCommit => {
                "after-journal-commit-before-metadata-commit"
            }
            Self::AfterMetadataCommitBeforeSuperblockUpdate => {
                "after-metadata-commit-before-superblock-update"
            }
            Self::AfterPartialJournalFanout => "after-partial-journal-fanout",
            Self::DuringReplay => "during-replay",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    #[default]
    Host,
    LoopBlock,
    RawBlock,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::LoopBlock => "loop",
            Self::RawBlock => "raw",
        }
    }
}

impl std::str::FromStr for BackendKind {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "host" | "hostfs" => Ok(Self::Host),
            "loop" | "loop-block" | "loopblock" => Ok(Self::LoopBlock),
            "raw" | "raw-block" | "rawblock" => Ok(Self::RawBlock),
            other => Err(format!("unknown backend: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Compression {
    None,
    Lz4,
    Zstd,
}

impl Compression {
    pub fn as_str(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Lz4 => "lz4",
            Compression::Zstd => "zstd",
        }
    }
}

impl std::str::FromStr for Compression {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "lz4" => Ok(Self::Lz4),
            "zstd" => Ok(Self::Zstd),
            other => Err(format!("unknown compression codec: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorageTier {
    Hot,
    #[default]
    Warm,
    Cold,
}

impl std::str::FromStr for StorageTier {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "hot" => Ok(Self::Hot),
            "warm" => Ok(Self::Warm),
            "cold" => Ok(Self::Cold),
            other => Err(format!("unknown tier: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskStatus {
    #[default]
    Online,
    Degraded,
    Draining,
    Failed,
    Offline,
    Removed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskClass {
    Hdd,
    Ssd,
    Nvme,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapacitySource {
    #[default]
    AutoProbe,
    UserOverride,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum IoMode {
    #[default]
    Buffered,
    Direct,
    IoUring,
}

impl std::str::FromStr for IoMode {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "buffered" => Ok(Self::Buffered),
            "direct" => Ok(Self::Direct),
            "io-uring" | "iouring" => Ok(Self::IoUring),
            other => Err(format!("unknown I/O mode: {other}")),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PosixAclTag {
    UserObj,
    User,
    GroupObj,
    Group,
    Mask,
    Other,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PosixAclEntry {
    pub tag: PosixAclTag,
    pub id: Option<u32>,
    pub perms: u16,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PosixAcl {
    pub entries: Vec<PosixAclEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Nfs4AceType {
    Allow,
    Deny,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Nfs4Ace {
    pub ace_type: Nfs4AceType,
    pub principal: String,
    pub flags: Vec<String>,
    pub permissions: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Nfs4Acl {
    pub entries: Vec<Nfs4Ace>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EncryptionConfig {
    pub enabled: bool,
    pub kdf: String,
    pub salt_hex: String,
    pub key_check_nonce_hex: String,
    pub key_check_ciphertext_hex: String,
}

impl Default for EncryptionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            kdf: "argon2id".to_string(),
            salt_hex: String::new(),
            key_check_nonce_hex: String::new(),
            key_check_ciphertext_hex: String::new(),
        }
    }
}

impl std::str::FromStr for DiskStatus {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "online" => Ok(Self::Online),
            "degraded" => Ok(Self::Degraded),
            "draining" => Ok(Self::Draining),
            "failed" => Ok(Self::Failed),
            "offline" => Ok(Self::Offline),
            "removed" => Ok(Self::Removed),
            other => Err(format!("unknown disk status: {other}")),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VolumeConfig {
    pub k: usize,
    pub m: usize,
    pub chunk_size: usize,
    pub compression: Compression,
    pub compression_level: i32,
    pub l2_cache_bytes: u64,
    pub fsname: String,
    #[serde(default)]
    pub io_mode: IoMode,
    #[serde(default)]
    pub direct_io: bool,
    #[serde(default)]
    pub zero_copy: bool,
    #[serde(default)]
    pub numa_aware: bool,
    #[serde(default)]
    pub defer_journal_flush: bool,
    #[serde(default)]
    pub defer_metadata_commit: bool,
    #[serde(default)]
    pub defer_data_flush: bool,
    #[serde(default = "default_deferred_commit_interval_ms")]
    pub deferred_commit_interval_ms: u64,
    #[serde(default = "default_deferred_commit_max_transactions")]
    pub deferred_commit_max_transactions: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LayoutConfig {
    pub id: String,
    pub k: usize,
    pub m: usize,
    pub chunk_size: usize,
    pub created_txid: u64,
    #[serde(default)]
    pub sealed: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ReshapeState {
    pub id: String,
    pub target_layout: String,
    pub from_layouts: Vec<String>,
    #[serde(default)]
    pub cursor: Option<InodeId>,
    #[serde(default)]
    pub rewritten_files: u64,
    #[serde(default)]
    pub complete: bool,
}

impl Default for VolumeConfig {
    fn default() -> Self {
        Self {
            k: 4,
            m: 2,
            chunk_size: 256 * 1024,
            compression: Compression::Zstd,
            compression_level: 3,
            l2_cache_bytes: 4 * 1024 * 1024 * 1024,
            fsname: "argosfs".to_string(),
            io_mode: IoMode::Buffered,
            direct_io: false,
            zero_copy: true,
            numa_aware: true,
            defer_journal_flush: false,
            defer_metadata_commit: false,
            defer_data_flush: false,
            deferred_commit_interval_ms: DEFAULT_DEFERRED_COMMIT_INTERVAL_MS,
            deferred_commit_max_transactions: DEFAULT_DEFERRED_COMMIT_MAX_TRANSACTIONS,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct HealthCounters {
    pub reallocated_sectors: u64,
    pub pending_sectors: u64,
    pub crc_errors: u64,
    pub io_errors: u64,
    pub latency_ms: f64,
    pub wear_percent: f64,
    pub temperature_c: f64,
    #[serde(default)]
    pub last_smart_refresh_at: f64,
    #[serde(default)]
    pub smart_device_type: String,
    #[serde(default)]
    pub smart_fields_observed: Vec<String>,
    #[serde(default)]
    pub smart_fields_missing: Vec<String>,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub smart_status_failed: bool,
    #[serde(default, skip_serializing_if = "f64_is_zero")]
    pub smart_evidence_score: f64,
    #[serde(default, skip_serializing_if = "f64_is_zero")]
    pub smart_evidence_updated_at: f64,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub recent_reallocated_delta: u64,
    #[serde(default, skip_serializing_if = "f64_is_zero")]
    pub recent_reallocated_delta_at: f64,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub recent_crc_delta: u64,
    #[serde(default, skip_serializing_if = "f64_is_zero")]
    pub recent_crc_delta_at: f64,
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub recent_io_error_delta: u64,
    #[serde(default, skip_serializing_if = "f64_is_zero")]
    pub recent_io_error_delta_at: f64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct DiskProbe {
    pub class: DiskClass,
    pub backing_device: Option<PathBuf>,
    #[serde(default)]
    pub backing_fs_id: Option<String>,
    pub sysfs_block: Option<String>,
    pub rotational: Option<bool>,
    pub numa_node: Option<i32>,
    pub capacity_bytes: u64,
    pub available_bytes: u64,
    pub measured_read_mib_s: f64,
    pub measured_write_mib_s: f64,
    pub measured_read_latency_ms: f64,
    pub measured_write_latency_ms: f64,
    pub recommended_weight: f64,
    pub recommended_tier: StorageTier,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Disk {
    pub id: String,
    pub path: PathBuf,
    pub tier: StorageTier,
    pub weight: f64,
    pub status: DiskStatus,
    // Preserve an explicit offline decision when raw devices reappear.
    // Older metadata cannot distinguish scan- and manually-offline states.
    #[serde(default, skip_serializing_if = "is_false")]
    pub manually_offline: bool,
    // Unix time when this member was first seen absent from the scan.  Scrub
    // gives it a short grace period before rebuilding its shards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_since: Option<f64>,
    pub capacity_bytes: u64,
    #[serde(default)]
    pub capacity_source: CapacitySource,
    #[serde(default)]
    pub used_bytes: u64,
    pub health: HealthCounters,
    #[serde(default)]
    pub class: DiskClass,
    #[serde(default)]
    pub backing_device: Option<PathBuf>,
    #[serde(default)]
    pub backing_fs_id: Option<String>,
    #[serde(default)]
    pub failure_domain: String,
    #[serde(default)]
    pub sysfs_block: Option<String>,
    #[serde(default)]
    pub rotational: Option<bool>,
    #[serde(default)]
    pub numa_node: Option<i32>,
    #[serde(default)]
    pub read_latency_ewma_ms: f64,
    #[serde(default)]
    pub write_latency_ewma_ms: f64,
    #[serde(default)]
    pub observed_read_mib_s: f64,
    #[serde(default)]
    pub observed_write_mib_s: f64,
    #[serde(default)]
    pub io_samples: u64,
    #[serde(default)]
    pub last_probe: DiskProbe,
    pub created_at: f64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Shard {
    pub slot: usize,
    pub disk_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<ShardLocation>,
    pub relpath: PathBuf,
    pub sha256: String,
    #[serde(default)]
    pub checksum_block_size: usize,
    #[serde(default)]
    pub subblock_sha256: Vec<String>,
    pub size: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ShardLocation {
    HostPath { disk_id: String, relpath: PathBuf },
    RawExtent(PhysicalExtent),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PhysicalExtent {
    pub disk_id: String,
    pub offset: u64,
    pub length: u64,
    pub generation: u64,
    #[serde(default)]
    pub flags: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileBlock {
    #[serde(default)]
    pub layout_id: String,
    pub stripe_id: String,
    pub raw_offset: u64,
    pub raw_size: usize,
    pub raw_sha256: String,
    pub codec: Compression,
    #[serde(default)]
    pub encrypted: bool,
    #[serde(default)]
    pub nonce_hex: String,
    pub compressed_size: usize,
    pub shard_size: usize,
    pub shards: Vec<Shard>,
    pub storage_class: StorageTier,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Inode {
    pub id: InodeId,
    pub kind: NodeKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    pub rdev: u64,
    pub atime: f64,
    pub mtime: f64,
    pub ctime: f64,
    /// Persistent ordered directory map: snapshots share untouched branches.
    pub entries: imbl::OrdMap<String, InodeId>,
    pub target: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "inline_data_base64"
    )]
    pub inline_data: Option<Vec<u8>>,
    #[serde(default)]
    pub inline_sha256: String,
    pub blocks: super::file_blocks::FileBlocks,
    pub xattrs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bytes: Option<u64>,
    #[serde(default)]
    pub posix_acl_access: Option<PosixAcl>,
    #[serde(default)]
    pub posix_acl_default: Option<PosixAcl>,
    #[serde(default)]
    pub nfs4_acl: Option<Nfs4Acl>,
    pub access_count: u64,
    pub write_count: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub storage_class: StorageTier,
    #[serde(default)]
    pub boot_critical: bool,
    #[serde(default)]
    pub workload_score: f64,
    #[serde(default)]
    pub last_accessed_at: f64,
    #[serde(default)]
    pub last_written_at: f64,
}

mod inline_data_base64 {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(value: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value
            .as_ref()
            .map(|data| BASE64.encode(data))
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Some(encoded) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        BASE64
            .decode(encoded)
            .map(Some)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Metadata {
    pub format: String,
    pub uuid: String,
    #[serde(default)]
    pub backend: BackendKind,
    #[serde(default)]
    pub raw_pool: RawPoolMetadata,
    pub created_at: f64,
    pub updated_at: f64,
    pub txid: u64,
    pub next_inode: InodeId,
    pub next_stripe: u64,
    pub config: VolumeConfig,
    #[serde(default)]
    pub layouts: BTreeMap<String, LayoutConfig>,
    #[serde(default)]
    pub current_write_layout: String,
    #[serde(default)]
    pub reshape: Option<ReshapeState>,
    #[serde(default)]
    pub encryption: EncryptionConfig,
    #[serde(default)]
    pub integrity: MetadataIntegrity,
    pub disks: BTreeMap<String, Disk>,
    pub inodes: TrackedInodes,
    /// Optional raw checkpoint extension, consumed only after physical and
    /// semantic verification. Never enters canonical metadata/journal JSON.
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub checkpoint_member_catalog: Option<super::inodes::CheckpointMemberCatalog>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawPoolMetadata {
    pub pool_name: String,
    #[serde(default)]
    pub format_version: u32,
    #[serde(default)]
    pub clean: bool,
    #[serde(default)]
    pub dirty_since_txid: u64,
    #[serde(default)]
    pub mount_generation: u64,
    #[serde(default)]
    pub allocators: BTreeMap<String, RawAllocatorState>,
    /// V3-only live pin index. Numeric and legacy formats never populate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_state: Option<RawSnapshotState>,
}

/// A pin holds a physical generation even after its live inode is gone.
/// The reference count counts distinct named snapshots, not directory links.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RawSnapshotPin {
    pub extent: PhysicalExtent,
    pub references: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RawSnapshotState {
    pub names: imbl::OrdSet<String>,
    pub pins: imbl::OrdMap<String, imbl::OrdMap<u64, RawSnapshotPin>>,
}

impl RawSnapshotState {
    pub fn pin(&self, extent: &PhysicalExtent) -> Option<&RawSnapshotPin> {
        self.pins.get(&extent.disk_id)?.get(&extent.offset)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawAllocatorState {
    pub block_size: u64,
    pub data_start: u64,
    pub data_end: u64,
    pub next_offset: u64,
    #[serde(default)]
    /// Persistent sequence: snapshots share unchanged extent chunks. Serde
    /// continues to encode the same JSON array in the same order.
    pub free_extents: super::free_extents::FreeExtents,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RawFreeExtent {
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MetadataIntegrity {
    pub generation: u64,
    pub previous_meta_hash: String,
    pub meta_hash: String,
    /// Only present on versioned raw delta-chain transactions. Legacy
    /// checkpoints retain their exact JSON encoding and hash identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_scheme: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MetadataCandidateReport {
    pub path: String,
    pub present: bool,
    pub valid: bool,
    pub txid: u64,
    pub generation: u64,
    pub meta_hash: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct RawJournalMemberReport {
    pub disk_id: String,
    pub readable: bool,
    pub valid_entries: u64,
    pub invalid_entries: u64,
    pub last_valid_txid: u64,
    pub last_valid_generation: u64,
    pub last_valid_record_hash: String,
    pub journal_end: u64,
    pub error: Option<String>,
}

/// An authenticated, bounded event record in a paged metadata pool.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PagedAuditEvent {
    pub sequence: u64,
    pub txid: u64,
    pub time: f64,
    pub action: String,
    pub details: serde_json::Value,
    pub advisory: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TransactionReport {
    pub valid_entries: u64,
    pub legacy_entries: u64,
    pub invalid_entries: u64,
    pub last_valid_txid: u64,
    pub last_valid_generation: u64,
    pub last_valid_record_hash: String,
    pub latest_snapshot_txid: u64,
    pub latest_snapshot_generation: u64,
    pub replayed: bool,
    pub selected_metadata_source: String,
    pub double_write_mismatches: u64,
    pub metadata_candidates: Vec<MetadataCandidateReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_journal_members: Vec<RawJournalMemberReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_journal_quorum: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paged_events: Vec<PagedAuditEvent>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HealthDiskReport {
    pub id: String,
    pub status: DiskStatus,
    pub tier: StorageTier,
    pub weight: f64,
    pub used_bytes: u64,
    pub capacity_bytes: u64,
    pub used_bytes_source: String,
    pub capacity_source: CapacitySource,
    pub available_bytes: u64,
    pub class: DiskClass,
    pub backing_device: Option<PathBuf>,
    pub rotational: Option<bool>,
    pub numa_node: Option<i32>,
    pub read_latency_ewma_ms: f64,
    pub write_latency_ewma_ms: f64,
    pub observed_read_mib_s: f64,
    pub observed_write_mib_s: f64,
    pub risk_score: f64,
    pub predicted_failure: bool,
    pub smart_stale: bool,
    pub reasons: Vec<String>,
    pub health: HealthCounters,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HealthReport {
    pub volume_uuid: String,
    pub txid: u64,
    pub files: usize,
    pub directories: usize,
    pub symlinks: usize,
    pub specials: usize,
    pub disks: Vec<HealthDiskReport>,
    pub cache: BTreeMap<String, serde_json::Value>,
    pub io_mode: IoMode,
    pub encryption_enabled: bool,
    #[serde(default)]
    pub metadata_inodes: usize,
    #[serde(default)]
    pub metadata_estimated_rss_bytes: u64,
    #[serde(default)]
    pub metadata_inode_limit: Option<usize>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct FsckReport {
    pub files_checked: u64,
    pub directories_checked: u64,
    pub damaged_files: u64,
    pub repaired_files: u64,
    /// Physical shards reconstructed without rewriting the containing files.
    #[serde(default)]
    pub reconstructed_shards: u64,
    /// Verified shard payload bytes consumed by successful reconstruction.
    #[serde(default)]
    pub repair_bytes_read: u64,
    /// Physical reconstructed shard payload bytes written.
    #[serde(default)]
    pub repair_bytes_written: u64,
    /// Time spent in successful reconstruction, in milliseconds.
    #[serde(default)]
    pub repair_elapsed_ms: u64,
    /// Whole-file rewrites triggered by repair (normally zero).
    #[serde(default)]
    pub full_file_rewrites: u64,
    pub unrecoverable_files: u64,
    pub missing_shards: u64,
    pub checksum_errors: u64,
    /// Extra shard reads after a checksum/size mismatch.
    pub shard_read_retries: u64,
    /// Shards that a retry read successfully after a mismatch.
    pub shard_read_recovered: u64,
    /// Historical shard placements verified by the experimental V3 audit.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub snapshot_shards_checked: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub snapshot_shards_damaged: u64,
    pub orphan_shards: u64,
    pub removed_orphans: u64,
    /// Allocated raw extent bytes with no durable shard reference.
    #[serde(default)]
    pub orphan_extent_bytes: u64,
    /// Raw orphan bytes returned to the free list by this pass.
    #[serde(default)]
    pub reclaimed_extent_bytes: u64,
    /// Journal regions reset because they held only stale entries below the
    /// selected metadata checkpoint.  Set by `fsck --repair`.
    #[serde(default)]
    pub journals_reset: u64,
    /// Physical read-after-write attempts, including retries.
    #[serde(default)]
    pub write_verify_checks: u64,
    #[serde(default)]
    pub write_verify_retries: u64,
    #[serde(default)]
    pub write_verify_failures: u64,
    /// Includes stale/reclaimed extents and queue overflow; not known damage.
    #[serde(default)]
    pub write_verify_skipped: u64,
    pub errors: Vec<String>,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[cfg(test)]
#[path = "types_tests.rs"]
mod tests;
