//! Shared physical member envelope: protected-region checks, redundant
//! superblocks and labels. Independent of namespace or metadata storage.
use super::format::{
    align_down, RawSuperblock, BACKUP_REGION_SIZE, DEVICE_LABEL_OFFSET,
    FIXED_BACKUP_SUPERBLOCK_OFFSET, PRIMARY_SUPERBLOCK_OFFSET, PROTECTIVE_HEADER_OFFSET,
    REQUIRED_FEATURE_MANAGED_ELASTIC_ADDRESS, SUPERBLOCK_SIZE,
};
use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};

const PROTECTIVE_MAGIC: &[u8; 16] = b"ARGOSFS-RAW-HD\0\0";
const RAW_SCAN_ATTEMPTS: usize = 3;
const RAW_SCAN_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

pub(crate) fn preflight_empty(
    backend: &dyn StorageBackend,
    superblocks: &[RawSuperblock],
    force: bool,
) -> Result<()> {
    if force {
        return Ok(());
    }
    for sb in superblocks {
        let mut buf = vec![0u8; SUPERBLOCK_SIZE];
        if backend
            .read_at(&sb.disk_id, PRIMARY_SUPERBLOCK_OFFSET, &mut buf)
            .is_ok()
            && RawSuperblock::decode(&buf).is_ok()
        {
            return Err(ArgosError::AlreadyExists(format!(
                "{} already contains an ArgosFS raw superblock; pass --force to overwrite",
                sb.disk_id
            )));
        }
        let probe_len = sb.data.offset.clamp(128 * 1024, 4 * 1024 * 1024) as usize;
        let mut head = vec![0u8; probe_len];
        backend.read_at(&sb.disk_id, 0, &mut head)?;
        let capacity = backend.capacity(&sb.disk_id)?;
        let tail_len = probe_len.min(capacity as usize);
        let mut tail = vec![0u8; tail_len];
        backend.read_at(
            &sb.disk_id,
            capacity.saturating_sub(tail_len as u64),
            &mut tail,
        )?;
        if has_known_signature(&head, &tail) || head.iter().chain(&tail).any(|byte| *byte != 0) {
            return Err(ArgosError::UnsafeMount(format!(
                "{} contains an existing signature or non-zero data in protected probe regions; pass --force to overwrite",
                sb.disk_id
            )));
        }
    }
    Ok(())
}

pub(crate) fn has_known_signature(head: &[u8], tail: &[u8]) -> bool {
    head.starts_with(b"hsqs")
        || head.starts_with(b"XFSB")
        || head.starts_with(b"LUKS\xba\xbe")
        || head.get(3..11) == Some(b"NTFS    ")
        || head.get(3..11) == Some(b"EXFAT   ")
        || head.get(512..520) == Some(b"EFI PART")
        || head.get(512..520) == Some(b"LABELONE")
        || head.get(0x438..0x43a) == Some(&[0x53, 0xef])
        || head.get(1024..1028) == Some(&0xF2F5_2010u32.to_le_bytes())
        || head.get(4096..4100) == Some(&0xA92B_4EFCu32.to_le_bytes())
        || head
            .get(0x10040..0x10048)
            .is_some_and(|sig| sig == b"_BHRfS_M")
        || contains_swap_signature(head)
        || contains_swap_signature(tail)
        || tail.windows(8).any(|window| window == b"EFI PART")
        || tail
            .windows(4)
            .any(|window| window == 0xA92B_4EFCu32.to_le_bytes())
}

pub(crate) fn contains_swap_signature(bytes: &[u8]) -> bool {
    [4096usize, 8192, 16384, 32768, 65536]
        .into_iter()
        .filter_map(|page_size| page_size.checked_sub(10))
        .any(|offset| bytes.get(offset..offset + 10) == Some(b"SWAPSPACE2"))
}

pub(crate) fn initialize_member_headers(
    backend: &dyn StorageBackend,
    superblocks: &[RawSuperblock],
) -> Result<()> {
    for sb in superblocks {
        let device_id = sb.disk_id.clone();
        let mut header = [0u8; 4096];
        header[..16].copy_from_slice(PROTECTIVE_MAGIC);
        backend.write_at(&device_id, PROTECTIVE_HEADER_OFFSET, &header)?;
        backend.write_at(&device_id, PRIMARY_SUPERBLOCK_OFFSET, &sb.encode())?;
        if sb.required_feature_flags & REQUIRED_FEATURE_MANAGED_ELASTIC_ADDRESS != 0 {
            backend.write_at(&device_id, FIXED_BACKUP_SUPERBLOCK_OFFSET, &sb.encode())?;
        }
        backend.write_at(&device_id, DEVICE_LABEL_OFFSET, &sb.device_label().encode())?;
        backend.write_at(&device_id, sb.backup_superblock_offset, &sb.encode())?;
        backend.write_at(
            &device_id,
            sb.backup_superblock_offset + SUPERBLOCK_SIZE as u64,
            &sb.device_label().encode(),
        )?;
    }
    backend.flush_all()
}

