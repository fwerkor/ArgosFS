//! Physical member discovery and inspection independent of the metadata engine.
use super::format::{
    RawDeviceLabel, RawSuperblock, DEVICE_LABEL_OFFSET, DEVICE_LABEL_SIZE,
    PRIMARY_SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE,
};
use super::member_header::{backup_superblock_offset_for_capacity, read_superblock_with_backup};
use crate::backend::{FileBlockBackend, StorageBackend};
use crate::error::{ArgosError, Result};
use crate::storage::guard::GuardedBackend;
use crate::types::BackendKind;
use serde::Serialize;
use std::{path::PathBuf, sync::Arc};
const RAW_SCAN_ATTEMPTS: usize = 3;
const RAW_SCAN_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Clone, Debug, Serialize)]
pub struct ScannedDevice {
    pub path: PathBuf,
    pub valid: bool,
    pub error: Option<String>,
    pub pool_uuid: Option<String>,
    pub device_uuid: Option<String>,
    pub disk_id: Option<String>,
    pub disk_index: Option<u32>,
    pub generation: Option<u64>,
    pub clean: Option<bool>,
    pub label: Option<String>,
    pub capacity: u64,
    pub superblock_source: Option<String>,
}

pub fn scan_paths(kind: BackendKind, paths: &[PathBuf]) -> Vec<ScannedDevice> {
    if kind == BackendKind::Host {
        return paths
            .iter()
            .map(|path| ScannedDevice {
                path: path.clone(),
                valid: false,
                error: Some("host backend is not scan-able as raw block".to_string()),
                pool_uuid: None,
                device_uuid: None,
                disk_id: None,
                disk_index: None,
                generation: None,
                clean: None,
                label: None,
                capacity: 0,
                superblock_source: None,
            })
            .collect();
    }
    paths.iter().map(|path| scan_one_path(kind, path)).collect()
}

fn guarded_single_device(
    kind: BackendKind,
    path: &PathBuf,
    write: bool,
    host_error: &str,
) -> Result<Arc<dyn StorageBackend>> {
    let inner: Arc<dyn StorageBackend> = match kind {
        BackendKind::LoopBlock => Arc::new(FileBlockBackend::open_loop(
            std::slice::from_ref(path),
            write,
        )?),
        BackendKind::RawBlock => Arc::new(FileBlockBackend::open_raw(
            std::slice::from_ref(path),
            write,
        )?),
        BackendKind::Host => {
            return Err(ArgosError::Unsupported(host_error.to_string()));
        }
    };
    Ok(Arc::new(GuardedBackend::new(inner)))
}

pub fn inspect_device(kind: BackendKind, path: PathBuf) -> Result<(RawSuperblock, RawDeviceLabel)> {
    let backend = guarded_single_device(
        kind,
        &path,
        false,
        "inspect-device is for loop/raw block backends",
    )?;
    let id = "disk-0000".to_string();
    let capacity = backend.capacity(&id)?;
    let mut sb = vec![0u8; SUPERBLOCK_SIZE];
    backend.read_at(&id, PRIMARY_SUPERBLOCK_OFFSET, &mut sb)?;
    let decode = |bytes: &[u8]| -> Result<RawSuperblock> {
        let superblock = RawSuperblock::decode(bytes)?;
        superblock.validate_device_capacity(capacity)?;
        Ok(superblock)
    };
    let superblock = match decode(&sb) {
        Ok(superblock) => superblock,
        Err(primary_err) => {
            let mut backup = vec![0u8; SUPERBLOCK_SIZE];
            let backup_offset = backup_superblock_offset_for_capacity(capacity);
            backend.read_at(&id, backup_offset, &mut backup)?;
            decode(&backup).map_err(|backup_err| {
                ArgosError::IncompatibleFormat(format!(
                    "primary superblock failed ({primary_err}); backup superblock failed ({backup_err})"
                ))
            })?
        }
    };
    let label = read_label_with_backup(&*backend, &id, &superblock)?;
    Ok((superblock, label))
}

/// Read a device label, falling back to the backup copy next to the backup
/// superblock. The primary label is refreshed on every writable open and clean
/// unmount, so a single torn 4 KiB label write must not remove an otherwise
/// healthy member from the pool.
pub(crate) fn read_label_with_backup(
    backend: &dyn StorageBackend,
    device_id: &str,
    superblock: &RawSuperblock,
) -> Result<RawDeviceLabel> {
    let mut primary = vec![0u8; DEVICE_LABEL_SIZE];
    let primary_result = backend
        .read_at(&device_id.to_string(), DEVICE_LABEL_OFFSET, &mut primary)
        .and_then(|()| RawDeviceLabel::decode(&primary))
        .and_then(|label| {
            validate_label_matches_superblock(superblock, &label)?;
            Ok(label)
        });
    match primary_result {
        Ok(label) => Ok(label),
        Err(primary_err) => {
            let mut backup = vec![0u8; DEVICE_LABEL_SIZE];
            let backup_offset = superblock.backup_superblock_offset + SUPERBLOCK_SIZE as u64;
            backend
                .read_at(&device_id.to_string(), backup_offset, &mut backup)
                .and_then(|()| RawDeviceLabel::decode(&backup))
                .and_then(|label| {
                    validate_label_matches_superblock(superblock, &label)?;
                    Ok(label)
                })
                .map_err(|backup_err| {
                    if matches!(backup_err, ArgosError::DeviceFailed { .. } | ArgosError::DeviceTimeout { .. }) {
                        return backup_err;
                    }
                    ArgosError::CorruptedMetadata(format!(
                        "primary device label failed ({primary_err}); backup label failed ({backup_err})"
                    ))
                })
        }
    }
}

