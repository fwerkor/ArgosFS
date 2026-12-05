use super::*;
use crate::backend::{BackendCapabilities, BackendDeviceInfo, DeviceId, FileBlockBackend};
use crate::types::{BackendKind, DiskStatus};
use parking_lot::Mutex;
use std::fs::File;

fn fixture(count: usize, pages: u64) -> (tempfile::TempDir, Arc<dyn StorageBackend>, Vec<Arena>) {
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<_> = (0..count)
        .map(|i| {
            let path = dir.path().join(format!("{i}.img"));
            File::create(&path)
                .unwrap()
                .set_len(pages * PAGE_SIZE as u64)
                .unwrap();
            path
        })
        .collect();
    let arenas = (0..count)
        .map(|i| Arena {
            disk_id: format!("disk-{i:04}"),
            offset: 0,
            length: pages * PAGE_SIZE as u64,
        })
        .collect();
    let backend = Arc::new(FileBlockBackend::open_loop(&paths, true).unwrap());
    (dir, backend, arenas)
}

const POOL: [u8; 16] = [17; 16];

#[test]
fn packed_tree_large_namespace_changes_only_one_path() {
    let (_dir, backend, arenas) = fixture(1, 16_384);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let mut expected = BTreeMap::new();
    let mut changes = Changes::new();
    for key in 0..50_000 {
        let bytes = vec![(key % 251) as u8; 128];
        changes.insert(key, Some(bytes.clone()));
        expected.insert(key, bytes);
    }
    let initial = tree.commit(&changes).unwrap();
    let initial_pages = initial.members["disk-0000"].pages_written;
    assert!(initial_pages > 1_000);
    assert_eq!(tree.get(49_999).unwrap(), expected.get(&49_999).cloned());
    let updated = vec![99; 128];
    let report = tree
        .commit(&BTreeMap::from([(25_000, Some(updated.clone()))]))
        .unwrap();
    let io = report.members["disk-0000"];
    eprintln!(
        "50k records: initial {initial_pages} pages, edit {} reads, {} writes",
        io.pages_read, io.pages_written
    );
    assert!(io.pages_read <= 18 && io.pages_written <= 8);
    expected.insert(25_000, updated);
    drop(tree);
    let mut tree = PagedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), 2);
    assert_eq!(tree.root_hash(), report.root_hash);
    assert_eq!(tree.records().unwrap(), expected);
    let changes = BTreeMap::from([(0, None), (49_999, None), (u64::MAX, Some(vec![7; 20_000]))]);
    tree.commit(&changes).unwrap();
    assert_eq!(tree.get(0).unwrap(), None);
    assert_eq!(tree.get(49_999).unwrap(), None);
    assert_eq!(tree.get(u64::MAX).unwrap(), Some(vec![7; 20_000]));
}

#[test]
fn page_reclamation_survives_repeated_updates_deletes_and_reopen() {
    let (_dir, backend, arenas) = fixture(1, 96);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let mut expected = BTreeMap::new();
    let mut rng = 0x123456789abcdefu64;
    for round in 0..160 {
        let mut changes = Changes::new();
        for _ in 0..5 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let key = (rng >> 32) % 80;
            let value = if rng.is_multiple_of(4) {
                None
            } else {
                Some(vec![
                    round as u8;
                    if rng.is_multiple_of(11) { 4400 } else { 96 }
                ])
            };
            changes.insert(key, value);
        }
        for (key, value) in &changes {
            match value {
                Some(value) => {
                    expected.insert(*key, value.clone());
                }
                None => {
                    expected.remove(key);
                }
            }
        }
        tree.commit(&changes).unwrap();
        if round % 13 == 0 {
            drop(tree);
            tree = PagedMetadata::open(backend.clone(), POOL, arenas.clone()).unwrap();
            assert_eq!(tree.records().unwrap(), expected);
        }
    }
    assert_eq!(tree.records().unwrap(), expected);
    tree.commit(&expected.keys().map(|key| (*key, None)).collect())
        .unwrap();
    assert!(tree.records().unwrap().is_empty());
    // Reclaim the previous root as well, then allocate a new large value.
    tree.commit(&Changes::new()).unwrap();
    tree.commit(&BTreeMap::from([(7, Some(vec![1; 128 * 1024]))]))
        .unwrap();
    assert_eq!(tree.get(7).unwrap(), Some(vec![1; 128 * 1024]));
}

