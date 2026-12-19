use super::*;
use crate::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId, FileBlockBackend};

use crate::storage::raw::paged_metadata::block_tree::ptr::{BlockDigestAlg, BlockWriteLayout};
use crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE;
use crate::storage::raw::paged_metadata::objects::DataRegion;
use crate::types::{BackendKind, Compression, DiskStatus};
use parking_lot::Mutex;
use std::fs::File;

pub(super) const POOL: [u8; 16] = [17; 16];

pub(super) fn default_write_layout(arenas: &[Arena]) -> BlockWriteLayout {
    let n = arenas.len().max(1);
    let m = n / 2;
    BlockWriteLayout {
        k: n - m,
        m,
        devices: arenas.iter().map(|a| a.disk_id.clone()).collect(),
        compression: Compression::Lz4,
        compression_level: 0,
        digest_alg: BlockDigestAlg::Blake3,
        key_epoch: 0,
        key: None,
    }
}

pub(super) fn seed_region_changes(backend: &dyn StorageBackend, arenas: &[Arena]) -> TypedChanges {
    let mut changes = TypedChanges::new();
    for arena in arenas {
        let cap = backend.capacity(&arena.disk_id).unwrap();
        let start = arena.offset + arena.length;
        let region = DataRegion {
            disk_id: arena.disk_id.clone(),
            start,
            end: cap,
            block_size: 4096,
            additional: Vec::new(),
        };
        for (key, value) in
            crate::storage::raw::paged_metadata::block_tree::metaslab::region_seed(&region).unwrap()
        {
            changes.insert(key, Some(value));
        }
    }
    changes
}

pub(super) fn fixture(
    count: usize,
    pages: u64,
) -> (tempfile::TempDir, Arc<dyn StorageBackend>, Vec<Arena>) {
    let dir = tempfile::tempdir().unwrap();
    let data_bytes = (pages * PAGE_SIZE as u64).max(8 * 1024 * 1024);
    let total = ROOT_RING_SIZE + data_bytes;
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = dir.path().join(format!("{i}.img"));
            File::create(&path).unwrap().set_len(total).unwrap();
            path
        })
        .collect();
    let arenas = (0..count)
        .map(|i| Arena {
            disk_id: format!("disk-{i:04}"),
            offset: 0,
            length: ROOT_RING_SIZE,
        })
        .collect();
    let backend = Arc::new(FileBlockBackend::open_loop(&paths, true).unwrap());
    (dir, backend, arenas)
}

pub(super) fn format_tree(
    backend: Arc<dyn StorageBackend>,
    pool: [u8; 16],
    arenas: Vec<Arena>,
) -> Result<TypedMetadata> {
    let layout = default_write_layout(&arenas);
    TypedMetadata::format(backend, pool, arenas, layout)
}

pub(super) fn format_standalone(
    backend: Arc<dyn StorageBackend>,
    pool: [u8; 16],
    arenas: Vec<Arena>,
) -> Result<TypedMetadata> {
    let seed = seed_region_changes(&*backend, &arenas);
    let mut tree = format_tree(backend, pool, arenas)?;
    tree.commit(&seed)?;
    Ok(tree)
}

pub(super) fn open_tree(
    backend: Arc<dyn StorageBackend>,
    pool: [u8; 16],
    arenas: Vec<Arena>,
) -> Result<TypedMetadata> {
    let layout = default_write_layout(&arenas);
    TypedMetadata::open(backend, pool, arenas, 0, layout)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Body,
    Root,
    Certificate,
}

pub(crate) struct FaultBackend {
    inner: Arc<dyn StorageBackend>,
    root_base: Mutex<u64>,
    failures: Mutex<BTreeMap<String, Phase>>,
    offline: Mutex<BTreeSet<String>>,
    errno_offline: Mutex<BTreeSet<String>>,
    payload_outage: Mutex<Option<(String, u64)>>,
    reads: Mutex<BTreeMap<(String, u64), usize>>,
    read_calls: std::sync::atomic::AtomicUsize,
    flush_calls: std::sync::atomic::AtomicUsize,
    write_bytes: std::sync::atomic::AtomicUsize,
    root_gate: Mutex<Option<PhaseGate>>,
}

