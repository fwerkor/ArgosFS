//! Authenticate FUSE supplementary groups while the request is live.
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::OpenOptionsExt,
    sync::OnceLock,
};

// The root mount daemon outlives initramfs switch_root, which moves /proc
// away from its original root. Pin the procfs mount before accepting requests.
static PROC_ROOT: OnceLock<File> = OnceLock::new();

pub(in crate::frontend) fn pin_procfs() -> io::Result<()> {
    if PROC_ROOT.get().is_none() {
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open("/proc")?;
        if !is_procfs(&root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "/proc is not a procfs mount",
            ));
        }
        // Concurrent initializers may open the same mount; retain only one.
        let _ = PROC_ROOT.set(root);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_procfs(file: &File) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    unsafe {
        libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_type as u64 == libc::PROC_SUPER_MAGIC as u64
    }
}

#[cfg(not(target_os = "linux"))]
fn is_procfs(_: &File) -> bool {
    // Other platforms do not expose Linux /proc/<pid>/status credentials.
    true
}

pub(in crate::frontend) fn read_proc_status(pid: u32) -> Option<String> {
    let root = PROC_ROOT.get()?;
    let pid = CString::new(pid.to_string()).ok()?;
    let fd = unsafe {
        libc::openat(
            root.as_raw_fd(),
            pid.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return None;
    }
    let proc_dir = unsafe { File::from_raw_fd(fd) };
    let name = CString::new("status").ok()?;
    let fd = unsafe {
        libc::openat(
            proc_dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return None;
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut status = String::new();
    file.read_to_string(&mut status).ok()?;
    Some(status)
}

pub(in crate::frontend) fn parse_status_groups_for_identity(
    status: &str,
    uid: u32,
    gid: u32,
) -> Option<Vec<u32>> {
    let fsuid = parse_status_identity(status, "Uid:")?;
    let fsgid = parse_status_identity(status, "Gid:")?;
    if fsuid != uid || fsgid != gid {
        return None;
    }
    Some(parse_status_groups(status))
}

pub(in crate::frontend) fn parse_status_identity(status: &str, key: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_whitespace()
        .last()?
        .parse::<u32>()
        .ok()
}

pub(in crate::frontend) fn parse_status_groups(status: &str) -> Vec<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Groups:"))
        .into_iter()
        .flat_map(str::split_whitespace)
        .filter_map(|value| value.parse::<u32>().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_os = "linux")]
    fn procfs_pin_rejects_a_non_procfs_directory() {
        assert!(!is_procfs(&File::open("/").unwrap()));
        assert!(is_procfs(&File::open("/proc").unwrap()));
    }

    #[test]
    fn proc_status_parsers_handle_missing_invalid_and_live_processes() {
        pin_procfs().unwrap();
        assert!(read_proc_status(std::process::id())
            .unwrap()
            .contains("Uid:"));
        assert!(read_proc_status(u32::MAX).is_none());
        assert!(parse_status_groups_for_identity("Uid:\t1\n", 1, 1).is_none());
        assert!(parse_status_identity("Uid:\tbad\n", "Uid:").is_none());
        assert!(parse_status_identity("Name:\ttest\n", "Uid:").is_none());
        assert!(parse_status_groups("Name:\ttest\n").is_empty());
        assert_eq!(parse_status_groups("Groups:\t1 bad 2\n"), vec![1, 2]);
    }
}
