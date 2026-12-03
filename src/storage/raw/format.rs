use super::wire::{self, put_u32, put_u64};
use crate::error::{ArgosError, Result};
use crate::types::RAW_FORMAT_VERSION;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PROTECTIVE_HEADER_OFFSET: u64 = 0;
pub const PRIMARY_SUPERBLOCK_OFFSET: u64 = 4 * 1024;
pub const DEVICE_LABEL_OFFSET: u64 = 64 * 1024;
pub const JOURNAL_REGION_OFFSET: u64 = 1024 * 1024;
pub const JOURNAL_REGION_SIZE: u64 = 2 * 1024 * 1024;
pub const METADATA_REGION_OFFSET: u64 = 4 * 1024 * 1024;
pub const METADATA_REGION_SIZE: u64 = 8 * 1024 * 1024;
pub const ALLOCATOR_REGION_OFFSET: u64 = 12 * 1024 * 1024;
pub const ALLOCATOR_REGION_SIZE: u64 = 4 * 1024 * 1024;
pub const DATA_REGION_OFFSET: u64 = 16 * 1024 * 1024;
pub const BACKUP_REGION_SIZE: u64 = 1024 * 1024;
const LARGE_LAYOUT_MIN_DEVICE_BYTES: u64 = 128 * 1024 * 1024;
const LARGE_JOURNAL_REGION_SIZE: u64 = 8 * 1024 * 1024;
const LARGE_METADATA_REGION_SIZE: u64 = 64 * 1024 * 1024;
const LARGE_METADATA_REGION_MAX_SIZE: u64 = 1024 * 1024 * 1024;
// The metadata region holds the JSON inode table twice (current checkpoint and
// mirror).  A fixed 64 MiB region only leaves about 32 MiB for the inode table,
// which a normal home directory can exhaust after roughly 40,000 small files.
// Scale the region with the device so larger cards do not run out of metadata
// long before they run out of data space.
const METADATA_CAPACITY_DIVISOR: u64 = 64;
// Paged metadata stores one authenticated record per inode, directory entry,
// extended attribute and data block, in 4 KiB COW pages. The legacy JSON
// checkpoint region was never sized for that record density: the capacity/64
// default was exhausted after about 84k inodes on a 32 GB member. Reserve a
// twelfth of the member instead, bounded so large cards keep most of their
// space for data.
const PAGED_METADATA_CAPACITY_DIVISOR: u64 = 12;
const PAGED_METADATA_REGION_MAX_SIZE: u64 = 4 * 1024 * 1024 * 1024;
pub const SUPERBLOCK_SIZE: usize = 4096;
pub const DEVICE_LABEL_SIZE: usize = 4096;
pub const MIN_DEVICE_BYTES: u64 = 20 * 1024 * 1024;
pub const RAW_BLOCK_SIZE: u64 = 4096;
pub const RAW_SUPER_MAGIC: &[u8; 16] = b"ARGOSFS-RAW-SB\0\0";
pub const RAW_LABEL_MAGIC: &[u8; 16] = b"ARGOSFS-RAW-LB\0\0";
pub const ENDIAN_MARKER: u32 = 0x1234_5678;
/// Persistent opt-in: old releases reject any member with this bit set.
/// Only enable after every active member is fenced against legacy writers.
pub const REQUIRED_FEATURE_DELTA_INTEGRITY: u64 = 1 << 0;
/// Raw journal deltas may contain the compact array-splice operation. Older
/// readers fail closed on this required bit instead of silently rejecting or
/// misapplying a splice record.
pub const REQUIRED_FEATURE_ARRAY_SPLICE: u64 = 1 << 1;
/// Journal records can carry LZ4-compressed JSON behind a flagged length.
/// Older readers must reject upgraded members before attempting replay.
pub const REQUIRED_FEATURE_JOURNAL_COMPRESSION: u64 = 1 << 2;
/// Independent authenticated metadata page arena and immutable membership manifest.
pub const REQUIRED_FEATURE_PAGED_METADATA: u64 = 1 << 3;
/// Offline upgrade fence; old binaries cannot open a member while its new arena is staged.
pub const REQUIRED_FEATURE_PAGED_MIGRATION: u64 = 1 << 4;
/// Configuration epochs and joint quorum certificates.
pub const REQUIRED_FEATURE_PAGED_TOPOLOGY: u64 = 1 << 5;
/// Bits 8..15 of optional feature flags identify the erasure-code wire format.
/// Zero is the implicit legacy ID used by superblocks formatted before #259.
/// Both IDs currently use byte-identical GF(2^8) systematic Vandermonde parity.
/// An incompatible future codec MUST also set a required feature bit so older
/// writers cannot silently produce incompatible stripes.
pub const CODEC_ID_LEGACY_GF8: u8 = 0;
pub const CODEC_ID_VANDERMONDE_GF8: u8 = 1;
const CODEC_ID_SHIFT: u32 = 8;
const CODEC_ID_MASK: u64 = 0xff << CODEC_ID_SHIFT;
const SUPPORTED_REQUIRED_FEATURE_FLAGS: u64 = REQUIRED_FEATURE_DELTA_INTEGRITY
    | REQUIRED_FEATURE_ARRAY_SPLICE
    | REQUIRED_FEATURE_JOURNAL_COMPRESSION
    | REQUIRED_FEATURE_PAGED_METADATA
    | REQUIRED_FEATURE_PAGED_MIGRATION
    | REQUIRED_FEATURE_PAGED_TOPOLOGY;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawRegion {
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawSuperblock {
    pub pool_uuid: Uuid,
    pub device_uuid: Uuid,
    pub disk_id: String,
    pub disk_index: u32,
    pub k: u32,
    pub m: u32,
    pub chunk_size: u64,
    pub generation: u64,
    pub clean: bool,
    pub feature_flags: u64,
    pub required_feature_flags: u64,
    pub block_size: u32,
    pub sector_size: u32,
    pub journal: RawRegion,
    pub metadata: RawRegion,
    pub allocator: RawRegion,
    pub data: RawRegion,
    pub backup_superblock_offset: u64,
    pub label: String,
    pub last_mount_time: u64,
    pub last_clean_unmount_time: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawDeviceLabel {
    pub pool_uuid: Uuid,
    pub device_uuid: Uuid,
    pub disk_id: String,
    pub disk_index: u32,
    pub generation: u64,
    pub label: String,
}

impl RawSuperblock {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool_uuid: Uuid,
        device_uuid: Uuid,
        disk_id: String,
        disk_index: u32,
        k: u32,
        m: u32,
        chunk_size: u64,
        capacity: u64,
        label: String,
    ) -> Result<Self> {
        Self::new_with_layout(
            pool_uuid,
            device_uuid,
            disk_id,
            disk_index,
            k,
            m,
            chunk_size,
            capacity,
            label,
            false,
        )
    }

    /// Build a superblock with a metadata reserve sized for the selected
    /// persistent metadata format. Paged pools need substantially more
    /// reserved space than the legacy checkpoint format.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_layout(
        pool_uuid: Uuid,
        device_uuid: Uuid,
        disk_id: String,
        disk_index: u32,
        k: u32,
        m: u32,
        chunk_size: u64,
        capacity: u64,
        label: String,
        paged: bool,
    ) -> Result<Self> {
        Self::new_with_layout_and_metadata(
            pool_uuid,
            device_uuid,
            disk_id,
            disk_index,
            k,
            m,
            chunk_size,
            capacity,
            label,
            paged,
            None,
        )
    }

    /// Build a superblock and optionally override the per-member metadata
    /// region size. The override is used by `mkfs --arena-size` for paged
    /// pools so a namespace can be sized beyond the capacity-derived default.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_layout_and_metadata(
        pool_uuid: Uuid,
        device_uuid: Uuid,
        disk_id: String,
        disk_index: u32,
        k: u32,
        m: u32,
        chunk_size: u64,
        capacity: u64,
        label: String,
        paged: bool,
        metadata_bytes: Option<u64>,
    ) -> Result<Self> {
        if k == 0 || k.checked_add(m).is_none() || chunk_size == 0 {
            return Err(ArgosError::Invalid(
                "invalid raw erasure layout or chunk size".to_string(),
            ));
        }
        if disk_id.is_empty() || disk_id.len() >= 64 {
            return Err(ArgosError::Invalid(
                "raw disk id must contain between 1 and 63 bytes".to_string(),
            ));
        }
        if label.len() >= 128 {
            return Err(ArgosError::Invalid(
                "raw pool label must contain at most 127 bytes".to_string(),
            ));
        }
        if capacity < MIN_DEVICE_BYTES {
            return Err(ArgosError::Invalid(format!(
                "device too small for raw ArgosFS layout: {capacity} bytes, need at least {MIN_DEVICE_BYTES}"
            )));
        }
        let regions = raw_regions_for_capacity_mode(capacity, paged, metadata_bytes)?;
        let backup_superblock_offset =
            align_down(capacity.saturating_sub(BACKUP_REGION_SIZE), 4096);
        let data_end = backup_superblock_offset;
        validate_region_order(
            regions.journal,
            regions.metadata,
            regions.allocator,
            regions.data,
            backup_superblock_offset,
        )?;
        if data_end <= regions.data.offset {
            return Err(ArgosError::Invalid(
                "device has no usable data region after metadata layout".to_string(),
            ));
        }
        Ok(Self {
            pool_uuid,
            device_uuid,
            disk_id,
            disk_index,
            k,
            m,
            chunk_size,
            generation: 1,
            clean: true,
            feature_flags: u64::from(CODEC_ID_VANDERMONDE_GF8) << CODEC_ID_SHIFT,
            required_feature_flags: 0,
            block_size: RAW_BLOCK_SIZE as u32,
            sector_size: 512,
            journal: regions.journal,
            metadata: regions.metadata,
            allocator: regions.allocator,
            data: RawRegion {
                offset: regions.data.offset,
                length: data_end - regions.data.offset,
            },
            backup_superblock_offset,
            label,
            last_mount_time: 0,
            last_clean_unmount_time: 0,
        })
    }

    /// The on-disk erasure codec identifier; zero means a legacy superblock.
    pub fn codec_id(&self) -> u8 {
        ((self.feature_flags & CODEC_ID_MASK) >> CODEC_ID_SHIFT) as u8
    }

    pub fn device_label(&self) -> RawDeviceLabel {
        RawDeviceLabel {
            pool_uuid: self.pool_uuid,
            device_uuid: self.device_uuid,
            disk_id: self.disk_id.clone(),
            disk_index: self.disk_index,
            generation: self.generation,
            label: self.label.clone(),
        }
    }

    pub fn encode(&self) -> [u8; SUPERBLOCK_SIZE] {
        let mut out = [0u8; SUPERBLOCK_SIZE];
        out[..16].copy_from_slice(RAW_SUPER_MAGIC);
        put_u32(&mut out, 16, RAW_FORMAT_VERSION);
        put_u32(&mut out, 20, 1);
        put_u32(&mut out, 24, ENDIAN_MARKER);
        put_u64(&mut out, 32, self.generation);
        put_u64(&mut out, 40, self.feature_flags);
        put_u64(&mut out, 48, self.required_feature_flags);
        put_u32(&mut out, 56, self.block_size);
        put_u32(&mut out, 60, self.sector_size);
        out[64..80].copy_from_slice(self.pool_uuid.as_bytes());
        out[80..96].copy_from_slice(self.device_uuid.as_bytes());
        put_u32(&mut out, 96, self.disk_index);
        put_u32(&mut out, 100, self.k);
        put_u32(&mut out, 104, self.m);
        put_u32(&mut out, 108, u32::from(self.clean));
        put_u64(&mut out, 112, self.chunk_size);
        put_region(&mut out, 128, self.journal);
        put_region(&mut out, 144, self.metadata);
        put_region(&mut out, 160, self.allocator);
        put_region(&mut out, 176, self.data);
        put_u64(&mut out, 192, self.backup_superblock_offset);
        put_u64(&mut out, 200, self.last_mount_time);
        put_u64(&mut out, 208, self.last_clean_unmount_time);
        put_fixed_str(&mut out, 256, 64, &self.disk_id);
        put_fixed_str(&mut out, 320, 128, &self.label);
        let checksum = checksum_with_zeroed_field(&out, 224, 32);
        out[224..256].copy_from_slice(&checksum);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < SUPERBLOCK_SIZE {
            return Err(ArgosError::IncompatibleFormat(
                "superblock buffer is too small".to_string(),
            ));
        }
        if &bytes[..16] != RAW_SUPER_MAGIC {
            return Err(ArgosError::IncompatibleFormat(
                "missing ArgosFS raw superblock magic".to_string(),
            ));
        }
        let version = get_u32(bytes, 16)?;
        if version != RAW_FORMAT_VERSION {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported raw format version {version}"
            )));
        }
        if get_u32(bytes, 20)? > RAW_FORMAT_VERSION {
            return Err(ArgosError::IncompatibleFormat(format!(
                "minimum compatible version {} is newer than this binary",
                get_u32(bytes, 20)?
            )));
        }
        if get_u32(bytes, 24)? != ENDIAN_MARKER {
            return Err(ArgosError::IncompatibleFormat(
                "endianness marker mismatch".to_string(),
            ));
        }
        let expected = checksum_with_zeroed_field(&bytes[..SUPERBLOCK_SIZE], 224, 32);
        if expected.as_slice() != &bytes[224..256] {
            return Err(ArgosError::Checksum(
                "raw superblock checksum mismatch".to_string(),
            ));
        }
        let feature_flags = get_u64(bytes, 40)?;
        let codec_id = ((feature_flags & CODEC_ID_MASK) >> CODEC_ID_SHIFT) as u8;
        if !matches!(codec_id, CODEC_ID_LEGACY_GF8 | CODEC_ID_VANDERMONDE_GF8) {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported raw erasure codec id {codec_id}"
            )));
        }
        let required_feature_flags = get_u64(bytes, 48)?;
        let unsupported = required_feature_flags & !SUPPORTED_REQUIRED_FEATURE_FLAGS;
        if unsupported != 0 {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported required raw feature flags 0x{unsupported:x}"
            )));
        }
        let block_size = get_u32(bytes, 56)?;
        let sector_size = get_u32(bytes, 60)?;
        let k = get_u32(bytes, 100)?;
        let m = get_u32(bytes, 104)?;
        let chunk_size = get_u64(bytes, 112)?;
        if block_size != RAW_BLOCK_SIZE as u32 {
            return Err(ArgosError::IncompatibleFormat(format!(
                "unsupported raw block size {block_size}"
            )));
        }
        if sector_size == 0 || !sector_size.is_power_of_two() || block_size % sector_size != 0 {
            return Err(ArgosError::IncompatibleFormat(format!(
                "invalid raw sector size {sector_size} for block size {block_size}"
            )));
        }
        if k == 0 || k.checked_add(m).is_none() || chunk_size == 0 {
            return Err(ArgosError::IncompatibleFormat(
                "invalid raw erasure layout or chunk size".to_string(),
            ));
        }
        let journal = get_region(bytes, 128)?;
        let metadata = get_region(bytes, 144)?;
        let allocator = get_region(bytes, 160)?;
        let data = get_region(bytes, 176)?;
        validate_region("journal", journal)?;
        validate_region("metadata", metadata)?;
        validate_region("allocator", allocator)?;
        validate_region("data", data)?;
        let backup_superblock_offset = get_u64(bytes, 192)?;
        validate_region_order(journal, metadata, allocator, data, backup_superblock_offset)?;
        Ok(Self {
            pool_uuid: uuid_from(bytes, 64)?,
            device_uuid: uuid_from(bytes, 80)?,
            disk_id: get_fixed_str(bytes, 256, 64)?,
            disk_index: get_u32(bytes, 96)?,
            k,
            m,
            chunk_size,
            generation: get_u64(bytes, 32)?,
            clean: get_u32(bytes, 108)? != 0,
            feature_flags,
            required_feature_flags,
            block_size,
            sector_size,
            journal,
            metadata,
            allocator,
            data,
            backup_superblock_offset,
            label: get_fixed_str(bytes, 320, 128)?,
            last_mount_time: get_u64(bytes, 200)?,
            last_clean_unmount_time: get_u64(bytes, 208)?,
        })
    }

    pub fn validate_device_capacity(&self, capacity: u64) -> Result<()> {
        let backup_end = self
            .backup_superblock_offset
            .checked_add((SUPERBLOCK_SIZE + DEVICE_LABEL_SIZE) as u64)
            .ok_or_else(|| {
                ArgosError::IncompatibleFormat("backup superblock range overflow".to_string())
            })?;
        if backup_end > capacity {
            return Err(ArgosError::IncompatibleFormat(format!(
                "raw layout backup offset {} does not fit device capacity {capacity}",
                self.backup_superblock_offset
            )));
        }
        for (name, region) in [
            ("journal", self.journal),
            ("metadata", self.metadata),
            ("allocator", self.allocator),
            ("data", self.data),
        ] {
            let end = region
                .offset
                .checked_add(region.length)
                .ok_or_else(|| ArgosError::IncompatibleFormat(format!("{name} region overflow")))?;
            if end > capacity {
                return Err(ArgosError::IncompatibleFormat(format!(
                    "{name} region ends at {end}, beyond device capacity {capacity}"
                )));
            }
        }
        Ok(())
    }
}