fn scan_one_path(kind: BackendKind, path: &PathBuf) -> ScannedDevice {
    // Each attempt opens a fresh guarded device, since a fatal I/O error
    // fences the previous backend for its entire lifetime.
    scan_one_path_with_retry(|| scan_one_path_once(kind, path))
}

pub(crate) fn scan_one_path_with_retry(
    mut scan_once: impl FnMut() -> ScannedDevice,
) -> ScannedDevice {
    let mut last = None;
    for attempt in 0..RAW_SCAN_ATTEMPTS {
        let scanned = scan_once();
        if scanned.valid {
            return scanned;
        }
        last = Some(scanned);
        if attempt + 1 < RAW_SCAN_ATTEMPTS {
            std::thread::sleep(RAW_SCAN_RETRY_DELAY);
        }
    }
    last.expect("scan makes at least one attempt")
}

pub(crate) fn scan_one_path_once(kind: BackendKind, path: &PathBuf) -> ScannedDevice {
    let backend = guarded_single_device(kind, path, false, "scan is for loop/raw block backends");
    let Ok(backend) = backend else {
        return ScannedDevice {
            path: path.clone(),
            valid: false,
            error: Some("failed to open block path".to_string()),
            pool_uuid: None,
            device_uuid: None,
            disk_id: None,
            disk_index: None,
            generation: None,
            clean: None,
            label: None,
            capacity: 0,
            superblock_source: None,
        };
    };
    let id = "disk-0000".to_string();
    let capacity = backend.capacity(&id).unwrap_or(0);
    match read_superblock_with_backup(&*backend, &id, capacity) {
        Ok((sb, source)) => {
            let label_result = read_label_with_backup(&*backend, &id, &sb).map(|_label| ());
            if let Err(err) = label_result {
                return ScannedDevice {
                    path: path.clone(),
                    valid: false,
                    error: Some(err.to_string()),
                    pool_uuid: Some(sb.pool_uuid.to_string()),
                    device_uuid: Some(sb.device_uuid.to_string()),
                    disk_id: Some(sb.disk_id),
                    disk_index: Some(sb.disk_index),
                    generation: Some(sb.generation),
                    clean: Some(sb.clean),
                    label: Some(sb.label),
                    capacity,
                    superblock_source: Some(source.to_string()),
                };
            }
            ScannedDevice {
                path: path.clone(),
                valid: true,
                error: None,
                pool_uuid: Some(sb.pool_uuid.to_string()),
                device_uuid: Some(sb.device_uuid.to_string()),
                disk_id: Some(sb.disk_id),
                disk_index: Some(sb.disk_index),
                generation: Some(sb.generation),
                clean: Some(sb.clean),
                label: Some(sb.label),
                capacity,
                superblock_source: Some(source.to_string()),
            }
        }
        Err(err) => ScannedDevice {
            path: path.clone(),
            valid: false,
            error: Some(err.to_string()),
            pool_uuid: None,
            device_uuid: None,
            disk_id: None,
            disk_index: None,
            generation: None,
            clean: None,
            label: None,
            capacity,
            superblock_source: None,
        },
    }
}

pub(crate) fn superblock_from_path(
    kind: BackendKind,
    path: &PathBuf,
) -> Result<(RawSuperblock, &'static str)> {
    let backend = guarded_single_device(kind, path, false, "host backend has no raw superblock")?;
    let id = "disk-0000".to_string();
    let capacity = backend.capacity(&id)?;
    read_superblock_with_backup(&*backend, &id, capacity)
}

pub(crate) fn validate_label_matches_superblock(
    superblock: &RawSuperblock,
    label: &RawDeviceLabel,
) -> Result<()> {
    if superblock.pool_uuid != label.pool_uuid
        || superblock.device_uuid != label.device_uuid
        || superblock.disk_id != label.disk_id
        || superblock.disk_index != label.disk_index
    {
        return Err(ArgosError::CorruptedMetadata(
            "device label does not match raw superblock".to_string(),
        ));
    }
    Ok(())
}
