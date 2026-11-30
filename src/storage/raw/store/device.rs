use super::*;
#[cfg(test)]
pub(super) use crate::storage::raw::member_header::{
    backup_superblock_offset_for_capacity, contains_swap_signature, has_known_signature,
};
pub(super) use crate::storage::raw::member_header::{preflight_empty, read_superblock_with_backup};
pub(super) use crate::storage::raw::member_scan::superblock_from_path;
pub use crate::storage::raw::member_scan::{inspect_device, scan_paths};
#[cfg(test)]
pub(super) use crate::storage::raw::member_scan::{
    scan_one_path_once, scan_one_path_with_retry, validate_label_matches_superblock,
};

#[allow(clippy::too_many_arguments)]
pub fn superblock_for_device(
    pool_uuid: Uuid,
    disk_index: usize,
    disk_id: &str,
    k: usize,
    m: usize,
    chunk_size: usize,
    capacity: u64,
    label: &str,
) -> Result<RawSuperblock> {
    superblock_for_device_with_layout(
        pool_uuid, disk_index, disk_id, k, m, chunk_size, capacity, label, false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn superblock_for_device_with_layout(
    pool_uuid: Uuid,
    disk_index: usize,
    disk_id: &str,
    k: usize,
    m: usize,
    chunk_size: usize,
    capacity: u64,
    label: &str,
    paged: bool,
) -> Result<RawSuperblock> {
    let disk_index = u32::try_from(disk_index)
        .map_err(|_| ArgosError::Invalid("raw disk index exceeds u32".to_string()))?;
    let k = u32::try_from(k)
        .map_err(|_| ArgosError::Invalid("raw data shard count exceeds u32".to_string()))?;
    let m = u32::try_from(m)
        .map_err(|_| ArgosError::Invalid("raw parity shard count exceeds u32".to_string()))?;
    let chunk_size = u64::try_from(chunk_size)
        .map_err(|_| ArgosError::Invalid("raw chunk size exceeds u64".to_string()))?;
    RawSuperblock::new_with_layout(
        pool_uuid,
        Uuid::new_v4(),
        disk_id.to_string(),
        disk_index,
        k,
        m,
        chunk_size,
        capacity,
        label.to_string(),
        paged,
    )
}
