use super::{wire, *};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn options(config: &Config) -> io::Result<(String, libc::c_ulong, Vec<String>)> {
    let mut name = "argosfs".to_owned();
    let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
    for o in &config.mount_options {
        let (set, clear) = match o {
            MountOption::FSName(n) => {
                if n.contains([',', '\0', '\n']) {
                    return Err(invalid("invalid FUSE fsname"));
                }
                name = n.clone();
                continue;
            }
            MountOption::RO => (libc::MS_RDONLY, 0),
            MountOption::NoSuid => (libc::MS_NOSUID, 0),
            MountOption::Suid => (0, libc::MS_NOSUID),
            MountOption::NoDev => (libc::MS_NODEV, 0),
            MountOption::Dev => (0, libc::MS_NODEV),
            MountOption::NoExec => (libc::MS_NOEXEC, 0),
            MountOption::Exec => (0, libc::MS_NOEXEC),
            MountOption::NoAtime => (libc::MS_NOATIME, 0),
            MountOption::Atime => (0, libc::MS_NOATIME),
            MountOption::Sync => (libc::MS_SYNCHRONOUS, 0),
            MountOption::Async => (0, libc::MS_SYNCHRONOUS),
            MountOption::DirSync => (libc::MS_DIRSYNC, 0),
        };
        flags = (flags | set) & !clear;
    }
    let mut args = vec![format!("fsname={name}"), "subtype=argosfs".into()];
    for (flag, s) in [
        (libc::MS_RDONLY, "ro"),
        (libc::MS_NOSUID, "nosuid"),
        (libc::MS_NODEV, "nodev"),
        (libc::MS_NOEXEC, "noexec"),
        (libc::MS_NOATIME, "noatime"),
        (libc::MS_SYNCHRONOUS, "sync"),
        (libc::MS_DIRSYNC, "dirsync"),
    ] {
        if flags & flag != 0 {
            args.push(s.into());
        }
    }
    if config.acl != SessionACL::Owner {
        args.push("allow_other".into());
    }
    Ok((name, flags, args))
}
fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid("NUL in mount path"))
}
fn helper() -> &'static str {
    // NixOS and distributions with setuid wrappers need not install the
    // helper under /usr/bin.
    if std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join("fusermount3").is_file())
    }) {
        "fusermount3"
    } else {
        "fusermount"
    }
}
/// The helper is used only for the privileged mount operation by ordinary
/// users. All protocol requests and replies are handled directly by ArgosFS.
fn helper_mount(path: &Path, args: &[String]) -> io::Result<File> {
    let (parent, child) = UnixStream::pair()?;
    let child_fd = child.as_raw_fd();
    let mut command = Command::new(helper());
    command
        .args(["-o", &args.join(","), "--"])
        .arg(path)
        .env("_FUSE_COMMFD", child_fd.to_string());
    // Only the helper endpoint survives exec, not the parent's endpoint.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(child_fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut process = command.spawn()?;
    drop(child);
    let result = recv_fd(&parent);
    let status = process.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "FUSE mount helper exited {status}"
        )));
    }
    result.map(File::from)
}
fn recv_fd(sock: &UnixStream) -> io::Result<OwnedFd> {
    // Aligned control buffer large enough for SCM_RIGHTS and one descriptor.
    let mut control = [0usize; 8];
    let mut data = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = std::mem::size_of_val(&control);
    loop {
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n > 0 {
            break;
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "mount helper closed socket",
            ));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let mut descriptors = Vec::new();
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*c).cmsg_len.saturating_sub(libc::CMSG_LEN(0) as usize);
                let ptr = libc::CMSG_DATA(c).cast::<libc::c_int>();
                for i in 0..bytes / std::mem::size_of::<libc::c_int>() {
                    descriptors.push(OwnedFd::from_raw_fd(ptr.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 || descriptors.len() != 1 {
        return Err(invalid("invalid FUSE helper descriptor response"));
    }
    Ok(descriptors.pop().unwrap())
}
fn attach(path: &Path, config: &Config) -> io::Result<File> {
    let (name, flags, args) = options(config)?;
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    if uid != 0 {
        return helper_mount(path, &args);
    }
    let fd = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")?;
    let source = CString::new(name).map_err(|_| invalid("invalid fsname"))?;
    let target = cpath(path)?;
    let mut data = format!(
        "fd={},rootmode=40000,user_id={uid},group_id={gid}",
        fd.as_raw_fd()
    );
    if config.acl != SessionACL::Owner {
        data.push_str(",allow_other");
    }
    let data = CString::new(data).unwrap();
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            c"fuse.argosfs".as_ptr(),
            flags,
            data.as_ptr().cast(),
        )
    };
    if rc == 0 {
        Ok(fd)
    } else {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EPERM) {
            helper_mount(path, &args)
        } else {
            Err(e)
        }
    }
}
fn disconnected(fd: &File) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && pfd.revents & (libc::POLLERR | libc::POLLHUP) != 0 }
}
fn detach(path: &Path, fd: &File, lazy: bool) -> io::Result<()> {
    if disconnected(fd) {
        return Ok(());
    }
    let target = cpath(path)?;
    if unsafe { libc::umount2(target.as_ptr(), if lazy { libc::MNT_DETACH } else { 0 }) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) {
        return Ok(());
    }
    if e.raw_os_error() != Some(libc::EPERM) {
        return Err(e);
    }
    let status = Command::new(helper())
        .arg(if lazy { "-uz" } else { "-u" })
        .arg("--")
        .arg(path)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "FUSE unmount helper exited {status}"
        )))
    }
}
fn receive(fd: &File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match (&*fd).read(buf) {
            Ok(n) => return Ok(n),
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.raw_os_error() == Some(libc::ENOENT) =>
            {
                continue
            }
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return Ok(0),
            Err(e) => return Err(e),
        }
    }
}
// FUSE_DEV_IOC_CLONE = _IOR(229, 0, uint32_t), Linux x86-64/AArch64 UAPI.
fn clone_channel(original: &File) -> io::Result<File> {
    let fd = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")?;
    let source = original.as_raw_fd() as u32;
    if unsafe { libc::ioctl(fd.as_raw_fd(), 0x8004_e500u32 as _, &source) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn channels(original: &Arc<File>, count: usize) -> Vec<Arc<File>> {
    let mut result = vec![original.clone()];
    if count > 1 && std::env::var("ARGOSFS_FUSE_CLONE_FD").as_deref() == Ok("1") {
        for _ in 1..count {
            match clone_channel(original) {
                Ok(fd) => result.push(Arc::new(fd)),
                Err(e) => {
                    eprintln!("argosfs: FUSE fd cloning unavailable ({e}); using shared channel");
                    result.truncate(1);
                    break;
                }
            }
        }
        if result.len() == count {
            eprintln!("argosfs: {} independent FUSE channels", count);
        }
    }
    result.resize_with(count, || original.clone());
    result
}

// Only the optional ring transport needs a stoppable classic reader. The
// default blocking read path is unchanged.
fn receive_ring_legacy(fd: &File, buf: &mut [u8], stop: &AtomicBool) -> io::Result<usize> {
    while !stop.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        match receive(fd, buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            result => return result,
        }
    }
    Ok(0)
}

fn run<FS: Filesystem>(
    fs: FS,
    fd: Arc<File>,
    config: &Config,
    path: &Path,
    mut ring: Option<super::uring::Transport>,
) -> io::Result<()> {
    let owner = unsafe { libc::geteuid() };
    let ring_enabled = ring.is_some();
    let readers = if ring_enabled {
        1
    } else {
        config.n_threads.unwrap_or(1).clamp(1, 64)
    };
    let stop = AtomicBool::new(false);
    if ring_enabled {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            let e = io::Error::last_os_error();
            let _ = detach(path, &fd, true);
            return Err(e);
        }
    }
    let fs = parking_lot::RwLock::new(Some(fs));
    let channels = channels(&fd, readers);
    // Enable experimental transport mechanisms only for measured workloads.
    let pool = (std::env::var("ARGOSFS_FUSE_REUSE_WRITE_BUFFERS").as_deref() == Ok("1"))
        .then(|| Arc::new(super::buffer::BufferPool::default()));
    let result = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(readers);
        let fs = &fs;
        let stop = &stop;
        if let Some(mut transport) = ring.take() {
            let fd = &fd;
            let builder = thread::Builder::new().name("argosfs-fuse-ring".into());
            match builder.spawn_scoped(scope, move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    transport.run(fs, fd, config, owner, stop)
                }))
                .unwrap_or_else(|_| Err(io::Error::other("FUSE ring reactor panicked")));
                stop.store(true, Ordering::Release);
                if result.is_err() {
                    let _ = detach(path, fd, true);
                }
                result
            }) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    let _ = detach(path, fd, true);
                    return Err(e);
                }
            }
        }
        for (n, channel) in channels.iter().enumerate() {
            let mount_fd = &fd;
            let fd = channel;
            let pool = pool.as_ref();
            let builder = thread::Builder::new().name(format!("argosfs-fuse-{n}"));
            match builder.spawn_scoped(scope, move || {
                let mut buf = pool.map_or_else(|| vec![0; wire::BUFFER_SIZE], |pool| pool.take());
                let target = super::reply::ReplyTarget::Device(fd.clone());
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loop {
                        let n = if ring_enabled {
                            receive_ring_legacy(fd, &mut buf, stop)?
                        } else {
                            receive(fd, &mut buf)?
                        };
                        if n == 0 {
                            return Ok(());
                        }
                        let message = &buf[..n];
                        if let Some(unique) = wire::destroy_request(message)? {
                            // Drain every queued mutation before acknowledging
                            // the kernel's clean-unmount barrier.
                            if let Some(mut fs) = fs.write().take() {
                                fs.destroy();
                            }
                            super::reply::send(fd, unique, 0, &[])?;
                            continue;
                        }
                        let guard = fs.read();
                        let Some(fs) = guard.as_ref() else {
                            continue;
                        };
                        if let Err(e) =
                            wire::dispatch(fs, &target, &mut buf, n, pool, config.acl, owner)
                        {
                            // ENOENT is a kernel-cancelled reply, not a dead mount.
                            if e.raw_os_error() == Some(libc::ENOENT) {
                                continue;
                            }
                            return Err(e);
                        }
                    }
                }))
                .unwrap_or_else(|_| Err(io::Error::other("FUSE reader panicked")));
                if ring_enabled {
                    stop.store(true, Ordering::Release);
                }
                if result.is_err() {
                    let _ = detach(path, mount_fd, true);
                }
                result
            }) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    stop.store(true, Ordering::Release);
                    let _ = detach(path, mount_fd, true);
                    return Err(e);
                }
            }
        }
        let mut error = None;
        for h in handles {
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    error.get_or_insert(e);
                }
                Err(_) => {
                    error.get_or_insert(io::Error::other("FUSE reader panicked"));
                }
            }
        }
        error.map_or(Ok(()), Err)
    });
    if let Some(mut fs) = fs.into_inner() {
        fs.destroy();
    }
    result
}
fn prepare(
    fs: &mut impl Filesystem,
    path: &Path,
    config: &Config,
) -> io::Result<(PathBuf, Arc<File>, Option<super::uring::Transport>)> {
    let path = path.canonicalize()?;
    let fd = Arc::new(attach(&path, config)?);
    let mut ring = match super::uring::Transport::preflight() {
        Ok(ring) => ring,
        Err(e) => {
            let _ = detach(&path, &fd, true);
            return Err(e);
        }
    };
    let result = (|| {
        let mut buf = vec![0; wire::BUFFER_SIZE];
        loop {
            let n = receive(&fd, &mut buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "FUSE closed before INIT",
                ));
            }
            if let Some(negotiated) = wire::init(fs, &fd, &buf[..n], ring.is_some())? {
                if !negotiated {
                    if super::uring::Transport::required() {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "kernel did not negotiate FUSE io_uring",
                        ));
                    }
                    if ring.take().is_some() {
                        eprintln!(
                            "argosfs: kernel did not negotiate FUSE io_uring; using read/writev"
                        );
                    }
                }
                return Ok(());
            }
        }
    })();
    if let Err(e) = result {
        let _ = detach(&path, &fd, true);
        return Err(e);
    }
    Ok((path, fd, ring))
}
pub fn mount<FS: Filesystem>(
    mut fs: FS,
    path: impl AsRef<Path>,
    config: &Config,
) -> io::Result<()> {
    let (path, fd, ring) = prepare(&mut fs, path.as_ref(), config)?;
    run(fs, fd, config, &path, ring)
}
pub struct BackgroundSession {
    path: PathBuf,
    fd: Arc<File>,
    thread: Option<JoinHandle<io::Result<()>>>,
}
impl BackgroundSession {
    pub fn notifier(&self) -> Notifier {
        Notifier::new(&self.fd)
    }
    pub fn umount_and_join(mut self) -> io::Result<()> {
        detach(&self.path, &self.fd, false)?;
        self.join()
    }
    fn join(&mut self) -> io::Result<()> {
        self.thread.take().map_or(Ok(()), |h| {
            h.join()
                .map_err(|_| io::Error::other("FUSE session panicked"))?
        })
    }
}
impl Drop for BackgroundSession {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = detach(&self.path, &self.fd, true);
            let _ = self.join();
        }
    }
}
pub fn spawn_mount<FS: Filesystem>(
    mut fs: FS,
    path: impl AsRef<Path>,
    config: &Config,
) -> io::Result<BackgroundSession> {
    let (path, fd, ring) = prepare(&mut fs, path.as_ref(), config)?;
    let cfg = config.clone();
    let mountpoint = path.clone();
    let thread_fd = fd.clone();
    let thread = match thread::Builder::new()
        .name("argosfs-fuse-session".into())
        .spawn(move || run(fs, thread_fd, &cfg, &mountpoint, ring))
    {
        Ok(t) => t,
        Err(e) => {
            let _ = detach(&path, &fd, true);
            return Err(e);
        }
    };
    Ok(BackgroundSession {
        path,
        fd,
        thread: Some(thread),
    })
}
