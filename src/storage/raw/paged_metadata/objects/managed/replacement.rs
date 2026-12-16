//! Rebuild the exact encoded bytes of current physical placements onto a
//! blank replacement by traversing the unified `BlockPtr` block tree top-down
//! (with optional `birth_txid` filtering for ZFS-style incremental resilver).
//! Object IDs, codec, encryption epoch, offsets and snapshot references remain
//! unchanged. No plaintext key is required.
use super::*;
use crate::backend::StorageBackend;
use crate::data::erasure::RsCodec;

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct ReplacementReport {
    pub objects: u64,
    pub bytes: u64,
    pub retired_extents_skipped: u64,
}

impl ManagedObjectGraph {
    pub(super) fn rebuild_missing_member(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        if !self.degraded
            || self.available_members.contains(disk)
            || !self.regions.contains_key(disk)
        {
            return Err(invalid("replacement requires a missing configured member"));
        }
        self.rebuild_member_shards_since(disk, destination, false, None)
    }

    /// Copy a present member's current data shards into the same logical slot
    /// on a blank device. A shard that cannot be read or verified falls back
    /// to Reed-Solomon reconstruction from the surviving members.
    pub(super) fn copy_member_shards(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
    ) -> Result<ReplacementReport> {
        if self.degraded
            || !self.available_members.contains(disk)
            || !self.regions.contains_key(disk)
        {
            return Err(invalid("slot copy requires a present configured member"));
        }
        self.rebuild_member_shards_since(disk, destination, true, None)
    }

    /// Top-down `BlockPtr` traversal across all live and snapshot views.
    /// When `min_birth_txid` is `Some(tx)`, entire `NodeBody` subtrees whose
    /// `max_birth_txid < tx` are pruned in O(1).
    pub(super) fn rebuild_member_shards_since(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
        copy_source: bool,
        min_birth_txid: Option<u64>,
    ) -> Result<ReplacementReport> {
        let target = disk.to_string();
        let source = &*self.graph.tree.backend;
        let mut report = ReplacementReport::default();
        let mut batch: Vec<(u64, Vec<u8>)> = Vec::new();

        let flush_batch = |batch: &mut Vec<(u64, Vec<u8>)>| -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let writes = batch
                .iter()
                .map(|(offset, bytes)| (*offset, bytes.as_slice()))
                .collect::<Vec<_>>();
            destination.write_batch(&target, &writes)?;
            destination.flush_device(&target)?;
            for (offset, expected) in batch.iter() {
                let _ = destination.drop_cache(&target, *offset, expected.len() as u64);
                let mut actual = vec![0; expected.len()];
                destination.read_at(&target, *offset, &mut actual)?;
                if actual != *expected {
                    return Err(ArgosError::Checksum(
                        "replacement shard readback mismatch".into(),
                    ));
                }
            }
            batch.clear();
            Ok(())
        };

        self.graph.visit_all_data_blocks(min_birth_txid, |db| {
            let ptr = &db.ptr;
            let Some(shard) = ptr.shard_for_disk(disk) else {
                return Ok(());
            };
            let slot = usize::from(shard.slot);
            let shard_size = ptr.shard_size as usize;
            let copied = copy_source
                .then(|| {
                    let mut bytes = vec![0; shard_size];
                    source
                        .read_at(&target, shard.offset, &mut bytes)
                        .ok()
                        .filter(|()| ptr.digest_alg.digest(&bytes) == shard.digest)
                        .map(|()| bytes)
                })
                .flatten();
            let bytes = match copied {
                Some(bytes) => bytes,
                None => {
                    let k = usize::from(ptr.k);
                    let m = usize::from(ptr.m);
                    // The target is never a reconstruction input. Read the
                    // data shards first, then only enough verified parity to
                    // reach k surviving shards (including retries/fallback).
                    let shards = self.read_shards_ptr_excluding(ptr, Some(k), Some(slot))?;
                    let mut restored = RsCodec::reconstruct_cached(k, m, shards)?;
                    for (actual, expected) in restored.iter().zip(&ptr.shards) {
                        if actual.len() != shard_size
                            || ptr.digest_alg.digest(actual) != expected.digest
                        {
                            return Err(ArgosError::Checksum(format!(
                                "replacement reconstructed shard mismatch for object {}",
                                db.object
                            )));
                        }
                    }
                    std::mem::take(&mut restored[slot])
                }
            };
            if bytes.len() != shard_size || ptr.digest_alg.digest(&bytes) != shard.digest {
                return Err(ArgosError::Checksum(format!(
                    "replacement shard mismatch for object {}",
                    db.object
                )));
            }
            report.objects = report
                .objects
                .checked_add(1)
                .ok_or_else(|| corrupt("replacement object count overflow"))?;
            report.bytes = report
                .bytes
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| corrupt("replacement byte count overflow"))?;
            batch.push((shard.offset, bytes));
            if batch.len() >= 64 {
                flush_batch(&mut batch)?;
            }
            Ok(())
        })?;
        flush_batch(&mut batch)?;
        Ok(report)
    }
}
