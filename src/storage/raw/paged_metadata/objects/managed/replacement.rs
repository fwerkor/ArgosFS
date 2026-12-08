//! Rebuild the exact encoded bytes of current physical placements onto a
//! blank replacement. Object IDs, codec, encryption epoch, offsets and
//! snapshot references remain unchanged. No plaintext key is required.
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
            || self
                .graph
                .tree
                .members
                .iter()
                .any(|m| m.arena.disk_id == disk)
            || !self.regions.contains_key(disk)
        {
            return Err(invalid("replacement requires a missing configured member"));
        }
        self.rebuild_member_shards(disk, destination, false)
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
            || !self
                .graph
                .tree
                .members
                .iter()
                .any(|m| m.arena.disk_id == disk)
            || !self.regions.contains_key(disk)
        {
            return Err(invalid("slot copy requires a present configured member"));
        }
        self.rebuild_member_shards(disk, destination, true)
    }

    fn rebuild_member_shards(
        &self,
        disk: &str,
        destination: &dyn StorageBackend,
        copy_source: bool,
    ) -> Result<ReplacementReport> {
        let target = disk.to_string();
        let source = &*self.graph.tree.backend;
        let mut report = ReplacementReport::default();
        let mut after = None;
        loop {
            let (owners, more) = self.graph.member_placements(disk, after, 64)?;
            let mut batch = Vec::new();
            for owner in owners {
                after = Some(owner.extent.offset);
                let current: Option<Object> = read(&self.graph.tree, id_key(OBJECT, owner.object))?;
                let Some(object) = current.filter(|o| o.placement.revision == owner.revision)
                else {
                    // Retirement records keep ownership until the new
                    // recovery roots rotate; no named view reads these bytes.
                    report.retired_extents_skipped += 1;
                    continue;
                };
                let encoding = &object.placement.encoding;
                let shard = encoding
                    .shards
                    .get(owner.slot)
                    .ok_or_else(|| corrupt("replacement owner slot out of range"))?;
                if shard.location != Some(ShardLocation::RawExtent(owner.extent.clone()))
                    || shard.disk_id != disk
                {
                    return Err(corrupt(
                        "replacement owner does not match current placement",
                    ));
                }
                let copied = copy_source
                    .then(|| {
                        let mut bytes = vec![0; shard.size];
                        source
                            .read_at(&target, owner.extent.offset, &mut bytes)
                            .ok()
                            .filter(|()| ContentDigest::matches(&bytes, &shard.sha256))
                            .map(|()| bytes)
                    })
                    .flatten();
                let bytes = match copied {
                    Some(bytes) => bytes,
                    None => {
                        let (k, m) = codec::geometry(encoding)?;
                        let mut shards = self.read_shards(encoding)?;
                        shards[owner.slot] = None;
                        let mut restored = RsCodec::reconstruct_cached(k, m, shards)?;
                        for (actual, expected) in restored.iter().zip(&encoding.shards) {
                            if actual.len() != expected.size
                                || !ContentDigest::matches(actual, &expected.sha256)
                            {
                                return Err(ArgosError::Checksum(format!(
                                    "replacement reconstructed shard mismatch for object {}",
                                    object.id
                                )));
                            }
                        }
                        std::mem::take(&mut restored[owner.slot])
                    }
                };
                if bytes.len() != shard.size || !ContentDigest::matches(&bytes, &shard.sha256) {
                    return Err(ArgosError::Checksum(format!(
                        "replacement shard mismatch for object {}",
                        object.id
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
                batch.push((owner.extent.offset, bytes));
            }
            if !batch.is_empty() {
                let writes = batch
                    .iter()
                    .map(|(offset, bytes)| (*offset, bytes.as_slice()))
                    .collect::<Vec<_>>();
                destination.write_batch(&target, &writes)?;
                destination.flush_device(&target)?;
                for (offset, expected) in &batch {
                    let _ = destination.drop_cache(&target, *offset, expected.len() as u64);
                    let mut actual = vec![0; expected.len()];
                    destination.read_at(&target, *offset, &mut actual)?;
                    if actual != *expected {
                        return Err(ArgosError::Checksum(
                            "replacement shard readback mismatch".into(),
                        ));
                    }
                }
            }
            if !more {
                break;
            }
        }
        Ok(report)
    }
}
