//! Low-frequency SMART collection outside the filesystem transaction lock.
use super::*;
use crate::storage::raw::managed_pool::{SmartSample, SmartTarget};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Instant;

/// The early-boot mount daemon survives switch_root with its old root.
/// Only a short-lived probe thread follows PID 1 into the real root.
/// Publication holds the filesystem write lock and can open paths such as
/// /proc/self/cgroup via available_parallelism(). Resolving those paths on
/// our own FUSE mount would wait for a request blocked by that same lock.
struct InitRoot {
    init: File,
    initial: (u64, u64),
}
impl InitRoot {
    fn open() -> std::io::Result<Self> {
        let init = File::open("/proc/1")?;
        let root = Self::root(&init)?;
        let stat = root.metadata()?;
        Ok(Self {
            init,
            initial: (stat.dev(), stat.ino()),
        })
    }
    fn root(init: &File) -> std::io::Result<File> {
        let fd = unsafe {
            libc::openat(
                init.as_raw_fd(),
                c"root".as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }
    fn enter(&self) -> std::io::Result<bool> {
        let root = Self::root(&self.init)?;
        let stat = root.metadata()?;
        if (stat.dev(), stat.ino()) == self.initial {
            return Ok(false);
        }
        // CLONE_FS isolates root and cwd from every other FUSE thread.
        if unsafe { libc::unshare(libc::CLONE_FS) } != 0
            || unsafe { libc::fchdir(root.as_raw_fd()) } != 0
            || unsafe { libc::chroot(c".".as_ptr()) } != 0
            || unsafe { libc::chdir(c"/".as_ptr()) } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(true)
    }
}

pub(super) struct Worker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Worker {
    pub(super) fn start(state: Arc<RwLock<State>>, interval: Duration) -> std::io::Result<Self> {
        let init_root = if std::env::var_os("ARGOSFS_SMART_FOLLOW_INIT_ROOT").is_some() {
            match InitRoot::open() {
                Ok(root) => Some(root),
                Err(e) => {
                    // Do not make an optional telemetry failure a boot failure.
                    eprintln!("argosfs SMART root discovery: {e}");
                    return Ok(Self {
                        stop: None,
                        thread: None,
                    });
                }
            }
        } else {
            None
        };
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("argosfs-smart".into())
            .spawn(move || run(state, interval, receiver, init_root))?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
    pub(super) fn shutdown(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}
fn targets(state: &Arc<RwLock<State>>) -> Result<Option<Vec<SmartTarget>>> {
    let Some(state) = state.try_read() else {
        return Ok(None);
    };
    if state.shutting_down || state.fs.configuration_fenced() {
        return Ok(None);
    }
    match &state.fs {
        MountedFilesystem::Pool(pool) => pool.smart_targets().map(Some),
        _ => Ok(Some(Vec::new())),
    }
}
fn run(
    state: Arc<RwLock<State>>,
    interval: Duration,
    mut stop: mpsc::Receiver<()>,
    init_root: Option<InitRoot>,
) {
    let mut next = Instant::now();
    let mut pending = None;
    while matches!(
        stop.recv_timeout(Duration::from_secs(1)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ) {
        if pending.is_some() {
            let Some(mut state) = state.try_write() else {
                continue;
            };
            if state.shutting_down || state.fs.configuration_fenced() {
                pending = None;
                continue;
            }
            if state.fs.has_pending_metadata() {
                continue;
            }
            if let MountedFilesystem::Pool(pool) = &mut state.fs {
                if let Err(e) = pool.publish_smart_samples(pending.take().unwrap()) {
                    eprintln!("argosfs SMART publication: {e}");
                }
            } else {
                pending = None;
            }
            continue;
        }
        if Instant::now() < next {
            continue;
        }
        let targets = match targets(&state) {
            Ok(Some(targets)) => targets,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("argosfs SMART discovery: {e}");
                next = Instant::now() + interval;
                continue;
            }
        };
        let result = if let Some(root) = &init_root {
            let stop = &mut stop;
            probe_in_root(|| root.enter(), move || probe_targets(targets, stop))
        } else {
            Ok(Some(probe_targets(targets, &stop)))
        };
        let samples = match result {
            Ok(Some(samples)) => samples,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("argosfs SMART root handoff: {e}");
                return;
            }
        };
        next = Instant::now() + interval;
        if !samples.is_empty() {
            pending = Some(samples);
        }
    }
}

// No filesystem state or lock crosses into the new root. The probe exits
// before the caller attempts to publish the batch.
fn probe_in_root<T: Send>(
    enter: impl FnOnce() -> std::io::Result<bool> + Send,
    probe: impl FnOnce() -> T + Send,
) -> std::io::Result<Option<T>> {
    thread::scope(|scope| {
        thread::Builder::new()
            .name("argosfs-probe".into())
            .spawn_scoped(scope, move || Ok(enter()?.then(probe)))?
            .join()
            .map_err(|_| std::io::Error::other("SMART probe panicked"))?
    })
}

fn probe_targets(targets: Vec<SmartTarget>, stop: &mpsc::Receiver<()>) -> Vec<SmartSample> {
    let cancelled = || !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty));
    let mut cache = BTreeMap::<PathBuf, (Option<Vec<u8>>, f64)>::new();
    let mut samples = Vec::new();
    let mut logged = false;
    for target in targets {
        if cancelled() {
            return Vec::new();
        }
        let probe = crate::health::probe_disk_path(&target.path, 0);
        let Some(device) = probe.backing_device.clone() else {
            continue;
        };
        let (json, collected_at) = cache
            .entry(device)
            .or_insert_with(|| {
                let json = match crate::health::poll_smart(&probe, cancelled) {
                    Ok(json) => json,
                    Err(e) => {
                        if !logged {
                            eprintln!("argosfs SMART refresh: {e}");
                            logged = true;
                        }
                        None
                    }
                };
                (json, crate::util::now_f64())
            })
            .clone();
        samples.push(SmartSample {
            target,
            probe,
            json,
            collected_at,
        });
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BackendKind, DiskClass, DiskProbe, StorageTier};

    #[test]
    fn root_handoff_is_confined_to_the_probe_thread() {
        let publisher = thread::current().id();
        let mut entered = None;
        let entered_ref = &mut entered;
        let probed = probe_in_root(
            move || {
                *entered_ref = Some(thread::current().id());
                Ok(true)
            },
            || thread::current().id(),
        )
        .unwrap();
        assert_ne!(entered, Some(publisher));
        assert_eq!(probed, entered);
        assert!(
            probe_in_root(|| Ok(false), || panic!("probe before switch_root"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn smart_samples_persist_and_skip_replaced_or_stale_members() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let mut pool = ManagedPool::format(
            BackendKind::LoopBlock,
            std::slice::from_ref(&path),
            1,
            0,
            "smart",
        )
        .unwrap();
        let target = pool.smart_targets().unwrap().pop().unwrap();
        let probe = DiskProbe {
            backing_device: Some("/dev/fake-nvme".into()),
            class: DiskClass::Nvme,
            ..Default::default()
        };
        let sample = |target: SmartTarget, json: Option<&str>, collected_at| SmartSample {
            target,
            probe: probe.clone(),
            json: json.map(|s| s.as_bytes().to_vec()),
            collected_at,
        };
        let now = crate::util::now_f64();
        pool.set_member_placement(&target.disk_id, Some(StorageTier::Hot), None)
            .unwrap();
        let healthy = r#"{"nvme_smart_health_information_log":{"percentage_used":21,"temperature":33,"media_errors":0},"smart_status":{"passed":true}}"#;
        pool.publish_smart_samples(vec![sample(target.clone(), Some(healthy), now)])
            .unwrap();
        let report = pool.member_health().unwrap().remove(0);
        assert_eq!(report.health.wear_percent, 21.0);
        assert_eq!(report.health.last_smart_refresh_at, now);
        assert_eq!(report.tier, StorageTier::Hot);
        let txid = pool.fs.txid();
        let failed = r#"{"smart_status":{"passed":false}}"#;
        let mut replaced = target.clone();
        replaced.device_uuid = uuid::Uuid::new_v4();
        pool.publish_smart_samples(vec![
            sample(replaced, Some(failed), now + 1.0),
            sample(target.clone(), Some(failed), now - 1.0),
            sample(target, None, now + 1.0),
        ])
        .unwrap();
        assert_eq!(pool.fs.txid(), txid);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &[path], false).unwrap();
        let report = pool.member_health().unwrap().remove(0);
        assert_eq!(report.health.wear_percent, 21.0);
        assert_eq!(report.health.last_smart_refresh_at, now);
        assert!(!report.health.smart_status_failed);
        assert_eq!(report.tier, StorageTier::Hot);
    }
}
