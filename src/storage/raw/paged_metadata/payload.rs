//! Deferred payload durability is part of the same certified transaction as
//! metadata, never a second independently published data generation.
use crate::{
    backend::StorageBackend,
    error::{ArgosError, Result},
};
use std::collections::BTreeMap;

pub(super) struct PendingPayload {
    pub disk: String,
    pub offset: u64,
    pub length: u64,
    /// The deferred payload and its timeout worker share this immutable
    /// allocation. Cloning the Arc preserves timeout ownership without
    /// copying the complete shard for every write batch.
    pub bytes: std::sync::Arc<[u8]>,
}

/// Readback of freshly staged payload before the metadata that references it
/// is published.
///
/// The caller decides how much to cover. Every staged shard was hashed when
/// it was encoded and that digest is certified, so skipping an extent only
/// defers detection to the next read or scrub; it does not weaken the format.
/// Draining a deferred group repeats the whole dirty payload, which is a
/// second full pass over data the caller just wrote, so the drain samples.
pub(super) fn verify_batch_sampled(
    backend: &dyn StorageBackend,
    disk: &String,
    batch: &[(u64, u64, &[u8])],
    every: usize,
) -> Result<()> {
    let every = every.max(1);
    if every == 1 {
        return verify_batch(backend, disk, batch);
    }
    // Dirty buffered pages cannot reliably be evicted. Flush before the
    // sampled readback, just as for full verification, so the comparison
    // checks persisted data before publishing its referencing metadata.
    backend.flush_device(disk)?;
    let mut sorted = batch
        .iter()
        .step_by(every)
        .copied()
        .collect::<Vec<(u64, u64, &[u8])>>();
    sorted.sort_unstable_by_key(|(offset, _, _)| *offset);
    read_back_sorted(backend, disk, &sorted)
}

pub(super) fn verify_batch(
    backend: &dyn StorageBackend,
    disk: &String,
    batch: &[(u64, u64, &[u8])],
) -> Result<()> {
    backend.flush_device(disk)?;
    let mut sorted = batch.to_vec();
    sorted.sort_unstable_by_key(|(offset, _, _)| *offset);
    read_back_sorted(backend, disk, &sorted)
}

/// Re-read already-flushed extents and compare them with the staged bytes.
/// Adjacent extents are merged into one pread64 so a sequential write does not
/// turn into one syscall per 64 KiB block.
fn read_back_sorted(
    backend: &dyn StorageBackend,
    disk: &String,
    sorted: &[(u64, u64, &[u8])],
) -> Result<()> {
    const MAX_READBACK: usize = 4 * 1024 * 1024;
    let mut start = 0;
    let mut actual = Vec::new();
    while start < sorted.len() {
        let (offset, length, expected) = sorted[start];
        let mut end = start + 1;
        let mut extent_end = offset
            .checked_add(length)
            .ok_or_else(|| ArgosError::CorruptedMetadata("readback extent overflow".into()))?;
        let mut size = expected.len();
        while end < sorted.len() {
            let (next_offset, next_length, next_data) = sorted[end];
            if next_offset != extent_end
                || offset.checked_add(size as u64) != Some(next_offset)
                || size.saturating_add(next_data.len()) > MAX_READBACK
            {
                break;
            }
            extent_end = next_offset
                .checked_add(next_length)
                .ok_or_else(|| ArgosError::CorruptedMetadata("readback extent overflow".into()))?;
            size += next_data.len();
            end += 1;
        }
        let _ = backend.drop_cache(disk, offset, extent_end - offset);
        actual.resize(size, 0);
        backend.read_shard_at(disk, offset, &mut actual)?;
        let mut at = 0;
        for (_, _, expected) in &sorted[start..end] {
            if &actual[at..at + expected.len()] != *expected {
                return Err(ArgosError::Checksum(
                    "staged object shard readback mismatch".into(),
                ));
            }
            at += expected.len();
        }
        start = end;
    }
    Ok(())
}

/// A raw EIO is not proof of a member outage: require an independent
/// failed read before treating an unpublished payload failure as retryable.
pub(super) fn classify_member_error(
    backend: &dyn StorageBackend,
    disk: &String,
    error: ArgosError,
) -> ArgosError {
    if matches!(error, ArgosError::Io(_)) && error.is_fatal_device_error() {
        let offset = crate::storage::raw::format::PRIMARY_SUPERBLOCK_OFFSET;
        let _ = backend.drop_cache(disk, offset, 4096);
        if backend
            .read_at(disk, offset, &mut [0; 4096])
            .is_err_and(|probe| probe.is_fatal_device_error())
        {
            return ArgosError::DeviceFailed {
                disk_id: disk.clone(),
                reason: error.to_string(),
            };
        }
    }
    error
}

pub(super) fn member_unavailable(error: &ArgosError) -> bool {
    matches!(
        error,
        ArgosError::DeviceFailed { .. } | ArgosError::MissingDevice(_)
    )
}

/// Verify the dirty payload of one deferred group.
///
/// `every` follows the same policy as the write path: the first extent on
/// each device is always covered, so corruption affecting the sampled writes is
/// detected before publication, while a sequential write
/// does not pay a second full pass over everything it just wrote. A zero
/// stride skips readback, never the per-device durability barrier.
pub(super) fn verify_pending(
    backend: &dyn StorageBackend,
    payloads: &[PendingPayload],
    every: usize,
    replay: bool,
) -> Result<()> {
    let mut batches = BTreeMap::<&String, Vec<(u64, u64, std::sync::Arc<[u8]>)>>::new();
    for p in payloads {
        batches.entry(&p.disk).or_default().push((
            p.offset,
            p.length,
            std::sync::Arc::clone(&p.bytes),
        ));
    }
    let persist = |disk: &String, batch: &[(u64, u64, std::sync::Arc<[u8]>)]| {
        let result = (|| {
            if replay {
                // A failed buffered flush may have discarded dirty pages and
                // a later flush alone may succeed. Reissue the retained bytes
                // to the still-private extents and verify them before publishing.
                let writes = batch
                    .iter()
                    .map(|(offset, _, data)| (*offset, std::sync::Arc::clone(data)))
                    .collect::<Vec<_>>();
                backend.write_shared_shard_batch(disk, &writes)?;
                let batch = batch
                    .iter()
                    .map(|(offset, length, data)| (*offset, *length, &**data))
                    .collect::<Vec<_>>();
                verify_batch(backend, disk, &batch)
            } else if every == 0 {
                backend.flush_device(disk)
            } else {
                let batch = batch
                    .iter()
                    .map(|(offset, length, data)| (*offset, *length, &**data))
                    .collect::<Vec<_>>();
                verify_batch_sampled(backend, disk, &batch, every)
            }
        })();
        result.map_err(|error| classify_member_error(backend, disk, error))
    };
    if batches.len() <= 1 {
        for (disk, batch) in batches {
            persist(disk, &batch)?;
        }
        return Ok(());
    }
    std::thread::scope(|scope| {
        let jobs = batches
            .into_iter()
            .map(|(disk, batch)| scope.spawn(move || persist(disk, &batch)))
            .collect::<Vec<_>>();
        let mut first = None;
        for job in jobs {
            let result = job.join().unwrap_or_else(|_| {
                Err(ArgosError::Message("managed data verifier panicked".into()))
            });
            if let Err(e) = result {
                if first
                    .as_ref()
                    .is_none_or(|previous| member_unavailable(previous) && !member_unavailable(&e))
                {
                    first = Some(e);
                }
            }
        }
        first.map_or(Ok(()), Err)
    })
}
