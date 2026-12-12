//! Sparse in-memory sector backend with a deterministic one-member torn write.
#![allow(dead_code)]
use argosfs::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId, StorageBackend};
use argosfs::storage::raw::paged_metadata::Arena;
use argosfs::{ArgosError, BackendKind, DiskStatus, Result};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const SIZE: u64 = 8 * 1024 * 1024;
const PAGE: usize = 4096;
type Pages = BTreeMap<(String, u64), Box<[u8; PAGE]>>;
pub struct Memory {
    pages: Mutex<Pages>,
    fault: Mutex<Option<(String, usize)>>,
}
impl Memory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pages: Mutex::new(BTreeMap::new()),
            fault: Mutex::new(None),
        })
    }
    pub fn arenas() -> Vec<Arena> {
        (0..3)
            .map(|i| Arena {
                disk_id: format!("disk-{i:04}"),
                offset: 0,
                length: 256 * 1024,
            })
            .collect()
    }
    pub fn write_layout() -> argosfs::storage::raw::paged_metadata::block_tree::ptr::BlockWriteLayout
    {
        argosfs::storage::raw::paged_metadata::block_tree::ptr::BlockWriteLayout {
            k: 2,
            m: 1,
            devices: (0..3).map(|i| format!("disk-{i:04}")).collect(),
            compression: argosfs::types::Compression::Lz4,
            compression_level: 0,
            digest_alg:
                argosfs::storage::raw::paged_metadata::block_tree::ptr::BlockDigestAlg::Blake3,
            key_epoch: 0,
            key: None,
        }
    }
    pub fn regions() -> Vec<argosfs::storage::raw::paged_metadata::objects::DataRegion> {
        Self::arenas()
            .into_iter()
            .map(
                |a| argosfs::storage::raw::paged_metadata::objects::DataRegion {
                    disk_id: a.disk_id,
                    start: a.length,
                    end: SIZE,
                    block_size: 4096,
                    additional: Vec::new(),
                },
            )
            .collect()
    }
    pub fn arm(&self, member: usize, after: usize) {
        *self.fault.lock().unwrap() = Some((format!("disk-{member:04}"), after));
    }
    pub fn disarm(&self) {
        *self.fault.lock().unwrap() = None;
    }
    fn transfer(&self, id: &str, offset: u64, data: &[u8]) {
        let mut pages = self.pages.lock().unwrap();
        let mut pos = 0;
        while pos < data.len() {
            let at = offset + pos as u64;
            let start = (at % PAGE as u64) as usize;
            let n = (PAGE - start).min(data.len() - pos);
            let page = pages
                .entry((id.to_owned(), at / PAGE as u64))
                .or_insert_with(|| Box::new([0; PAGE]));
            page[start..start + n].copy_from_slice(&data[pos..pos + n]);
            pos += n;
        }
    }
    fn range(offset: u64, len: usize) -> Result<()> {
        if offset.checked_add(len as u64).is_none_or(|end| end > SIZE) {
            return Err(ArgosError::Invalid("fuzz backend out of range".into()));
        }
        Ok(())
    }
}
impl StorageBackend for Memory {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::LoopBlock
    }
    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        Ok(Self::arenas()
            .into_iter()
            .map(|a| BackendDeviceInfo {
                path: PathBuf::from(&a.disk_id),
                device_id: a.disk_id,
                capacity: SIZE,
                status: DiskStatus::Online,
            })
            .collect())
    }
    fn read_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        Self::range(offset, buf.len())?;
        let pages = self.pages.lock().unwrap();
        let mut pos = 0;
        while pos < buf.len() {
            let at = offset + pos as u64;
            let start = (at % PAGE as u64) as usize;
            let n = (PAGE - start).min(buf.len() - pos);
            if let Some(page) = pages.get(&(id.clone(), at / PAGE as u64)) {
                buf[pos..pos + n].copy_from_slice(&page[start..start + n]);
            } else {
                buf[pos..pos + n].fill(0);
            }
            pos += n;
        }
        Ok(())
    }
    fn write_at(&self, id: &DeviceId, offset: u64, data: &[u8]) -> Result<()> {
        Self::range(offset, data.len())?;
        let fail = {
            let mut f = self.fault.lock().unwrap();
            if let Some((disk, left)) = f.as_mut() {
                if disk == id {
                    if *left == 0 {
                        true
                    } else {
                        *left -= 1;
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        };
        if fail {
            self.transfer(id, offset, &data[..data.len() / 2]);
            return Err(ArgosError::DeviceFailed {
                disk_id: id.clone(),
                reason: "torn write".into(),
            });
        }
        self.transfer(id, offset, data);
        Ok(())
    }
    fn flush_device(&self, _: &DeviceId) -> Result<()> {
        Ok(())
    }
    fn flush_all(&self) -> Result<()> {
        Ok(())
    }
    fn capacity(&self, _: &DeviceId) -> Result<u64> {
        Ok(SIZE)
    }
    fn device_status(&self, _: &DeviceId) -> Result<DiskStatus> {
        Ok(DiskStatus::Online)
    }
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            direct_io: false,
            fallocate: false,
            discard: false,
        }
    }
}
