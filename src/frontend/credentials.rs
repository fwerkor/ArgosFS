//! Authenticate FUSE supplementary groups while the request is live.
use std::{
    ffi::CString,
    io::Read,
    os::fd::{AsRawFd, FromRawFd},
};

pub(in crate::frontend) fn read_proc_status(pid: u32) -> Option<String> {
    let proc_dir = std::fs::File::open(format!("/proc/{pid}")).ok()?;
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