#[test]
fn allocation_failure_is_atomic_and_membership_is_bound_to_roots() {
    let (_dir, backend, arenas) = fixture(3, 24);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&BTreeMap::from([(1, Some(b"old".to_vec()))]))
        .unwrap();
    assert!(tree
        .commit(&BTreeMap::from([(2, Some(vec![1; 256 * 1024]))]))
        .is_err());
    assert_eq!(tree.txid(), 1);
    assert_eq!(tree.get(1).unwrap(), Some(b"old".to_vec()));
    assert_eq!(tree.get(2).unwrap(), None);
    drop(tree);
    assert!(PagedMetadata::open(backend.clone(), POOL, arenas[..1].to_vec()).is_err());
    assert!(PagedMetadata::open(backend.clone(), [18; 16], arenas.clone()).is_err());
    assert!(PagedMetadata::format(backend.clone(), POOL, arenas.clone()).is_err());
    let tree = PagedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), 1);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Body,
    Root,
    Certificate,
}

pub(crate) struct FaultBackend {
    inner: Arc<dyn StorageBackend>,
    failures: Mutex<BTreeMap<String, Phase>>,
    offline: Mutex<BTreeSet<String>>,
    errno_offline: Mutex<BTreeSet<String>>,
    payload_outage: Mutex<Option<(String, u64)>>,
    reads: Mutex<BTreeMap<(String, u64), usize>>,
    read_calls: std::sync::atomic::AtomicUsize,
    flush_calls: std::sync::atomic::AtomicUsize,
    write_bytes: std::sync::atomic::AtomicUsize,
}

