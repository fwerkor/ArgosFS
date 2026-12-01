//! Optional Linux FUSE-over-io_uring (ABI 7.42+). One reactor owns the ring
//! and its registered slots. Filesystem workers return owned replies through
//! a completion channel; no worker can modify a buffer owned by the kernel.
use super::{reply::ReplyTarget, wire, *};
use io_uring::{cqueue, opcode, register::Probe, squeue::Entry128, types, IoUring};
use parking_lot::RwLock;
use std::{
    fs::File,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

const HEADER_SIZE: usize = 288;
const OP_HEADER: usize = 128;
const ENT_HEADER: usize = 256;
const MAX_SLOTS: usize = 256;
const REGISTER: u32 = 1;
const COMMIT_AND_FETCH: u32 = 2;
const WAKE: u64 = u64::MAX;
const CANCEL: u64 = u64::MAX - 1;

type Ring = IoUring<Entry128, cqueue::Entry>;
const _: () = assert!(std::mem::size_of::<Entry128>() == 128);

fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EPROTO)
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(bytes[at..at + 8].try_into().unwrap())
}
fn put32(bytes: &mut [u8], at: usize, n: u32) {
    bytes[at..at + 4].copy_from_slice(&n.to_ne_bytes());
}
fn put64(bytes: &mut [u8], at: usize, n: u64) {
    bytes[at..at + 8].copy_from_slice(&n.to_ne_bytes());
}

fn cpu_count(s: &str) -> io::Result<usize> {
    // The original kernel ring ABI uses num_possible_cpus() queues and
    // indexes them by CPU number. Decline sparse or excessively large sets.
    let mut next = 0usize;
    for range in s.trim().split(',') {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        let first: usize = first.parse().map_err(|_| invalid())?;
        let last: usize = last.parse().map_err(|_| invalid())?;
        if first != next || last < first || last >= MAX_SLOTS {
            return Err(invalid());
        }
        next = last + 1;
    }
    if next == 0 {
        return Err(invalid());
    }
    Ok(next)
}

#[repr(C)]
struct IoVec {
    base: usize,
    len: usize,
}

struct Slot {
    header: Box<[u8; HEADER_SIZE]>,
    payload: Box<[u8]>,
    iov: Box<[IoVec; 2]>,
    qid: u16,
    pending: bool,
    unique: Option<u64>,
}
impl Slot {
    fn new(qid: u16) -> Self {
        let mut header = Box::new([0; HEADER_SIZE]);
        let mut payload = vec![0; wire::BUFFER_SIZE].into_boxed_slice();
        let iov = Box::new([
            IoVec {
                base: header.as_mut_ptr() as usize,
                len: HEADER_SIZE,
            },
            IoVec {
                base: payload.as_mut_ptr() as usize,
                len: payload.len(),
            },
        ]);
        Self {
            header,
            payload,
            iov,
            qid,
            pending: false,
            unique: None,
        }
    }

    fn request(&self, frame: &mut Vec<u8>) -> io::Result<bool> {
        let h = &self.header[..];
        let payload_len = u32_at(h, ENT_HEADER + 16) as usize;
        if payload_len > self.payload.len()
            || h[36..38] != [0, 0]
            || u64_at(h, 8) == 0
            || u64_at(h, ENT_HEADER + 8) == 0
        {
            return Err(invalid());
        }
        let Some(prefix) = wire::ring_prefix(u32_at(h, 4)) else {
            return Ok(false);
        };
        let n = 40 + prefix + payload_len;
        if n > wire::BUFFER_SIZE {
            return Err(invalid());
        }
        // The original ring ABI does not supply the ordinary in_header.len.
        // Reconstruct it from the supported operation's fixed ABI prefix.
        frame.resize(n, 0);
        frame[..40].copy_from_slice(&h[..40]);
        put32(frame, 0, n as u32);
        frame[40..40 + prefix].copy_from_slice(&h[OP_HEADER..OP_HEADER + prefix]);
        frame[40 + prefix..].copy_from_slice(&self.payload[..payload_len]);
        Ok(true)
    }

    fn response(&mut self, unique: u64, error: i32, data: &[u8]) -> io::Result<()> {
        if self.pending
            || self.unique != Some(unique)
            || data.len() > self.payload.len()
            || !(0..=4095).contains(&error)
            || (error != 0 && !data.is_empty())
        {
            return Err(invalid());
        }
        put32(&mut self.header[..], 0, (16 + data.len()) as u32);
        put32(&mut self.header[..], 4, (-error) as u32);
        put64(&mut self.header[..], 8, unique);
        put32(&mut self.header[..], ENT_HEADER + 16, data.len() as u32);
        self.payload[..data.len()].copy_from_slice(data);
        Ok(())
    }
}