fn validate_region_order(
    journal: RawRegion,
    metadata: RawRegion,
    allocator: RawRegion,
    data: RawRegion,
    backup_superblock_offset: u64,
) -> Result<()> {
    let end = |name: &str, region: RawRegion| {
        region
            .offset
            .checked_add(region.length)
            .ok_or_else(|| ArgosError::IncompatibleFormat(format!("{name} region overflow")))
    };
    if journal.offset < DEVICE_LABEL_OFFSET + DEVICE_LABEL_SIZE as u64
        || end("journal", journal)? > metadata.offset
        || end("metadata", metadata)? > allocator.offset
        || end("allocator", allocator)? > data.offset
        || end("data", data)? > backup_superblock_offset
        || !backup_superblock_offset.is_multiple_of(RAW_BLOCK_SIZE)
    {
        return Err(ArgosError::IncompatibleFormat(
            "raw superblock regions overlap or are out of order".to_string(),
        ));
    }
    Ok(())
}

struct RawLayoutRegions {
    journal: RawRegion,
    metadata: RawRegion,
    allocator: RawRegion,
    data: RawRegion,
}

fn large_metadata_region_size(capacity: u64, paged: bool) -> u64 {
    let (divisor, max) = if paged {
        (
            PAGED_METADATA_CAPACITY_DIVISOR,
            PAGED_METADATA_REGION_MAX_SIZE,
        )
    } else {
        (METADATA_CAPACITY_DIVISOR, LARGE_METADATA_REGION_MAX_SIZE)
    };
    // A paged member needs a second arena of the same size to stage the next
    // configuration. A 64 MiB floor on a 128 MiB member would reserve half of
    // the device and leave no room for that staging arena, so every topology
    // change (add/remove/replace/reshape) failed with DiskFull. The scaled
    // default already leaves ample room above this threshold; only the floor
    // forced the broken geometry. Keep the historical 64 MiB floor for the
    // legacy checkpoint layout.
    let min = if paged {
        METADATA_REGION_SIZE
    } else {
        LARGE_METADATA_REGION_SIZE
    };
    let scaled = align_down(capacity / divisor, RAW_BLOCK_SIZE);
    scaled.clamp(min, max)
}

