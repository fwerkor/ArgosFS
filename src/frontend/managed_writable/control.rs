//! Explicit local administration of an already mounted managed pool.
//! The socket lives in a private directory and only same-UID peers are
//! accepted. No command can bypass the pool's exclusive device leases.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
};

const MAX_MESSAGE: usize = 128 * 1024;
#[derive(Debug, Serialize, Deserialize, clap::Subcommand)]
#[serde(tag = "command", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ControlRequest {
    Info,
    /// Check the mounted certified namespace without reacquiring device leases.
    Health,
    /// Audit the complete mounted metadata graph (can pause foreground writes).
    Audit,
    ExtendMetadata {
        #[arg(long)]
        bytes: u64,
    },
    ReclaimMetadata,
    CompactMetadata,
    /// Admit newly available physical capacity on already claimed members.
    GrowMembers,
    ReserveConfiguration {
        #[arg(long)]
        bytes: u64,
    },
    Reconfigure {
        #[arg(long, value_delimiter = ',')]
        add: Vec<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        remove: Vec<String>,
        #[arg(long)]
        k: u32,
        #[arg(long)]
        m: u32,
        #[arg(long)]
        metadata_bytes: Option<u64>,
    },
    ReplaceMissing {
        #[arg(long)]
        disk: String,
        #[arg(long)]
        replacement: PathBuf,
    },
    ReplaceMembers {
        /// Repeat ID=PATH for each missing member.
        #[arg(long = "member", required = true)]
        members: Vec<String>,
    },
    StartEvacuation {
        #[arg(long)]
        disk: String,
        #[arg(long)]
        data_shards: usize,
        #[arg(long)]
        parity_shards: usize,
        #[arg(long, value_delimiter = ',')]
        members: Vec<String>,
    },
    EvacuationStep {
        #[arg(long, default_value_t = 16)]
        budget: usize,
    },
    CancelEvacuation,
    Snapshot {
        name: String,
    },
}
pub(crate) fn health(fs: &ManagedFilesystem, view: &str) -> Result<Value> {
    let replicas = fs.metadata_replica_health();
    if replicas.fenced {
        return Err(ArgosError::IndeterminateCommit(format!(
            "configuration outcome requires unmount and reopen: {}",
            serde_json::to_string(&replicas)?
        )));
    }
    let root = fs.stat(view, 1)?;
    if root.kind != NamespaceKind::Directory {
        return Err(ArgosError::CorruptedMetadata("invalid mounted root".into()));
    }
    // A quorum permits reading, but a pool with stale or missing replicas
    // must not be reported as fully healthy.
    Ok(json!({
        "healthy": replicas.current == replicas.configured && replicas.certified == replicas.configured,
        "view": view, "txid": fs.txid(), "capacity": fs.capacity_usage()?,
        "active_key_epoch": fs.active_key_epoch()?, "metadata_replicas": replicas
    }))
}

pub(super) fn monitor_mounted(
    fs: &MountedFilesystem,
    view: &str,
    request: ControlRequest,
) -> Result<Value> {
    let health_requested = matches!(request, ControlRequest::Info | ControlRequest::Health);
    let mut value = monitor(fs, view, request)?;
    if health_requested {
        if let MountedFilesystem::Pool(pool) = fs {
            value["disk_health"] = json!(pool.member_health()?);
        }
    }
    Ok(value)
}

pub(crate) fn monitor(
    fs: &ManagedFilesystem,
    view: &str,
    request: ControlRequest,
) -> Result<Value> {
    match request {
        ControlRequest::Health | ControlRequest::Info => health(fs, view),
        ControlRequest::Audit => Ok(json!(fs.audit()?)),
        _ => Err(ArgosError::PermissionDenied(
            "monitor socket permits only info, health and audit".into(),
        )),
    }
}