fn command(fd: &File, slot: &Slot, index: usize, commit: Option<u64>) -> Entry128 {
    let mut cmd = [0u8; 80];
    put64(&mut cmd, 8, commit.unwrap_or(0));
    cmd[16..18].copy_from_slice(&slot.qid.to_ne_bytes());
    let mut entry = opcode::UringCmd80::new(
        types::Fd(fd.as_raw_fd()),
        if commit.is_some() {
            COMMIT_AND_FETCH
        } else {
            REGISTER
        },
    )
    .cmd(cmd)
    .addr(Some(slot.iov.as_ptr() as u64))
    .build()
    .user_data(index as u64);
    // io-uring 0.7 exposes the command and addr but not sqe.len. Linux's
    // fuse REGISTER requires len=2 (two iovecs). Entry128 is repr(C)
    // with the UAPI io_uring_sqe at offset zero; len is at byte 24.
    // Only this initialized u32 field is changed, no padding is read.
    unsafe {
        std::ptr::write_unaligned(
            (&mut entry as *mut Entry128)
                .cast::<u8>()
                .add(24)
                .cast::<u32>(),
            2,
        );
    }
    entry
}

struct Completion {
    index: usize,
    unique: u64,
    error: i32,
    data: Vec<u8>,
}
pub(super) struct ReplyChannel {
    index: usize,
    sender: mpsc::Sender<Completion>,
    wake: Arc<OwnedFd>,
}
impl ReplyChannel {
    pub(super) fn complete(&self, unique: u64, error: i32, bytes: &[u8]) -> io::Result<()> {
        self.sender
            .send(Completion {
                index: self.index,
                unique,
                error,
                data: bytes.to_vec(),
            })
            .map_err(|_| io::Error::from_raw_os_error(libc::ENOTCONN))?;
        let n = 1u64.to_ne_bytes();
        loop {
            let rc = unsafe { libc::write(self.wake.as_raw_fd(), n.as_ptr().cast(), n.len()) };
            if rc == 8 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(e);
        }
    }
}
pub(super) struct Transport {
    ring: Ring,
    slots: Vec<Slot>,
    wake: Arc<OwnedFd>,
    sender: mpsc::Sender<Completion>,
    receiver: mpsc::Receiver<Completion>,
    // If a broken kernel prevents cancellation, keep outstanding registered
    // memory alive rather than allowing a late kernel write into freed memory.
    submitted: bool,
}
impl Transport {
    pub(super) fn required() -> bool {
        std::env::var("ARGOSFS_FUSE_URING").as_deref() == Ok("required")
    }
    pub(super) fn preflight() -> io::Result<Option<Self>> {
        if !matches!(
            std::env::var("ARGOSFS_FUSE_URING").as_deref(),
            Ok("1" | "required")
        ) {
            return Ok(None);
        }
        match Self::prepare() {
            Ok(t) => Ok(Some(t)),
            Err(e) if !Self::required() => {
                eprintln!("argosfs: FUSE io_uring unavailable ({e}); using read/writev");
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
    fn prepare() -> io::Result<Self> {
        let enabled = std::fs::read_to_string("/sys/module/fuse/parameters/enable_uring")?;
        if enabled.trim() != "Y" && enabled.trim() != "1" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "kernel enable_uring is disabled",
            ));
        }
        let cpus = cpu_count(&std::fs::read_to_string(
            "/sys/devices/system/cpu/possible",
        )?)?;
        let depth = if cpus <= MAX_SLOTS / 2 { 2 } else { 1 };
        let count = cpus * depth;
        let ring = Ring::builder().build((count + 2).next_power_of_two() as u32)?;
        let mut probe = Probe::new();
        ring.submitter().register_probe(&mut probe)?;
        if !probe.is_supported(opcode::UringCmd80::CODE) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "IORING_OP_URING_CMD",
            ));
        }
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(io::Error::last_os_error());
        }
        let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(wake) });
        let (sender, receiver) = mpsc::channel();
        let slots = (0..count).map(|n| Slot::new((n / depth) as u16)).collect();
        Ok(Self {
            ring,
            slots,
            wake,
            sender,
            receiver,
            submitted: false,
        })
    }

    fn push(&mut self, entry: Entry128) -> io::Result<()> {
        // Every slot has at most one pending command, plus one wake poll.
        // SQ size is chosen to hold all of these even before submission.
        unsafe { self.ring.submission().push(&entry) }
            .map_err(|_| io::Error::other("FUSE ring submission queue full"))
    }
    fn poll_replies(&mut self) -> io::Result<()> {
        self.push(
            Entry128::from(
                opcode::PollAdd::new(types::Fd(self.wake.as_raw_fd()), libc::POLLIN as u32).build(),
            )
            .user_data(WAKE),
        )
    }
    fn drain_wake(&self) -> io::Result<()> {
        let mut value = 0u64;
        loop {
            let n =
                unsafe { libc::read(self.wake.as_raw_fd(), (&mut value as *mut u64).cast(), 8) };
            if n == 8 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(e);
        }
    }
    fn submit(&mut self, wait: usize) -> io::Result<()> {
        loop {
            match self.ring.submit_and_wait(wait) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    fn submit_slot(&mut self, fd: &File, index: usize, commit: Option<u64>) -> io::Result<()> {
        let entry = command(fd, &self.slots[index], index, commit);
        self.push(entry)?;
        self.slots[index].pending = true;
        self.slots[index].unique = None;
        Ok(())
    }

    pub(super) fn run<FS: Filesystem>(
        &mut self,
        fs: &RwLock<Option<FS>>,
        fd: &Arc<File>,
        config: &Config,
        owner: u32,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        for index in 0..self.slots.len() {
            self.submit_slot(fd, index, None)?;
        }
        self.poll_replies()?;
        self.submitted = true;
        self.submit(0)?;
        eprintln!(
            "argosfs: FUSE io_uring registered {} slots",
            self.slots.len()
        );
        let mut frame = Vec::with_capacity(wire::BUFFER_SIZE);
        let mut processed = 0u64;
        while !stop.load(Ordering::Acquire) {
            // The wake poll ensures delayed filesystem worker replies wake an
            // idle reactor even when no new kernel request arrives.
            let ts = types::Timespec::new().nsec(100_000_000);
            let args = types::SubmitArgs::new().timespec(&ts);
            match self.ring.submitter().submit_with_args(1, &args) {
                Ok(_) => {}
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.raw_os_error() == Some(libc::ETIME) => {}
                Err(e) => return Err(e),
            }
            let events: Vec<_> = self
                .ring
                .completion()
                .map(|e| (e.user_data(), e.result()))
                .collect();
            for &(id, _) in &events {
                if id == WAKE {
                    continue;
                }
                let slot = self.slots.get_mut(id as usize).ok_or_else(invalid)?;
                if !slot.pending {
                    return Err(invalid());
                }
                slot.pending = false;
            }
            for (id, result) in events {
                if id == WAKE {
                    if result < 0 {
                        return Err(io::Error::from_raw_os_error(-result));
                    }
                    self.drain_wake()?;
                    self.poll_replies()?;
                    continue;
                }
                let index = id as usize;
                let slot = self.slots.get_mut(index).ok_or_else(invalid)?;
                if result < 0 {
                    if matches!(-result, libc::ENOTCONN | libc::ECONNABORTED | libc::ENODEV) {
                        return Self::check_usage(processed);
                    }
                    return Err(io::Error::from_raw_os_error(-result));
                }
                let unique = u64_at(&slot.header[..], 8);
                processed = processed.saturating_add(1);
                slot.unique = Some(unique);
                let target = ReplyTarget::Ring(Arc::new(ReplyChannel {
                    index,
                    sender: self.sender.clone(),
                    wake: self.wake.clone(),
                }));
                if !slot.request(&mut frame)? {
                    target.send(unique, libc::ENOSYS, &[])?;
                    continue;
                }
                if let Some(unique) = wire::destroy_request(&frame)? {
                    if let Some(mut fs) = fs.write().take() {
                        fs.destroy();
                    }
                    target.send(unique, 0, &[])?;
                    continue;
                }
                let guard = fs.read();
                if let Some(fs) = guard.as_ref() {
                    let n = frame.len();
                    wire::dispatch(fs, &target, &mut frame, n, None, config.acl, owner)?;
                } else {
                    target.send(unique, libc::EIO, &[])?;
                }
            }
            while let Ok(c) = self.receiver.try_recv() {
                let slot = self.slots.get_mut(c.index).ok_or_else(invalid)?;
                slot.response(c.unique, c.error, &c.data)?;
                let commit_id = u64_at(&slot.header[..], ENT_HEADER + 8);
                self.submit_slot(fd, c.index, Some(commit_id))?;
            }
        }
        Self::check_usage(processed)
    }

    fn check_usage(processed: u64) -> io::Result<()> {
        eprintln!("argosfs: FUSE io_uring handled {processed} requests");
        if processed == 0 && Self::required() {
            return Err(io::Error::other(
                "required FUSE io_uring processed no requests",
            ));
        }
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        if !self.submitted {
            return;
        }
        // Cancellation is required before freeing the buffers referenced by
        // in-flight commands. Track completions even on error/abort paths.
        let cancel =
            Entry128::from(opcode::AsyncCancel2::new(types::CancelBuilder::any().all()).build())
                .user_data(CANCEL);
        let _ = self.push(cancel);
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while self.slots.iter().any(|s| s.pending) && std::time::Instant::now() < until {
            let ts = types::Timespec::new().nsec(100_000_000);
            let args = types::SubmitArgs::new().timespec(&ts);
            let _ = self.ring.submitter().submit_with_args(1, &args);
            for e in self.ring.completion() {
                if let Some(slot) = self.slots.get_mut(e.user_data() as usize) {
                    slot.pending = false;
                }
            }
        }
        if self.slots.iter().any(|s| s.pending) {
            eprintln!("argosfs: FUSE ring cancellation incomplete; retaining registered buffers until process exit");
            std::mem::forget(std::mem::take(&mut self.slots));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_sets_and_slot_budget() {
        assert_eq!(cpu_count("0-79\n").unwrap(), 80);
        assert_eq!(cpu_count("0-3,4-7").unwrap(), 8);
        for s in ["", "0,2", "0-256", "3-1"] {
            assert!(cpu_count(s).is_err(), "{s}");
        }
    }
    #[test]
    fn command_fields_follow_linux_sqe128_abi() {
        let fd = File::open("/dev/null").unwrap();
        let slot = Slot::new(13);
        let entry = command(&fd, &slot, 5, None);
        // Read only initialized fields, not the C struct's padding.
        let ptr = (&entry as *const Entry128).cast::<u8>();
        let read32 = |offset: usize| unsafe { ptr.add(offset).cast::<u32>().read_unaligned() };
        let read64 = |offset: usize| unsafe { ptr.add(offset).cast::<u64>().read_unaligned() };
        assert_eq!(read32(8), REGISTER);
        assert_eq!(read64(16), slot.iov.as_ptr() as u64);
        assert_eq!(read32(24), 2);
        assert_eq!(read64(32), 5);
        assert_eq!(read32(64) & 0xffff, 13);
        let entry = command(&fd, &slot, 5, Some(123));
        let ptr = (&entry as *const Entry128).cast::<u8>();
        assert_eq!(
            unsafe { ptr.add(8).cast::<u32>().read_unaligned() },
            COMMIT_AND_FETCH
        );
        assert_eq!(unsafe { ptr.add(56).cast::<u64>().read_unaligned() }, 123);
    }

    #[test]
    fn ring_request_and_reply_layout() {
        let mut slot = Slot::new(3);
        put32(&mut slot.header[..], 4, 16);
        put64(&mut slot.header[..], 8, 123);
        put64(&mut slot.header[..], 16, 7);
        put64(&mut slot.header[..], ENT_HEADER + 8, 456);
        put32(&mut slot.header[..], ENT_HEADER + 16, 3);
        put64(&mut slot.header[..], OP_HEADER, 9);
        put32(&mut slot.header[..], OP_HEADER + 16, 3);
        slot.payload[..3].copy_from_slice(b"abc");
        let mut frame = Vec::new();
        assert!(slot.request(&mut frame).unwrap());
        assert_eq!(frame.len(), 83);
        assert_eq!(u32_at(&frame, 0), 83);
        assert_eq!(u64_at(&frame, 40), 9);
        assert_eq!(&frame[80..], b"abc");
        slot.unique = Some(123);
        slot.response(123, 0, b"result").unwrap();
        assert_eq!(u32_at(&slot.header[..], 0), 22);
        assert_eq!(u32_at(&slot.header[..], ENT_HEADER + 16), 6);
        assert_eq!(&slot.payload[..6], b"result");
        assert!(slot.response(124, 0, &[]).is_err());
        slot.pending = true;
        assert!(slot.response(123, 0, &[]).is_err());
    }
}
