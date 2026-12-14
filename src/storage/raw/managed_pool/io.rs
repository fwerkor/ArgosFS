//! Optional physical-I/O decoration for external fault qualification.
//! Routing is changed only during exclusively owned topology transitions;
//! the router retains the actual claimed file descriptions, not reopened paths.
use super::*;
use crate::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId};
use crate::types::{DiskStatus, IoMode};
use parking_lot::RwLock;

pub(super) type Decorator = Box<dyn FnOnce(Arc<dyn StorageBackend>) -> Arc<dyn StorageBackend>>;

#[derive(Default)]
pub(super) struct PoolIo {
    decorated: Option<(Arc<Router>, Arc<dyn StorageBackend>)>,
}

struct Router(RwLock<FileBlockBackend>);

impl PoolIo {
    pub(super) fn new(backend: &FileBlockBackend, decorate: Option<Decorator>) -> Self {
        let decorated = decorate.map(|decorate| {
            let router = Arc::new(Router(RwLock::new(backend.clone())));
            let io = decorate(router.clone());
            (router, io)
        });
        Self { decorated }
    }

    pub(super) fn is_decorated(&self) -> bool {
        self.decorated.is_some()
    }

    /// Release the routed leases before a consuming operation reopens the
    /// pool. A test observer may still retain the decorator for its counters.
    pub(super) fn release(&self, backend: &FileBlockBackend) -> Result<()> {
        if let Some((router, _)) = &self.decorated {
            *router.0.write() = backend.subset_claimed(&BTreeSet::new())?;
        }
        Ok(())
    }

    /// Select the physical member set for the next synchronous phase. The
    /// normal production path has no router or extra lock.
    pub(super) fn select(&self, backend: &FileBlockBackend) -> Arc<dyn StorageBackend> {
        if let Some((router, io)) = &self.decorated {
            *router.0.write() = backend.clone();
            io.clone()
        } else {
            Arc::new(backend.clone())
        }
    }
}

impl StorageBackend for Router {
    fn backend_kind(&self) -> BackendKind {
        self.0.read().backend_kind()
    }
    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        self.0.read().list_devices()
    }
    fn read_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read().read_at(id, offset, buf)
    }
    fn read_shard_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read().read_shard_at(id, offset, buf)
    }
    fn read_metadata_shard_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read().read_metadata_shard_at(id, offset, buf)
    }
    fn read_recovery_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.0.read().read_recovery_at(id, offset, buf)
    }
    fn write_at(&self, id: &DeviceId, offset: u64, data: &[u8]) -> Result<()> {
        self.0.read().write_at(id, offset, data)
    }
    fn write_batch(&self, id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        self.0.read().write_batch(id, writes)
    }
    fn write_shard_batch(&self, id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        self.0.read().write_shard_batch(id, writes)
    }
    fn write_metadata_shard_batch(&self, id: &DeviceId, writes: &[(u64, &[u8])]) -> Result<()> {
        self.0.read().write_metadata_shard_batch(id, writes)
    }
    fn write_owned_batch(
        &self,
        id: &DeviceId,
        writes: Vec<(u64, Vec<u8>)>,
        mode: IoMode,
    ) -> Result<()> {
        self.0.read().write_owned_batch(id, writes, mode)
    }
    fn flush_device(&self, id: &DeviceId) -> Result<()> {
        self.0.read().flush_device(id)
    }
    fn flush_all(&self) -> Result<()> {
        self.0.read().flush_all()
    }
    fn drop_cache(&self, id: &DeviceId, offset: u64, length: u64) -> Result<()> {
        self.0.read().drop_cache(id, offset, length)
    }
    fn capacity(&self, id: &DeviceId) -> Result<u64> {
        self.0.read().capacity(id)
    }
    fn device_status(&self, id: &DeviceId) -> Result<DiskStatus> {
        self.0.read().device_status(id)
    }
    fn capabilities(&self) -> BackendCapabilities {
        self.0.read().capabilities()
    }
}