impl FaultBackend {
    pub(crate) fn new(inner: Arc<dyn StorageBackend>) -> Self {
        Self {
            inner,
            failures: Mutex::new(BTreeMap::new()),
            offline: Mutex::new(BTreeSet::new()),
            errno_offline: Mutex::new(BTreeSet::new()),
            payload_outage: Mutex::new(None),
            reads: Mutex::new(BTreeMap::new()),
            read_calls: std::sync::atomic::AtomicUsize::new(0),
            flush_calls: std::sync::atomic::AtomicUsize::new(0),
            write_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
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
        let phase = match offset / PAGE_SIZE as u64 {
            0..=1 => Phase::Root,
            2..=3 => Phase::Certificate,
            _ => Phase::Body,
        };
        if self.failures.lock().get(id) == Some(&phase) {
            // Simulate a torn 4 KiB publication or body write, persisted
            // before the failure is reported to the writer.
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
    let (_dir, backend, arenas) = fixture(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = PagedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&BTreeMap::from([(1, Some(b"old".to_vec()))]))
        .unwrap();
    let change = BTreeMap::from([(1, Some(b"new".to_vec()))]);
    for phase in [Phase::Body, Phase::Root] {
        *faults.failures.lock() =
            BTreeMap::from([("disk-0001".into(), phase), ("disk-0002".into(), phase)]);
        let err = tree.commit(&change).unwrap_err();
        match phase {
            Phase::Body => assert!(matches!(err, ArgosError::QuorumUnavailable { .. })),
            Phase::Root => {
                assert!(matches!(err, ArgosError::IndeterminateCommit(_)));
                assert!(tree.commit(&change).is_err());
            }
            _ => unreachable!(),
        }
        faults.failures.lock().clear();
        drop(tree);
        tree = PagedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
        assert_eq!(tree.txid(), 1);
        assert_eq!(tree.get(1).unwrap(), Some(b"old".to_vec()));
    }
    let committed = tree.commit(&change).unwrap();
    assert_eq!(committed.txid, 2);
    assert_eq!(tree.get(1).unwrap(), Some(b"new".to_vec()));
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
fn certified_body_and_allocator_share_one_durability_barrier() {
    use std::sync::atomic::Ordering;
    let (_dir, backend, arenas) = fixture(1, 1024);
    let fault = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(fault.clone(), POOL, arenas.clone()).unwrap();
    let key = TypedKey::new(1, b"body").unwrap();
    fault.flush_calls.store(0, Ordering::Relaxed);
    tree.commit(&BTreeMap::from([(key.clone(), Some(vec![17; 9000]))]))
        .unwrap();
    assert_eq!(
        fault.flush_calls.load(Ordering::Relaxed),
        3,
        "body + root + certificate"
    );
    drop(tree);
    let tree = TypedMetadata::open(fault, POOL, arenas).unwrap();
    assert_eq!(tree.get(key).unwrap(), Some(vec![17; 9000]));
    assert!(tree.audit_allocators().values().all(Result::is_ok));
}

#[test]
fn confirmed_paired_generation_does_not_rewrite_certificates() {
    use std::sync::atomic::Ordering;
    let (_dir, backend, arenas) = fixture(3, 1024);
    let fault = Arc::new(FaultBackend::new(backend));
    let mut tree = TypedMetadata::format(fault.clone(), POOL, arenas).unwrap();
    let key = TypedKey::new(1, b"data").unwrap();
    tree.commit(&BTreeMap::from([(key.clone(), Some(vec![7; 64]))]))
        .unwrap();
    let reads = fault.read_calls.load(Ordering::Relaxed);
    tree.confirm_all(3).unwrap();
    assert_eq!(fault.read_calls.load(Ordering::Relaxed), reads);
    assert_eq!(tree.get(key).unwrap(), Some(vec![7; 64]));
}

#[test]
fn prepared_quorum_recovers_after_certificate_failure() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = PagedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    *faults.failures.lock() = BTreeMap::from([
        ("disk-0001".into(), Phase::Certificate),
        ("disk-0002".into(), Phase::Certificate),
    ]);
    assert!(matches!(
        tree.commit(&BTreeMap::from([(1, Some(b"new".to_vec()))])),
        Err(ArgosError::IndeterminateCommit(_))
    ));
    faults.failures.lock().clear();
    drop(tree);
    let tree = PagedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), 1);
    assert_eq!(tree.get(1).unwrap(), Some(b"new".to_vec()));
}

#[test]
fn certificate_prevents_rollback_after_losing_a_commit_voter() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = PagedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    faults
        .failures
        .lock()
        .insert("disk-0002".into(), Phase::Body);
    tree.commit(&BTreeMap::from([(1, Some(b"acknowledged".to_vec()))]))
        .unwrap();
    drop(tree);
    faults.failures.lock().clear();
    faults.offline.lock().insert("disk-0000".into());
    let mut tree = PagedMetadata::open(faults.clone(), POOL, arenas.clone()).unwrap();
    assert_eq!(tree.txid(), 1);
    assert_eq!(tree.get(1).unwrap(), Some(b"acknowledged".to_vec()));
    // Recovery knows the new root is authoritative, but cannot mutate
    // until the stale available member has been repaired.
    assert!(matches!(
        tree.commit(&BTreeMap::from([(2, Some(vec![1]))])),
        Err(ArgosError::QuorumUnavailable { .. })
    ));
    let repaired = tree.repair_stale().unwrap();
    assert!(repaired["disk-0002"].is_ok());
    tree.commit(&BTreeMap::from([(2, Some(vec![1]))])).unwrap();
    assert_eq!(tree.txid(), 2);
    assert_eq!(tree.get(2).unwrap(), Some(vec![1]));
    drop(tree);
    faults.offline.lock().clear();
    let tree = PagedMetadata::open(faults, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), 2);
    assert_eq!(tree.get(1).unwrap(), Some(b"acknowledged".to_vec()));
}

#[test]
fn corrupt_page_is_not_a_quorum_vote() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&BTreeMap::from([(1, Some(vec![1; 10_000]))]))
        .unwrap();
    let member = &tree.members[0];
    let slot = member.root_slot(tree.current).unwrap();
    let page = member.roots[slot].unwrap().tree.unwrap().page;
    drop(tree);
    backend
        .write_at(&arenas[0].disk_id, page * PAGE_SIZE as u64 + 20, &[0xff])
        .unwrap();
    backend.flush_device(&arenas[0].disk_id).unwrap();
    let tree = PagedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(tree.txid(), 1);
    assert_eq!(tree.get(1).unwrap(), Some(vec![1; 10_000]));
}

