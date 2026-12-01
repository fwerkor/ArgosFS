//! Transfer large WRITE request storage to the transaction worker instead of
//! copying it. Small requests retain the reader buffer to avoid amplification.
use super::wire::BUFFER_SIZE;
use parking_lot::Mutex;
use std::{
    ops::{Deref, Range},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

const MAX_RETAINED: usize = 16;

#[derive(Default)]
pub(super) struct BufferPool {
    idle: Mutex<Vec<Vec<u8>>>,
    leased: AtomicUsize,
}

impl BufferPool {
    pub(super) fn take(&self) -> Vec<u8> {
        self.idle
            .lock()
            .pop()
            .unwrap_or_else(|| vec![0; BUFFER_SIZE])
    }
    fn reserve(&self) -> bool {
        self.leased
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_RETAINED).then_some(n + 1)
            })
            .is_ok()
    }
    fn put(&self, mut buf: Vec<u8>) {
        let mut pool = self.idle.lock();
        if pool.len() < MAX_RETAINED {
            buf.resize(BUFFER_SIZE, 0);
            pool.push(buf);
        }
        self.leased.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Owned data slice. The backing receive buffer is never reused before the
/// transaction has released the payload; no borrowed kernel buffer escapes.
pub struct WritePayload {
    bytes: Vec<u8>,
    range: Range<usize>,
    pool: Option<Arc<BufferPool>>,
}
impl WritePayload {
    pub(super) fn receive(
        buf: &mut Vec<u8>,
        range: Range<usize>,
        pool: Option<&Arc<BufferPool>>,
    ) -> Self {
        if let Some(pool) =
            pool.filter(|p| range.len() >= 256 * 1024 && buf.len() == BUFFER_SIZE && p.reserve())
        {
            Self {
                bytes: std::mem::replace(buf, pool.take()),
                range,
                pool: Some(pool.clone()),
            }
        } else {
            Self::from(buf[range].to_vec())
        }
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.range.clone()]
    }
}
impl From<Vec<u8>> for WritePayload {
    fn from(bytes: Vec<u8>) -> Self {
        let range = 0..bytes.len();
        Self {
            bytes,
            range,
            pool: None,
        }
    }
}
impl Deref for WritePayload {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}
impl Drop for WritePayload {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool {
            pool.put(std::mem::take(&mut self.bytes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_frame_transfers_original_allocation_and_recycles_after_last_use() {
        let pool = Arc::new(BufferPool::default());
        let mut frame = pool.take();
        let ptr = frame.as_ptr();
        let offset = 80;
        frame[offset..offset + 512 * 1024].fill(0x81);
        let data = WritePayload::receive(&mut frame, offset..offset + 512 * 1024, Some(&pool));
        assert_eq!(data.as_ptr(), unsafe { ptr.add(offset) });
        assert_ne!(frame.as_ptr(), ptr);
        frame.fill(0x23);
        assert!(data.iter().all(|&b| b == 0x81));
        assert!(pool.idle.lock().is_empty());
        drop(data);
        let recycled = pool.take();
        assert_eq!(recycled.as_ptr(), ptr);
    }
    #[test]
    fn small_frame_does_not_retain_full_receive_buffer() {
        let pool = Arc::new(BufferPool::default());
        let mut frame = pool.take();
        let ptr = frame.as_ptr();
        frame[80..83].copy_from_slice(b"abc");
        let data = WritePayload::receive(&mut frame, 80..83, Some(&pool));
        assert_eq!(frame.as_ptr(), ptr);
        assert_eq!(data.as_slice(), b"abc");
        assert_eq!(data.bytes.capacity(), 3);
    }
    #[test]
    fn excess_outstanding_leases_fall_back_to_compact_copy() {
        let pool = Arc::new(BufferPool::default());
        let mut frame = pool.take();
        let leases: Vec<_> = (0..MAX_RETAINED)
            .map(|_| WritePayload::receive(&mut frame, 80..80 + 256 * 1024, Some(&pool)))
            .collect();
        let ptr = frame.as_ptr();
        let excess = WritePayload::receive(&mut frame, 80..80 + 256 * 1024, Some(&pool));
        assert_eq!(frame.as_ptr(), ptr);
        assert!(excess.pool.is_none());
        assert_eq!(pool.leased.load(Ordering::Relaxed), MAX_RETAINED);
        drop(leases);
        assert_eq!(pool.leased.load(Ordering::Relaxed), 0);
        assert_eq!(pool.idle.lock().len(), MAX_RETAINED);
    }
}
