//! Authenticate FUSE supplementary groups while the request is live.
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::OpenOptionsExt,
};

/// Keep the procfs mount reachable after initramfs moves /proc and switches
/// root. The FUSE daemon itself must stay outside the filesystem it serves.
pub(super) struct ProcStatus(Option<File>);

impl ProcStatus {
    pub(super) fn open() -> Self {
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open("/proc")
            .ok()
            .filter(is_procfs);
        Self(root)
    }

    pub(super) fn read(&self, pid: u32) -> Option<String> {
        let root = self.0.as_ref()?;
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
        let fd = unsafe {
            libc::openat(
                proc_dir.as_raw_fd(),
                c"status".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            return None;
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let mut status = String::new();
        file.read_to_string(&mut status).ok()?;
        Some(status)
    }
}

#[cfg(target_os = "linux")]
fn is_procfs(file: &File) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    unsafe {
        libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) == 0
            && stat.assume_init().f_type == libc::PROC_SUPER_MAGIC
    }
}

#[cfg(not(target_os = "linux"))]
fn is_procfs(_: &File) -> bool {
    // Non-Linux platforms do not expose Linux /proc/<pid>/status credentials.
    false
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
    fn proc_status_rejects_non_procfs() {
        assert!(!is_procfs(&File::open("/").unwrap()));
        assert!(ProcStatus(None).read(std::process::id()).is_none());
    }

    #[test]
    fn proc_status_parsers_handle_missing_invalid_and_live_processes() {
        let proc = ProcStatus::open();
        assert!(proc.read(std::process::id()).unwrap().contains("Uid:"));
        assert!(proc.read(u32::MAX).is_none());
        assert!(parse_status_groups_for_identity("Uid:\t1\n", 1, 1).is_none());
        assert!(parse_status_identity("Uid:\tbad\n", "Uid:").is_none());
        assert!(parse_status_identity("Name:\ttest\n", "Uid:").is_none());
        assert!(parse_status_groups("Name:\ttest\n").is_empty());
        assert_eq!(parse_status_groups("Groups:\t1 bad 2\n"), vec![1, 2]);
    }
}