#[test]
#[ignore = "large-scale explicit metadata-page regression"]
fn two_hundred_ninety_four_thousand_records_stay_path_bounded() {
    let (_dir, backend, arenas) = fixture(1, 32_768);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    let changes = (1..=294_000)
        .map(|key| (key, Some(vec![(key % 251) as u8; 128])))
        .collect();
    let start = std::time::Instant::now();
    let initial = tree.commit(&changes).unwrap();
    let build = start.elapsed();
    let start = std::time::Instant::now();
    let edit = tree
        .commit(&Changes::from([(147_000, Some(vec![2; 128]))]))
        .unwrap();
    let elapsed = start.elapsed();
    let io = edit.members["disk-0000"];
    eprintln!(
        "294k records: initial {} pages ({build:?}), edit {} reads, {} writes ({elapsed:?})",
        initial.members["disk-0000"].pages_written, io.pages_read, io.pages_written
    );
    assert!(io.pages_read <= 18 && io.pages_written <= 8);
    drop(tree);
    let recovered = PagedMetadata::open(backend, POOL, arenas).unwrap();
    assert_eq!(recovered.txid(), 2);
    assert_eq!(recovered.get(147_000).unwrap(), Some(vec![2; 128]));
    assert_eq!(
        recovered.get(294_000).unwrap(),
        Some(vec![(294_000 % 251) as u8; 128])
    );
}

#[test]
fn known_certified_root_without_intact_pages_must_not_roll_back() {
    let (_dir, backend, arenas) = fixture(3, 128);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&Changes::from([(1, Some(b"old".to_vec()))]))
        .unwrap();
    tree.commit(&Changes::from([(1, Some(b"acknowledged".to_vec()))]))
        .unwrap();
    for member in &tree.members {
        let slot = member.root_slot(tree.current).unwrap();
        let page = member.roots[slot].unwrap().tree.unwrap().page;
        backend
            .write_at(&member.arena.disk_id, page * PAGE_SIZE as u64 + 20, &[0xff])
            .unwrap();
        backend.flush_device(&member.arena.disk_id).unwrap();
    }
    drop(tree);
    assert!(matches!(
        PagedMetadata::open(backend, POOL, arenas),
        Err(ArgosError::CorruptedMetadata(message)) if message.contains("refusing rollback")
    ));
}

#[test]
fn copied_member_bytes_do_not_vote_as_a_second_device() {
    let (_dir, backend, arenas) = fixture(3, 64);
    let mut tree = PagedMetadata::format(backend.clone(), POOL, arenas.clone()).unwrap();
    tree.commit(&Changes::from([(1, Some(b"committed".to_vec()))]))
        .unwrap();
    drop(tree);
    let mut bytes = vec![0; arenas[0].length as usize];
    backend.read_at(&arenas[0].disk_id, 0, &mut bytes).unwrap();
    backend.write_at(&arenas[1].disk_id, 0, &bytes).unwrap();
    backend.flush_device(&arenas[1].disk_id).unwrap();
    let faults = Arc::new(FaultBackend::new(backend));
    faults.offline.lock().insert("disk-0002".into());
    assert!(matches!(
        PagedMetadata::open(faults, POOL, arenas),
        Err(ArgosError::QuorumUnavailable { .. })
    ));
}