fn raw_regions_for_capacity_mode(
    capacity: u64,
    paged: bool,
    metadata_bytes: Option<u64>,
) -> Result<RawLayoutRegions> {
    if let Some(length) = metadata_bytes {
        validate_explicit_metadata_size(length)?;
    }
    let metadata_length = metadata_bytes.unwrap_or_else(|| {
        if capacity >= LARGE_LAYOUT_MIN_DEVICE_BYTES {
            large_metadata_region_size(capacity, paged)
        } else {
            METADATA_REGION_SIZE
        }
    });
    if capacity >= LARGE_LAYOUT_MIN_DEVICE_BYTES {
        let journal = RawRegion {
            offset: JOURNAL_REGION_OFFSET,
            length: LARGE_JOURNAL_REGION_SIZE,
        };
        let metadata = RawRegion {
            offset: journal.offset + journal.length,
            length: metadata_length,
        };
        let allocator = RawRegion {
            offset: metadata
                .offset
                .checked_add(metadata.length)
                .ok_or_else(|| ArgosError::Invalid("metadata region offset overflow".into()))?,
            length: ALLOCATOR_REGION_SIZE,
        };
        let data = RawRegion {
            offset: allocator
                .offset
                .checked_add(allocator.length)
                .ok_or_else(|| ArgosError::Invalid("allocator region offset overflow".into()))?,
            length: 0,
        };
        return Ok(RawLayoutRegions {
            journal,
            metadata,
            allocator,
            data,
        });
    }
    // The small layout keeps the historical 1 MiB gap between the journal
    // and metadata regions. An explicit arena size grows the metadata region
    // from its usual offset and moves the allocator/data regions after it.
    if metadata_bytes.is_some() {
        let journal = RawRegion {
            offset: JOURNAL_REGION_OFFSET,
            length: JOURNAL_REGION_SIZE,
        };
        let metadata = RawRegion {
            offset: METADATA_REGION_OFFSET,
            length: metadata_length,
        };
        let allocator = RawRegion {
            offset: metadata
                .offset
                .checked_add(metadata.length)
                .ok_or_else(|| ArgosError::Invalid("metadata region offset overflow".into()))?,
            length: ALLOCATOR_REGION_SIZE,
        };
        let data = RawRegion {
            offset: allocator
                .offset
                .checked_add(allocator.length)
                .ok_or_else(|| ArgosError::Invalid("allocator region offset overflow".into()))?,
            length: 0,
        };
        return Ok(RawLayoutRegions {
            journal,
            metadata,
            allocator,
            data,
        });
    }
    Ok(RawLayoutRegions {
        journal: RawRegion {
            offset: JOURNAL_REGION_OFFSET,
            length: JOURNAL_REGION_SIZE,
        },
        metadata: RawRegion {
            offset: METADATA_REGION_OFFSET,
            length: METADATA_REGION_SIZE,
        },
        allocator: RawRegion {
            offset: ALLOCATOR_REGION_OFFSET,
            length: ALLOCATOR_REGION_SIZE,
        },
        data: RawRegion {
            offset: DATA_REGION_OFFSET,
            length: 0,
        },
    })
}

