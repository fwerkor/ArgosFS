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
    pub bytes: Vec<u8>,
}

pub(super) fn verify_batch(
    backend: &dyn StorageBackend,
    disk: &String,
    batch: &[(u64, u64, &[u8])],
) -> Result<()> {
    backend.flush_device(disk)?;
    const MAX_READBACK: usize = 4 * 1024 * 1024;
    let mut sorted = batch.to_vec();
    sorted.sort_unstable_by_key(|(offset, _, _)| *offset);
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
        backend.read_at(disk, offset, &mut actual)?;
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

pub(super) fn verify_pending(
    backend: &dyn StorageBackend,
    payloads: &[PendingPayload],
) -> Result<()> {
    let mut batches = BTreeMap::<&String, Vec<(u64, u64, &[u8])>>::new();
    for p in payloads {
        batches
            .entry(&p.disk)
            .or_default()
            .push((p.offset, p.length, &p.bytes));
    }
    if batches.len() <= 1 {
        for (disk, batch) in batches {
            verify_batch(backend, disk, &batch)?;
        }
        return Ok(());
    }
    std::thread::scope(|scope| {
        let jobs = batches
            .into_iter()
            .map(|(disk, batch)| scope.spawn(move || verify_batch(backend, disk, &batch)))
            .collect::<Vec<_>>();
        let mut first = None;
        for job in jobs {
            let result = job.join().unwrap_or_else(|_| {
                Err(ArgosError::Message("managed data verifier panicked".into()))
            });
            if let Err(e) = result {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    })
}
