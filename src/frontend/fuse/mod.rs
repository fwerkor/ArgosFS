//! ArgosFS's Linux FUSE protocol endpoint. The kernel ABI is encoded explicitly;
//! no userspace FUSE library, generated layout or unaligned pointer cast is needed.
use std::{
    ffi::OsStr,
    io,
    path::Path,
    time::{Duration, SystemTime},
};
mod buffer;
pub use buffer::WritePayload;
mod filesystem;
mod notify;
pub use notify::Notifier;
mod reply;
mod session;
mod uring;
mod wire;
pub use filesystem::Filesystem;
pub use reply::*;
pub use session::{mount, spawn_mount, BackgroundSession};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct INodeNo(pub u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct FileHandle(pub u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Generation(pub u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LockOwner(pub u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenFlags(pub i32);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Errno(i32);
impl Errno {
    pub const fn from_i32(value: i32) -> Self {
        Self(if value > 0 && value <= 4095 {
            value
        } else {
            libc::EIO
        })
    }
    pub const EBADF: Self = Self(libc::EBADF);
    pub const EEXIST: Self = Self(libc::EEXIST);
    pub const EFBIG: Self = Self(libc::EFBIG);
    pub const EINVAL: Self = Self(libc::EINVAL);
    pub const EIO: Self = Self(libc::EIO);
    pub const EISDIR: Self = Self(libc::EISDIR);
    pub const ENOSYS: Self = Self(libc::ENOSYS);
    pub const ENOTDIR: Self = Self(libc::ENOTDIR);
    pub const EOPNOTSUPP: Self = Self(libc::EOPNOTSUPP);
    pub const EOVERFLOW: Self = Self(libc::EOVERFLOW);
    pub const ERANGE: Self = Self(libc::ERANGE);
    pub const EROFS: Self = Self(libc::EROFS);
    pub const NO_XATTR: Self = Self(libc::ENODATA);
}
macro_rules! flags {
    ($name:ident, $ty:ty, {$($flag:ident = $value:expr),* $(,)?}) => {
        #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
        pub struct $name(pub(crate) $ty);
        impl $name {
            $(pub const $flag: Self = Self($value);)*
            pub const fn empty() -> Self { Self(0) }
            pub const fn bits(self) -> $ty { self.0 }
            pub const fn is_empty(self) -> bool { self.0 == 0 }
        }
        impl std::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
        }
        impl std::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: Self) { self.0 |= rhs.0; }
        }
    }
}
flags!(InitFlags, u64, {
    FUSE_DONT_MASK = 1 << 6,
    FUSE_DO_READDIRPLUS = 1 << 13,
    FUSE_READDIRPLUS_AUTO = 1 << 14,
    FUSE_WRITEBACK_CACHE = 1 << 16,
    FUSE_POSIX_ACL = 1 << 20,
    FUSE_HAS_SYNCFS = 1 << 44,
});
flags!(FopenFlags, u32, { FOPEN_DIRECT_IO = 1, FOPEN_KEEP_CACHE = 2 });
flags!(RenameFlags, u32, { RENAME_NOREPLACE = 1, RENAME_EXCHANGE = 2 });
flags!(AccessFlags, i32, {});
flags!(WriteFlags, u32, {});
flags!(CopyFileRangeFlags, u64, {});
flags!(BsdFileFlags, u32, {});
#[derive(Clone, Copy, Debug)]
pub enum TimeOrNow {
    SpecificTime(SystemTime),
    Now,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileType {
    NamedPipe,
    CharDevice,
    BlockDevice,
    Directory,
    RegularFile,
    Symlink,
    Socket,
}
impl FileType {
    fn mode(self) -> u32 {
        match self {
            Self::NamedPipe => libc::S_IFIFO,
            Self::CharDevice => libc::S_IFCHR,
            Self::BlockDevice => libc::S_IFBLK,
            Self::Directory => libc::S_IFDIR,
            Self::RegularFile => libc::S_IFREG,
            Self::Symlink => libc::S_IFLNK,
            Self::Socket => libc::S_IFSOCK,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct FileAttr {
    pub ino: INodeNo,
    pub size: u64,
    pub blocks: u64,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub crtime: SystemTime,
    pub kind: FileType,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}
#[derive(Clone, Copy, Debug)]
pub struct Request {
    uid: u32,
    gid: u32,
    pid: u32,
}
impl Request {
    pub fn uid(&self) -> u32 {
        self.uid
    }
    pub fn gid(&self) -> u32 {
        self.gid
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MountOption {
    FSName(String),
    RO,
    NoSuid,
    Suid,
    NoDev,
    Dev,
    NoExec,
    Exec,
    NoAtime,
    Atime,
    Sync,
    Async,
    DirSync,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionACL {
    #[default]
    Owner,
    RootAndOwner,
    All,
}
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub mount_options: Vec<MountOption>,
    pub acl: SessionACL,
    pub n_threads: Option<usize>,
}
pub struct KernelConfig {
    notifier: Notifier,
    supported: u64,
    enabled: u64,
    max_write: u32,
    max_readahead: u32,
    kernel_readahead: u32,
    max_background: u16,
    congestion_threshold: u16,
}
impl KernelConfig {
    pub fn notifier(&self) -> Notifier {
        self.notifier.clone()
    }
    pub fn add_capabilities(&mut self, flags: InitFlags) -> Result<(), InitFlags> {
        let missing = flags.0 & !self.supported;
        if missing != 0 {
            return Err(InitFlags(missing));
        }
        self.enabled |= flags.0;
        Ok(())
    }
    pub fn set_max_write(&mut self, n: u32) -> Result<u32, u32> {
        if n == 0 || n > wire::MAX_WRITE as u32 {
            return Err(wire::MAX_WRITE as u32);
        }
        Ok(std::mem::replace(&mut self.max_write, n))
    }
    pub fn set_max_readahead(&mut self, n: u32) -> Result<u32, u32> {
        if n > self.kernel_readahead {
            return Err(self.kernel_readahead);
        }
        Ok(std::mem::replace(&mut self.max_readahead, n))
    }
    pub fn set_max_background(&mut self, n: u16) -> Result<u16, u16> {
        if n == 0 {
            return Err(1);
        }
        Ok(std::mem::replace(&mut self.max_background, n))
    }
    pub fn set_congestion_threshold(&mut self, n: u16) -> Result<u16, u16> {
        if n == 0 || n > self.max_background {
            return Err(self.max_background);
        }
        Ok(std::mem::replace(&mut self.congestion_threshold, n))
    }
}
