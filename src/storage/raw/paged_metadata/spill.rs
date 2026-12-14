//! Small unlinked temporary-file helpers shared by exhaustive audits.
use crate::error::{ArgosError, Result};
use memmap2::MmapMut;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;

/// An anonymous temporary file. It is unlinked immediately after creation, so
/// it exists only while this handle is open and leaves nothing behind on error.
pub(crate) fn anonymous_temp_file() -> Result<File> {
    let dir = std::env::temp_dir();
    for _ in 0..32 {
        let name = format!(
            "argosfs-audit-{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let path = dir.join(name);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                if let Err(err) = std::fs::remove_file(&path) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(err.into());
                }
                return Ok(file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(ArgosError::Message(
        "could not create temporary audit file".into(),
    ))
}

/// A disk-backed bitset indexed by a dense monotonic ID.  Only touched pages
/// are resident, keeping the audit's process heap bounded on huge pools.
pub(crate) struct DiskBitset {
    _file: File,
    map: MmapMut,
}

impl DiskBitset {
    pub(crate) fn new(max_id: u64) -> Result<Self> {
        let bytes = max_id
            .checked_div(8)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| ArgosError::Invalid("audit ID bitmap overflow".into()))?;
        usize::try_from(bytes)
            .map_err(|_| ArgosError::Invalid("audit ID bitmap too large".into()))?;
        let file = anonymous_temp_file()?;
        file.set_len(bytes)?;
        let map = unsafe { MmapMut::map_mut(&file)? };
        Ok(Self { _file: file, map })
    }

    /// Set the bit and return its previous value.
    pub(crate) fn mark(&mut self, id: u64) -> Result<bool> {
        let byte = usize::try_from(id / 8)
            .map_err(|_| ArgosError::Invalid("audit ID bitmap index overflow".into()))?;
        let bit = 1u8 << (id % 8);
        let slot = self
            .map
            .get_mut(byte)
            .ok_or_else(|| ArgosError::Invalid("audit ID bitmap index out of range".into()))?;
        let previous = *slot & bit != 0;
        *slot |= bit;
        Ok(previous)
    }

    pub(crate) fn contains(&self, id: u64) -> Result<bool> {
        let byte = usize::try_from(id / 8)
            .map_err(|_| ArgosError::Invalid("audit ID bitmap index overflow".into()))?;
        let bit = 1u8 << (id % 8);
        let slot = self
            .map
            .get(byte)
            .ok_or_else(|| ArgosError::Invalid("audit ID bitmap index out of range".into()))?;
        Ok(*slot & bit != 0)
    }
}