fn execute(state: &mut State, request: ControlRequest) -> Result<Value> {
    if state.shutting_down {
        return Err(ArgosError::Conflict("mount is shutting down".into()));
    }
    if !matches!(request, ControlRequest::Info | ControlRequest::Health) {
        state.fs.flush_pending_metadata()?;
    }
    if matches!(request, ControlRequest::Health | ControlRequest::Audit) {
        return monitor_mounted(&state.fs, &state.view, request);
    }
    let MountedFilesystem::Pool(pool) = &mut state.fs else {
        return Err(ArgosError::Unsupported(
            "control requires a managed pool envelope".into(),
        ));
    };
    if matches!(request, ControlRequest::Info) {
        let counters = *state.counters.lock();
        // A fenced tree cannot authenticate logical records. Return physical
        // diagnostics and explicitly unavailable logical fields instead of
        // hiding the fence itself behind a failed metadata read.
        let fenced = pool.fs.configuration_fenced();
        let (free, health) = if fenced {
            (None, None)
        } else {
            (
                pool.fs.minimum_backed_free_pages()?,
                Some(pool.member_health()?),
            )
        };
        return Ok(
            json!({"epoch":pool.metadata_epoch(),"available":pool.available,"layout":pool.layout,"mounted_layout":state.layout,"arenas":pool.metadata_arenas(),"backed_metadata_bytes":pool.metadata_backed_bytes(),"metadata_segment_counts":pool.metadata_segment_counts(),"minimum_backed_free_pages":free,"fenced":fenced,"deferred_metadata":pool.fs.deferred_metadata(),"metadata_txid":pool.fs.txid(),"metadata_replicas":pool.fs.metadata_replica_health(),"disk_health":health,"write_transactions":counters.write_transactions,"grouped_writes":counters.grouped_writes,"create_transactions":counters.create_transactions,"grouped_creates":counters.grouped_creates,"write_transaction_errors":counters.write_errors,"create_transaction_errors":counters.create_errors,"sync_errors":counters.sync_errors,"sync_requests":counters.sync_requests}),
        );
    }
    if pool.fs.configuration_fenced() {
        return Err(ArgosError::IndeterminateCommit(
            "configuration outcome requires unmount and reopen".into(),
        ));
    }
    let value = match request {
        ControlRequest::Info | ControlRequest::Health | ControlRequest::Audit => unreachable!(),
        ControlRequest::ReserveConfiguration { bytes } => {
            pool.reserve_configuration_mounted(bytes)?;
            json!({"epoch":pool.metadata_epoch(),"capacity":pool.fs.capacity_usage()?})
        }
        ControlRequest::GrowMembers => {
            let added = pool.grow_members_mounted()?;
            json!({"epoch":pool.metadata_epoch(),"added_bytes":added,"address_metadata_bytes":pool.metadata_address_bytes(),"capacity":pool.fs.capacity_usage()?})
        }
        ControlRequest::ExtendMetadata { bytes } => {
            pool.extend_metadata_mounted(bytes)?;
            json!({"epoch":pool.metadata_epoch(),"backed_metadata_bytes":pool.metadata_backed_bytes()})
        }
        ControlRequest::CompactMetadata => {
            let bytes = pool.compact_metadata_mounted()?;
            json!({"epoch":pool.metadata_epoch(),"released_bytes":bytes,"backed_metadata_bytes":pool.metadata_backed_bytes()})
        }
        ControlRequest::ReclaimMetadata => {
            let bytes = pool.reclaim_metadata_mounted()?;
            json!({"epoch":pool.metadata_epoch(),"released_bytes":bytes,"backed_metadata_bytes":pool.metadata_backed_bytes()})
        }
        ControlRequest::Reconfigure {
            add,
            remove,
            k,
            m,
            metadata_bytes,
        } => {
            pool.reconfigure_mounted(&add, &remove, k, m, metadata_bytes)?;
            state.layout = pool.layout.clone();
            json!({"epoch":pool.metadata_epoch(),"available":pool.available,"layout":pool.layout})
        }
        ControlRequest::ReplaceMissing { disk, replacement } => {
            let report = pool.replace_missing_mounted(&disk, replacement)?;
            state.layout = pool.layout.clone();
            json!({"epoch":pool.metadata_epoch(),"available":pool.available,"rebuild":report})
        }
        ControlRequest::ReplaceMembers { members } => {
            let replacements = members
                .iter()
                .map(|entry| parse_member(entry))
                .collect::<Result<Vec<_>>>()?;
            let report = pool.replace_missing_members_mounted(replacements)?;
            state.layout = pool.layout.clone();
            json!({"epoch":pool.metadata_epoch(),"available":pool.available,"rebuild":report})
        }
        ControlRequest::StartEvacuation {
            disk,
            data_shards,
            parity_shards,
            members,
        } => {
            let mut layout = pool.layout.clone();
            layout.data_shards = data_shards;
            layout.parity_shards = parity_shards;
            layout.devices = if members.is_empty() {
                pool.available
                    .iter()
                    .filter(|id| *id != &disk)
                    .cloned()
                    .collect()
            } else {
                members
            };
            if layout.devices.iter().any(|id| !pool.available.contains(id)) {
                return Err(ArgosError::Invalid(
                    "evacuation layout uses unavailable member".into(),
                ));
            }
            let p = pool.fs.start_evacuation(&disk, layout.clone())?;
            state.layout = layout;
            json!(p)
        }
        ControlRequest::EvacuationStep { budget } => json!(pool.fs.evacuation_step(budget)?),
        ControlRequest::CancelEvacuation => {
            pool.fs.cancel_evacuation()?;
            if pool.available.len() == pool.layout.devices.len() {
                state.layout = pool.layout.clone();
            }
            json!({"cancelled":true})
        }
        ControlRequest::Snapshot { name } => {
            json!({"id":pool.fs.fork_view(&state.view,&name,false)?})
        }
    };
    state.refresh_statfs()?;
    Ok(value)
}
fn write_frame(stream: &mut UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "control message too large",
        ));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)
}
fn read_frame(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid control message length",
        ));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}