fn validate_explicit_metadata_size(bytes: u64) -> Result<()> {
    if bytes < 64 * 1024 || !bytes.is_multiple_of(RAW_BLOCK_SIZE) {
        return Err(ArgosError::Invalid(
            "metadata arena size must be at least 64 KiB and a multiple of 4096 bytes".into(),
        ));
    }
    Ok(())
}

impl RawDeviceLabel {
    pub fn encode(&self) -> [u8; DEVICE_LABEL_SIZE] {
        let mut out = [0u8; DEVICE_LABEL_SIZE];
        out[..16].copy_from_slice(RAW_LABEL_MAGIC);
        put_u32(&mut out, 16, RAW_FORMAT_VERSION);
        put_u32(&mut out, 20, ENDIAN_MARKER);
        out[32..48].copy_from_slice(self.pool_uuid.as_bytes());
        out[48..64].copy_from_slice(self.device_uuid.as_bytes());
        put_u32(&mut out, 64, self.disk_index);
        put_u64(&mut out, 72, self.generation);
        put_fixed_str(&mut out, 128, 64, &self.disk_id);
        put_fixed_str(&mut out, 192, 128, &self.label);
        let checksum = checksum_with_zeroed_field(&out, 96, 32);
        out[96..128].copy_from_slice(&checksum);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < DEVICE_LABEL_SIZE {
            return Err(ArgosError::IncompatibleFormat(
                "device label buffer is too small".to_string(),
            ));
        }
        if &bytes[..16] != RAW_LABEL_MAGIC {
            return Err(ArgosError::IncompatibleFormat(
                "missing ArgosFS raw label magic".to_string(),
            ));
        }
        if get_u32(bytes, 16)? != RAW_FORMAT_VERSION || get_u32(bytes, 20)? != ENDIAN_MARKER {
            return Err(ArgosError::IncompatibleFormat(
                "unsupported raw label version or endian marker".to_string(),
            ));
        }
        let expected = checksum_with_zeroed_field(&bytes[..DEVICE_LABEL_SIZE], 96, 32);
        if expected.as_slice() != &bytes[96..128] {
            return Err(ArgosError::Checksum(
                "raw device label checksum mismatch".to_string(),
            ));
        }
        Ok(Self {
            pool_uuid: uuid_from(bytes, 32)?,
            device_uuid: uuid_from(bytes, 48)?,
            disk_id: get_fixed_str(bytes, 128, 64)?,
            disk_index: get_u32(bytes, 64)?,
            generation: get_u64(bytes, 72)?,
            label: get_fixed_str(bytes, 192, 128)?,
        })
    }
}