pub(crate) fn read_superblock_with_backup(
    backend: &dyn StorageBackend,
    device_id: &str,
    capacity: u64,
) -> Result<(RawSuperblock, &'static str)> {
    let mut last = None;
    for attempt in 0..RAW_SCAN_ATTEMPTS {
        match read_superblock_with_backup_once(backend, device_id, capacity) {
            Ok(found) => return Ok(found),
            Err(err @ (ArgosError::DeviceFailed { .. } | ArgosError::DeviceTimeout { .. })) => {
                // A fenced device cannot recover inside the same backend.
                // Leave recovery to the outer scan, which reopens it.
                return Err(err);
            }
            Err(err) => last = Some(err),
        }
        if attempt + 1 < RAW_SCAN_ATTEMPTS {
            std::thread::sleep(RAW_SCAN_RETRY_DELAY);
        }
    }
    Err(last.expect("superblock read makes at least one attempt"))
}

fn read_superblock_with_backup_once(
    backend: &dyn StorageBackend,
    device_id: &str,
    capacity: u64,
) -> Result<(RawSuperblock, &'static str)> {
    let mut primary = vec![0u8; SUPERBLOCK_SIZE];
    let primary_result = backend
        .read_at(
            &device_id.to_string(),
            PRIMARY_SUPERBLOCK_OFFSET,
            &mut primary,
        )
        .and_then(|()| RawSuperblock::decode(&primary))
        .and_then(|sb| {
            sb.validate_device_capacity(capacity)?;
            Ok(sb)
        });
    match primary_result {
        Ok(sb) => Ok((sb, "primary")),
        Err(primary_err) => {
            let mut fixed = [0; SUPERBLOCK_SIZE];
            if let Ok(sb) = backend
                .read_at(
                    &device_id.to_string(),
                    FIXED_BACKUP_SUPERBLOCK_OFFSET,
                    &mut fixed,
                )
                .and_then(|()| RawSuperblock::decode(&fixed))
                .and_then(|sb| {
                    if sb.required_feature_flags & REQUIRED_FEATURE_MANAGED_ELASTIC_ADDRESS == 0 {
                        return Err(ArgosError::IncompatibleFormat(
                            "not an elastic bootstrap mirror".into(),
                        ));
                    }
                    sb.validate_device_capacity(capacity)?;
                    Ok(sb)
                })
            {
                return Ok((sb, "fixed-backup"));
            }
            let mut backup = vec![0u8; SUPERBLOCK_SIZE];
            let backup_offset = backup_superblock_offset_for_capacity(capacity);
            backend
                .read_at(&device_id.to_string(), backup_offset, &mut backup)
                .and_then(|()| RawSuperblock::decode(&backup))
                .and_then(|sb| {
                    sb.validate_device_capacity(capacity)?;
                    Ok(sb)
                })
                .map(|sb| (sb, "backup"))
                .map_err(|backup_err| {
                    if matches!(
                        backup_err,
                        ArgosError::DeviceFailed { .. } | ArgosError::DeviceTimeout { .. }
                    ) {
                        return backup_err;
                    }
                    // A completely unreadable member is an I/O outage, not
                    // evidence of an incompatible on-disk format.
                    if primary_err.is_fatal_device_error() && backup_err.is_fatal_device_error() {
                        return ArgosError::DeviceFailed {
                            disk_id: device_id.to_owned(),
                            reason: format!("primary superblock: {primary_err}; backup: {backup_err}"),
                        };
                    }
                    ArgosError::IncompatibleFormat(format!(
                        "primary superblock failed ({primary_err}); backup superblock failed ({backup_err})"
                    ))
                })
        }
    }
}

pub(crate) fn backup_superblock_offset_for_capacity(capacity: u64) -> u64 {
    align_down(capacity.saturating_sub(BACKUP_REGION_SIZE), 4096)
}