#[test]
fn cold_open_reads_shared_cow_pages_only_once_per_member() {
    let (_dir, backend, arenas) = fixture(3, 4096);
    let faults = Arc::new(FaultBackend::new(backend));
    let mut tree = PagedMetadata::format(faults.clone(), POOL, arenas.clone()).unwrap();
    let changes = (0..4096)
        .map(|i| {
            (
                i,
                Some(vec![(i % 251) as u8; if i % 113 == 0 { 9000 } else { 128 }]),
            )
        })
        .collect();
    tree.commit(&changes).unwrap();
    tree.commit(&BTreeMap::from([(100, Some(b"changed".to_vec()))]))
        .unwrap();
    drop(tree);
    faults.reads.lock().clear();
    faults
        .read_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    let tree = PagedMetadata::open(faults.clone(), POOL, arenas).unwrap();
    {
        let reads = faults.reads.lock();
        assert!(reads.len() > 600, "exercise a substantial shared graph");
        let calls = faults.read_calls.load(std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "cold recovery: {} unique pages, {calls} read requests",
            reads.len()
        );
        assert!(
            calls < reads.len() * 3 / 4,
            "adjacent page reads were not coalesced"
        );
        assert!(
            reads.values().all(|&n| n == 1),
            "cold open reread an authenticated page"
        );
    }
    assert_eq!(tree.get(100).unwrap(), Some(b"changed".to_vec()));
    assert_eq!(tree.get(113).unwrap().unwrap().len(), 9000);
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
fn arena_exhaustion_is_capacity_not_a_lost_quorum() {
    let (_dir, backend, arenas) = fixture(3, 64);
    let mut tree = PagedMetadata::format(backend, POOL, arenas).unwrap();
    let value = vec![0x5a; 1_500];
    let mut key = 0;
    let err = loop {
        match tree.commit(&BTreeMap::from([(key, Some(value.clone()))])) {
            Ok(_) => key += 1,
            Err(err) => break err,
        }
        assert!(key < 10_000, "arena unexpectedly large");
    };
    assert!(matches!(err, ArgosError::DiskFull { .. }), "{err:?}");
    assert_eq!(err.errno(), libc::ENOSPC);
    let health = tree.replica_health();
    assert!(!health.fenced);
    assert_eq!(health.last_failure_stage, Some("prepare"));
    assert_eq!(health.last_member_errors.len(), 3);
    assert_eq!(health.current, health.configured);
    assert!(
        tree.test_live_pages()[0].2 > 0,
        "no pages left for reclamation"
    );
    // A deletion transaction may use the reclamation reserve, and enough
    // reclaimed records make ordinary insertions possible again.
    for reclaimed in 0..8 {
        tree.commit(&BTreeMap::from([(reclaimed, None)])).unwrap();
    }
    tree.commit(&BTreeMap::from([(key, Some(value))])).unwrap();
    let health = tree.replica_health();
    assert_eq!(health.certified, health.configured);
    assert!(health.last_member_errors.is_empty());
}

/// When only a minority of members still has arena space, the commit cannot
/// reach quorum. That is still local capacity exhaustion and must report
/// ENOSPC rather than a lost metadata quorum (which fences the mount). The
/// full members must remain reclaimable once records are deleted.
#[test]
fn partial_capacity_exhaustion_is_capacity_not_quorum_loss() {
    let dir = tempfile::tempdir().unwrap();
    let pages = [64u64, 64, 4096];
    let paths = pages
        .iter()
        .enumerate()
        .map(|(index, pages)| {
            let path = dir.path().join(format!("{index}.img"));
            File::create(&path)
                .unwrap()
                .set_len(pages * PAGE_SIZE as u64)
                .unwrap();
            path
        })
        .collect::<Vec<_>>();
    let arenas = pages
        .iter()
        .enumerate()
        .map(|(index, pages)| Arena {
            disk_id: format!("disk-{index:04}"),
            offset: 0,
            length: pages * PAGE_SIZE as u64,
        })
        .collect::<Vec<_>>();
    let backend = Arc::new(FileBlockBackend::open_loop(&paths, true).unwrap());
    let mut tree = PagedMetadata::format(backend, POOL, arenas).unwrap();
    let value = vec![0x5a; 1_500];
    let mut key = 0;
    let err = loop {
        match tree.commit(&BTreeMap::from([(key, Some(value.clone()))])) {
            Ok(_) => key += 1,
            Err(err) => break err,
        }
        assert!(key < 10_000, "arena unexpectedly large");
    };
    assert!(matches!(err, ArgosError::DiskFull { .. }), "{err:?}");
    assert_eq!(err.errno(), libc::ENOSPC);
    // Deleting records must always be possible and eventually make room for
    // ordinary writes again, without reopening or repairing the pool.
    let mut reclaimed = 0;
    while tree
        .commit(&BTreeMap::from([(key, Some(value.clone()))]))
        .is_err()
    {
        assert!(
            reclaimed < key,
            "deleted records never released arena pages"
        );
        tree.commit(&BTreeMap::from([(reclaimed, None)])).unwrap();
        reclaimed += 1;
    }
}