pub fn align_up(value: u64, alignment: u64) -> u64 {
    if alignment == 0 {
        value
    } else {
        value.div_ceil(alignment).saturating_mul(alignment)
    }
}

pub fn align_down(value: u64, alignment: u64) -> u64 {
    value
        .checked_div(alignment)
        .map(|blocks| blocks.saturating_mul(alignment))
        .unwrap_or(value)
}

fn validate_region(name: &str, region: RawRegion) -> Result<()> {
    if !region.offset.is_multiple_of(4096)
        || !region.length.is_multiple_of(4096)
        || region.length == 0
    {
        return Err(ArgosError::Invalid(format!(
            "{name} region must be non-empty and 4 KiB aligned"
        )));
    }
    region
        .offset
        .checked_add(region.length)
        .ok_or_else(|| ArgosError::Invalid(format!("{name} region overflows")))?;
    Ok(())
}

fn checksum_with_zeroed_field(bytes: &[u8], offset: usize, len: usize) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(&bytes[..offset]);
    hasher.update(vec![0u8; len]);
    hasher.update(&bytes[offset + len..]);
    hasher.finalize().into()
}

fn put_region(out: &mut [u8], offset: usize, region: RawRegion) {
    put_u64(out, offset, region.offset);
    put_u64(out, offset + 8, region.length);
}

fn get_region(bytes: &[u8], offset: usize) -> Result<RawRegion> {
    Ok(RawRegion {
        offset: get_u64(bytes, offset)?,
        length: get_u64(bytes, offset + 8)?,
    })
}

fn get_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    wire::read_u32(bytes, offset, "short u32 field")
}

fn get_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    wire::read_u64(bytes, offset, "short u64 field")
}

fn uuid_from(bytes: &[u8], offset: usize) -> Result<Uuid> {
    let raw = bytes
        .get(offset..offset + 16)
        .ok_or_else(|| ArgosError::CorruptedMetadata("short UUID field".to_string()))?;
    Uuid::from_slice(raw).map_err(|err| ArgosError::CorruptedMetadata(err.to_string()))
}

fn put_fixed_str(out: &mut [u8], offset: usize, len: usize, value: &str) {
    wire::put_string(out, offset, len.saturating_sub(1), value)
}

fn get_fixed_str(bytes: &[u8], offset: usize, len: usize) -> Result<String> {
    wire::read_string(bytes, offset, len, "short string field")
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