struct PhaseGate {
    disk: String,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl FaultBackend {
    pub(crate) fn new(inner: Arc<dyn StorageBackend>) -> Self {
        Self {
            inner,
            root_base: Mutex::new(0),
            failures: Mutex::new(BTreeMap::new()),
            offline: Mutex::new(BTreeSet::new()),
            errno_offline: Mutex::new(BTreeSet::new()),
            payload_outage: Mutex::new(None),
            reads: Mutex::new(BTreeMap::new()),
            read_calls: std::sync::atomic::AtomicUsize::new(0),
            flush_calls: std::sync::atomic::AtomicUsize::new(0),
            write_bytes: std::sync::atomic::AtomicUsize::new(0),
            root_gate: Mutex::new(None),
        }
    }
    pub(crate) fn gate_root_write(
        &self,
        disk: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *self.root_gate.lock() = Some(PhaseGate {
            disk: disk.into(),
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }
    pub(crate) fn write_bytes(&self) -> usize {
        self.write_bytes.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(crate) fn reset_write_bytes(&self) {
        self.write_bytes
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
    pub(crate) fn set_errno_offline(&self, disk: &str, offline: bool) {
        if offline {
            self.errno_offline.lock().insert(disk.into());
        } else {
            self.errno_offline.lock().remove(disk);
        }
    }
    pub(crate) fn set_root_failure_at(&self, disk: &str, base: u64, fail: bool) {
        *self.root_base.lock() = base;
        if fail {
            self.failures.lock().insert(disk.into(), Phase::Root);
        } else {
            self.failures.lock().remove(disk);
        }
    }
    fn check(&self, disk: &str) -> Result<()> {
        if self.errno_offline.lock().contains(disk) {
            return Err(ArgosError::Io(std::io::Error::from_raw_os_error(libc::EIO)));
        }
        if self.offline.lock().contains(disk) {
            return Err(ArgosError::MissingDevice(disk.into()));
        }
        Ok(())
    }
}

impl StorageBackend for FaultBackend {
    fn backend_kind(&self) -> BackendKind {
        self.inner.backend_kind()
    }
    fn list_devices(&self) -> Result<Vec<BackendDeviceInfo>> {
        self.inner.list_devices()
    }
    fn read_at(&self, id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.check(id)?;
        self.read_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut reads = self.reads.lock();
        for page in 0..buf.len().div_ceil(PAGE_SIZE) {
            *reads
                .entry((id.clone(), offset + (page * PAGE_SIZE) as u64))
                .or_default() += 1;
        }
        drop(reads);
        self.inner.read_at(id, offset, buf)
    }
    fn write_at(&self, id: &DeviceId, offset: u64, data: &[u8]) -> Result<()> {
        self.check(id)?;
        self.write_bytes
            .fetch_add(data.len(), std::sync::atomic::Ordering::Relaxed);
        if self
            .payload_outage
            .lock()
            .as_ref()
            .is_some_and(|(disk, start)| disk == id && offset >= *start)
        {
            return Err(ArgosError::DeviceFailed {
                disk_id: id.clone(),
                reason: "injected payload member outage".into(),
            });
        }
        let base = *self.root_base.lock();
        let phase = match offset.checked_sub(base) {
            Some(rel) if rel < 128 * 1024 => Phase::Root,
            Some(rel) if rel < ROOT_RING_SIZE => Phase::Certificate,
            _ => Phase::Body,
        };
        let gate = {
            let mut gate = self.root_gate.lock();
            if gate
                .as_ref()
                .is_some_and(|gate| phase == Phase::Root && gate.disk == *id)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.recv();
        }
        if self.failures.lock().get(id) == Some(&phase) {
            self.inner.write_at(id, offset, &data[..data.len() / 2])?;
            self.inner.flush_device(id)?;
            return Err(ArgosError::Io(std::io::Error::from_raw_os_error(libc::EIO)));
        }
        self.inner.write_at(id, offset, data)
    }
    fn flush_device(&self, id: &DeviceId) -> Result<()> {
        self.check(id)?;
        self.flush_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.flush_device(id)
    }
    fn flush_all(&self) -> Result<()> {
        self.inner.flush_all()
    }
    fn capacity(&self, id: &DeviceId) -> Result<u64> {
        self.check(id)?;
        self.inner.capacity(id)
    }
    fn device_status(&self, id: &DeviceId) -> Result<DiskStatus> {
        self.inner.device_status(id)
    }
    fn capabilities(&self) -> BackendCapabilities {
        self.inner.capabilities()
    }
}

#[test]
fn torn_body_and_minority_root_preserve_previous_quorum() {
    let (_dir, backend, arenas) = fixture(3, 1024);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
    let k1 = TypedKey::new(2, b"k1").unwrap();
    tree.commit(&BTreeMap::from([(k1.clone(), Some(b"old".to_vec()))]))
        .unwrap();
    let tx_before = tree.txid();
    let change = BTreeMap::from([(k1.clone(), Some(b"new".to_vec()))]);
    for phase in [Phase::Body, Phase::Root] {
        *faults.failures.lock() =
            BTreeMap::from([("disk-0001".into(), phase), ("disk-0002".into(), phase)]);
        let err = tree.commit(&change).unwrap_err();
        match phase {
            Phase::Body => assert!(
                matches!(
                    err,
                    ArgosError::QuorumUnavailable { .. } | ArgosError::Io(_)
                ),
                "unexpected body error: {err:?}"
            ),
            Phase::Root => {
                assert!(matches!(err, ArgosError::IndeterminateCommit(_)));
                assert!(tree.commit(&change).is_err());
            }
            _ => unreachable!(),
        }
        faults.failures.lock().clear();
        drop(tree);
        tree = open_tree(faults.clone(), POOL, arenas.clone()).unwrap();
        assert_eq!(tree.txid(), tx_before);
        assert_eq!(tree.get(k1.clone()).unwrap(), Some(b"old".to_vec()));
    }
    let committed = tree.commit(&change).unwrap();
    assert_eq!(committed.txid, tx_before + 1);
    assert_eq!(tree.get(k1).unwrap(), Some(b"new".to_vec()));
}

#[test]
fn an_ambiguous_root_keeps_the_member_for_the_next_barrier() {
    let (_dir, backend, arenas) = fixture(3, 1024);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
    let key = TypedKey::new(2, b"ambiguous").unwrap();
    tree.commit(&BTreeMap::from([(key.clone(), Some(b"old".to_vec()))]))
        .unwrap();

    // One member's root write reaches the device but the acknowledgement is
    // lost. The commit still has a quorum, so it must not drop that member
    // from the configured set: the next barrier has to be able to repair it.
    *faults.failures.lock() = BTreeMap::from([("disk-0002".into(), Phase::Root)]);
    let committed = tree
        .commit(&BTreeMap::from([(key.clone(), Some(b"new".to_vec()))]))
        .unwrap();
    assert_eq!(committed.txid, 3);
    assert_eq!(tree.block_tree().present_members(), 3);
    assert_eq!(tree.replica_health().certified, 2);

    faults.failures.lock().clear();
    tree.confirm_all(3).unwrap();
    assert_eq!(tree.replica_health().certified, 3);
    assert_eq!(tree.get(key).unwrap(), Some(b"new".to_vec()));
}

#[test]
fn sampled_payload_verification_flushes_each_device_and_checks_first_extent() {
    use std::sync::atomic::Ordering;
    let (_dir, backend, arenas) = fixture(1, 32);
    let disk = &arenas[0].disk_id;
    let fault = FaultBackend::new(backend);
    let data = vec![17; PAGE_SIZE];
    let bad = vec![18; PAGE_SIZE];
    fault.write_at(disk, 0, &data).unwrap();
    fault.write_at(disk, PAGE_SIZE as u64, &bad).unwrap();
    let batch = [
        (0, PAGE_SIZE as u64, data.as_slice()),
        (PAGE_SIZE as u64, PAGE_SIZE as u64, data.as_slice()),
    ];
    // The first extent is sampled; the second is deliberately not sampled.
    payload::verify_batch_sampled(&fault, disk, &batch, 16).unwrap();
    assert_eq!(fault.flush_calls.load(Ordering::Relaxed), 1);
    assert_eq!(fault.read_calls.load(Ordering::Relaxed), 1);
    fault.write_at(disk, 0, &bad).unwrap();
    assert!(matches!(
        payload::verify_batch_sampled(&fault, disk, &batch, 16),
        Err(ArgosError::Checksum(_))
    ));
    assert_eq!(fault.flush_calls.load(Ordering::Relaxed), 2);
}

#[test]
fn prepared_quorum_recovers_after_certificate_failure() {
    let (_dir, backend, arenas) = fixture(3, 1024);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas.clone()).unwrap();
    let k1 = TypedKey::new(2, b"k1").unwrap();
    tree.commit(&BTreeMap::from([(k1.clone(), Some(b"first".to_vec()))]))
        .unwrap();
    let tx_first = tree.txid();
    *faults.failures.lock() = BTreeMap::from([
        ("disk-0001".into(), Phase::Certificate),
        ("disk-0002".into(), Phase::Certificate),
    ]);
    let err = tree
        .commit(&BTreeMap::from([(k1.clone(), Some(b"second".to_vec()))]))
        .unwrap_err();
    assert!(matches!(err, ArgosError::IndeterminateCommit(_)));
    faults.failures.lock().clear();
    drop(tree);
    let tree = open_tree(faults, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), tx_first + 1);
    assert_eq!(tree.get(k1).unwrap(), Some(b"second".to_vec()));
}

#[path = "tree_tests.rs"]
mod tree_tests;

#[path = "snapshot_tests.rs"]
mod snapshot_tests;

#[path = "object_tests.rs"]
mod object_tests;

#[path = "managed_object_tests.rs"]
mod managed_object_tests;

#[path = "conversion_tests.rs"]
mod conversion_tests;

#[test]
fn empty_ranges_stay_empty_during_async_publication() {
    let (_dir, backend, arenas) = fixture(1, 4096);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = format_standalone(faults.clone(), POOL, arenas).unwrap();
    tree.set_deferred(true).unwrap();
    let (entered, release) = faults.gate_root_write("disk-0000");
    let key = TypedKey::new(2, b"key").unwrap();
    tree.commit_foreground(BTreeMap::from([(key.clone(), Some(vec![1]))]))
        .unwrap();
    tree.flush_pending_async().unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    for order in [ScanOrder::Ascending, ScanOrder::Descending] {
        let mut window = ScanWindow {
            start: Bound::Excluded(key.clone()),
            end: Bound::Excluded(key.clone()),
            max_records: 1,
            max_bytes: 10000,
            order,
        };
        for start in [key.clone(), TypedKey::new(2, b"later").unwrap()] {
            window.start = Bound::Excluded(start);
            let page = tree.scan(&window).unwrap();
            assert!(page.records.is_empty() && !page.more);
        }
        window.start = Bound::Included(key.clone());
        window.end = Bound::Included(key.clone());
        assert_eq!(
            tree.scan(&window).unwrap().records,
            vec![(key.clone(), vec![1])]
        );
    }
    release.send(()).unwrap();
    tree.flush_pending().unwrap();
}