#[cfg(target_os = "linux")]
fn same_uid(stream: &UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut credential: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credential as *mut libc::ucred).cast(),
            &mut size,
        )
    };
    result == 0
        && size as usize == std::mem::size_of::<libc::ucred>()
        && credential.uid == unsafe { libc::geteuid() }
}
#[cfg(not(target_os = "linux"))]
fn same_uid(_stream: &UnixStream) -> bool {
    true
} // private directory + socket permissions
fn parse_member(entry: &str) -> Result<(String, PathBuf)> {
    let (id, path) = entry
        .split_once('=')
        .ok_or_else(|| ArgosError::Invalid("member must be ID=PATH".into()))?;
    if id.is_empty() || path.is_empty() {
        return Err(ArgosError::Invalid("member must be ID=PATH".into()));
    }
    Ok((id.to_owned(), PathBuf::from(path)))
}
fn validate_device_paths(request: &mut ControlRequest, mountpoint: Option<&Path>) -> Result<()> {
    if let ControlRequest::ReplaceMembers { members } = request {
        for entry in members {
            let (disk, replacement) = parse_member(entry)?;
            let mut single = ControlRequest::ReplaceMissing { disk, replacement };
            validate_device_paths(&mut single, mountpoint)?;
            if let ControlRequest::ReplaceMissing { disk, replacement } = single {
                *entry = format!(
                    "{disk}={}",
                    replacement.to_str().ok_or_else(|| ArgosError::Invalid(
                        "replacement path must be UTF-8".into()
                    ))?
                );
            }
        }
        return Ok(());
    }
    let paths: &mut [PathBuf] = match request {
        ControlRequest::Reconfigure { add, .. } => add,
        ControlRequest::ReplaceMissing { replacement, .. } => std::slice::from_mut(replacement),
        _ => return Ok(()),
    };
    for path in paths {
        let canonical = std::fs::canonicalize(&*path)?;
        if let Some(mountpoint) = mountpoint {
            if canonical.starts_with(mountpoint) {
                return Err(ArgosError::Invalid(
                    "control device cannot reside in the managed mount".into(),
                ));
            }
            if let Some(parent) = mountpoint.parent() {
                let mounted = std::fs::metadata(mountpoint)?;
                let parent = std::fs::metadata(parent)?;
                if mounted.dev() != parent.dev()
                    && std::fs::metadata(&canonical)?.dev() == mounted.dev()
                {
                    return Err(ArgosError::Invalid(
                        "control device cannot alias the managed mount".into(),
                    ));
                }
            }
        }
        *path = canonical;
    }
    Ok(())
}
pub(crate) struct Server {
    path: PathBuf,
    inode: (u64, u64),
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Server {
    pub(super) fn start(
        path: &Path,
        state: Arc<RwLock<State>>,
        mountpoint: Option<&Path>,
    ) -> Result<Self> {
        let mountpoint = mountpoint.map(std::fs::canonicalize).transpose()?;
        Self::start_handler(path, move |mut request| {
            validate_device_paths(&mut request, mountpoint.as_deref())?;
            execute(&mut state.write(), request)
        })
    }
    pub(crate) fn start_handler(
        path: &Path,
        handler: impl Fn(ControlRequest) -> Result<Value> + Send + 'static,
    ) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                ArgosError::Invalid("control socket needs a private parent directory".into())
            })?;
        let meta = std::fs::symlink_metadata(parent)?;
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(ArgosError::PermissionDenied(
                "control socket parent must be owned by mount UID with no group/other access"
                    .into(),
            ));
        }
        let listener = UnixListener::bind(path)?;
        let meta = std::fs::symlink_metadata(path)?;
        let mut server = Self {
            path: path.to_owned(),
            inode: (meta.dev(), meta.ino()),
            stopped: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let stopped = server.stopped.clone();
        server.worker = Some(
            thread::Builder::new()
                .name("argosfs-managed-control".into())
                .spawn(move || {
                    while !stopped.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                if !same_uid(&stream) {
                                    continue;
                                }
                                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                                let reply = (|| -> Result<Value> {
                                    let bytes = read_frame(&mut stream)?;
                                    let request: ControlRequest = serde_json::from_slice(&bytes)?;
                                    if stopped.load(Ordering::Acquire) {
                                        return Err(ArgosError::Conflict(
                                            "mount is shutting down".into(),
                                        ));
                                    }
                                    handler(request)
                                })();
                                let message = match reply {
                                    Ok(value) => json!({"ok":true,"result":value}),
                                    Err(err) => json!({"ok":false,"error":err.to_string()}),
                                };
                                if let Ok(bytes) = serde_json::to_vec(&message) {
                                    let _ = write_frame(&mut stream, &bytes);
                                }
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(20))
                            }
                            Err(_) => break,
                        }
                    }
                })?,
        );
        Ok(server)
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.inode) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
pub fn control_request(path: &Path, request: &ControlRequest) -> Result<Value> {
    let mut request = serde_json::to_value(request)?;
    if let Some(paths) = request.get_mut("add").and_then(Value::as_array_mut) {
        for path in paths {
            let input = path
                .as_str()
                .ok_or_else(|| ArgosError::Invalid("invalid device path".into()))?;
            *path = json!(std::fs::canonicalize(input)?);
        }
    }
    if let Some(path) = request.get_mut("replacement") {
        let input = path
            .as_str()
            .ok_or_else(|| ArgosError::Invalid("invalid replacement path".into()))?;
        *path = json!(std::fs::canonicalize(input)?);
    }
    let replacing = request.get("command").and_then(Value::as_str) == Some("replace-members");
    if let Some(members) = replacing
        .then_some(())
        .and_then(|_| request.get_mut("members"))
        .and_then(Value::as_array_mut)
    {
        for entry in members {
            let (id, path) = parse_member(entry.as_str().unwrap())?;
            let canonical = std::fs::canonicalize(path)?;
            *entry = json!(format!(
                "{id}={}",
                canonical
                    .to_str()
                    .ok_or_else(|| ArgosError::Invalid("replacement path must be UTF-8".into()))?
            ));
        }
    }
    let mut stream = UnixStream::connect(path)?;
    write_frame(&mut stream, &serde_json::to_vec(&request)?)?;
    let reply: Value = serde_json::from_slice(&read_frame(&mut stream)?)?;
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(reply["result"].clone())
    } else {
        Err(ArgosError::Message(
            reply
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("invalid control response")
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::BackendKind;
    use std::io::{Read, Seek, SeekFrom, Write};
    fn images(dir: &tempfile::TempDir, count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect()
    }
    #[test]
    #[ignore = "requires real Linux FUSE mount"]
    fn mounted_configuration_preserves_open_handles_and_history() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = images(&dir, 4);
        let pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "mounted").unwrap();
        let layout = pool.layout.clone();
        let mut fs = ManagedWritable::new_pool(pool, "live".into(), layout).unwrap();
        // Linux does not flush dirty writeback pages before LSEEK.
        // Keep exact sparse-seek assertions in the buffered mount mode.
        fs.cache_mode = CacheMode::Buffered;
        let socket = dir.path().join("control.sock");
        let server = Server::start(&socket, fs.state.clone(), None).unwrap();
        assert_eq!(std::fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
        let mountpoint = dir.path().join("mnt");
        std::fs::create_dir(&mountpoint).unwrap();
        let config = Config {
            n_threads: Some(8),
            mount_options: vec![
                MountOption::NoSuid,
                MountOption::NoDev,
                MountOption::FSName("managed-control-test".into()),
            ],
            ..Default::default()
        };
        let session = crate::frontend::fuse::spawn_mount(fs, &mountpoint, &config).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(mountpoint.join("file"))
            .unwrap();
        file.write_all(b"before").unwrap();
        file.sync_all().unwrap();
        control_request(
            &socket,
            &ControlRequest::Snapshot {
                name: "saved".into(),
            },
        )
        .unwrap();
        let reply = control_request(
            &socket,
            &ControlRequest::ExtendMetadata {
                bytes: 12 * 1024 * 1024,
            },
        )
        .unwrap();
        assert_eq!(reply["epoch"], 1);
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"before");
        control_request(
            &socket,
            &ControlRequest::Reconfigure {
                add: vec![paths[3].clone()],
                remove: Vec::new(),
                k: 2,
                m: 2,
                metadata_bytes: None,
            },
        )
        .unwrap();
        let info = control_request(&socket, &ControlRequest::Info).unwrap();
        assert_eq!(info["deferred_metadata"], true);
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"-after").unwrap();
        file.sync_all().unwrap();
        control_request(
            &socket,
            &ControlRequest::StartEvacuation {
                disk: "disk-0000".into(),
                data_shards: 2,
                parity_shards: 1,
                members: Vec::new(),
            },
        )
        .unwrap();
        for _ in 0..128 {
            let reply =
                control_request(&socket, &ControlRequest::EvacuationStep { budget: 16 }).unwrap();
            if reply["complete"] == true {
                break;
            }
        }
        let reply = control_request(
            &socket,
            &ControlRequest::Reconfigure {
                add: Vec::new(),
                remove: vec!["disk-0000".into()],
                k: 2,
                m: 1,
                metadata_bytes: None,
            },
        )
        .unwrap();
        assert_eq!(reply["epoch"], 3);
        file.seek(SeekFrom::Start(0)).unwrap();
        contents.clear();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"before-after");
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"!").unwrap();
        file.sync_all().unwrap();
        // Exercise the actual kernel sparse-file interfaces.
        use std::os::unix::{fs::MetadataExt, io::AsRawFd};
        let sparse_path = mountpoint.join("sparse");
        let mut sparse = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&sparse_path)
            .unwrap();
        sparse.seek(SeekFrom::Start(65536)).unwrap();
        sparse.write_all(&vec![9; 65536 * 3]).unwrap();
        sparse.set_len(65536 * 6).unwrap();
        sparse.sync_all().unwrap();
        assert_eq!(sparse.metadata().unwrap().blocks(), 384);
        assert_eq!(
            unsafe { libc::lseek(sparse.as_raw_fd(), 0, libc::SEEK_DATA) },
            65536
        );
        assert_eq!(
            unsafe { libc::lseek(sparse.as_raw_fd(), 65536, libc::SEEK_HOLE) },
            65536 * 4
        );
        assert_eq!(
            unsafe {
                libc::fallocate(
                    sparse.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    65536 * 2,
                    65536,
                )
            },
            0
        );
        assert_eq!(sparse.metadata().unwrap().blocks(), 256);
        assert_eq!(
            unsafe { libc::lseek(sparse.as_raw_fd(), 65536, libc::SEEK_HOLE) },
            65536 * 2
        );
        assert_eq!(
            unsafe { libc::lseek(sparse.as_raw_fd(), 65536 * 2, libc::SEEK_DATA) },
            65536 * 3
        );
        sparse.seek(SeekFrom::Start(65536 * 2)).unwrap();
        let mut punched = vec![1; 65536];
        sparse.read_exact(&mut punched).unwrap();
        assert_eq!(punched, vec![0; 65536]);
        drop(sparse);
        for i in 0..8 {
            std::fs::create_dir(mountpoint.join(format!("group-dir-{i}"))).unwrap();
        }
        let barrier = Arc::new(std::sync::Barrier::new(8));
        std::thread::scope(|scope| {
            for i in 0..8 {
                let path = mountpoint.join(format!("group-dir-{i}/file"));
                let barrier = barrier.clone();
                scope.spawn(move || {
                    use std::os::unix::fs::OpenOptionsExt;
                    barrier.wait();
                    let mut f = std::fs::OpenOptions::new()
                        .create_new(true)
                        .mode(0o600)
                        .write(true)
                        .open(path)
                        .unwrap();
                    f.write_all(&[i as u8]).unwrap();
                });
            }
        });
        let info = control_request(&socket, &ControlRequest::Info).unwrap();
        assert!(info["grouped_creates"].as_u64().unwrap() > 0, "{info}");
        eprintln!(
            "mounted create grouping: {} transactions, {} grouped creates",
            info["create_transactions"], info["grouped_creates"]
        );
        for i in 0..8 {
            assert_eq!(
                std::fs::read(mountpoint.join(format!("group-dir-{i}/file"))).unwrap(),
                vec![i as u8]
            );
        }
        // Real concurrent FUSE calls: independent inodes can share a
        // certified write group, while each syscall waits for durability.
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let files = (0..8)
            .map(|i| mountpoint.join(format!("parallel-{i}")))
            .collect::<Vec<_>>();
        for path in &files {
            std::fs::File::create(path).unwrap();
        }
        std::thread::scope(|scope| {
            for (i, path) in files.iter().enumerate() {
                let barrier = barrier.clone();
                scope.spawn(move || {
                    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                    for _ in 0..4 {
                        barrier.wait();
                        file.write_all(&[i as u8; 4096]).unwrap();
                    }
                    file.sync_all().unwrap();
                });
            }
        });
        let info = control_request(&socket, &ControlRequest::Info).unwrap();
        assert!(info["grouped_writes"].as_u64().unwrap() > 0, "{info}");
        eprintln!(
            "mounted write grouping: {} transactions, {} grouped writes",
            info["write_transactions"], info["grouped_writes"]
        );
        for (i, path) in files.iter().enumerate() {
            assert_eq!(std::fs::read(path).unwrap(), vec![i as u8; 16384]);
        }
        drop(file);
        session.umount_and_join().unwrap();
        drop(server);
        assert!(!socket.exists());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], false).unwrap();
        let id = pool.fs.lookup("live", 1, b"file").unwrap().unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"before-after!"
        );
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"before");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn mounted_monitor_uses_the_leased_graph_and_denies_mutations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = images(&dir, 1);
        let (uuid, fs) = {
            let pool =
                ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "monitor").unwrap();
            (pool.pool_uuid, Arc::new(pool.fs))
        };
        let observed = fs.clone();
        let socket = dir.path().join("root.sock");
        let server =
            Server::start_handler(&socket, move |request| monitor(&observed, "live", request))
                .unwrap();
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
        assert_eq!(
            control_request(&socket, &ControlRequest::Health).unwrap()["healthy"],
            true
        );
        assert_eq!(
            control_request(&socket, &ControlRequest::Audit).unwrap()["views"],
            1
        );
        assert!(control_request(
            &socket,
            &ControlRequest::Snapshot {
                name: "blocked".into()
            }
        )
        .is_err());
        assert!(fs.stat("blocked", 1).is_err());
        drop(server);
        assert!(!socket.exists());
        drop(fs);
        assert_eq!(
            ManagedPool::open(BackendKind::LoopBlock, &paths, false)
                .unwrap()
                .pool_uuid,
            uuid
        );
    }
    #[test]
    fn control_socket_rejects_public_directory_and_fences_failed_transition() {
        let dir = tempfile::tempdir().unwrap();
        let paths = images(&dir, 1);
        let pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "mounted").unwrap();
        let layout = pool.layout.clone();
        let fs = ManagedWritable::new_pool(pool, "live".into(), layout).unwrap();
        let socket = dir.path().join("control.sock");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Server::start(&socket, fs.state.clone(), None).is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let server = Server::start(&socket, fs.state.clone(), None).unwrap();
        assert!(Server::start(&socket, fs.state.clone(), None).is_err());
        assert!(control_request(&socket, &ControlRequest::ExtendMetadata { bytes: 1 }).is_err());
        let info = control_request(&socket, &ControlRequest::Info).unwrap();
        assert_eq!(info["fenced"], true);
        assert!(info["disk_health"].is_null());
        assert!(info["minimum_backed_free_pages"].is_null());
        assert!(fs.state.read().fs.stat("live", 1).is_err());
        assert!(control_request(&socket, &ControlRequest::Health).is_err());
        assert!(control_request(
            &socket,
            &ControlRequest::Snapshot {
                name: "blocked".into()
            }
        )
        .is_err());
        drop(server);
        assert!(!socket.exists());
        drop(fs);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        pool.fs.audit().unwrap();
    }
}
