//! Identity-bound configuration epochs. A fresh tree is fully certified
//! before voting. Publication requires both old and new majorities.
use super::*;
use serde::{Deserialize, Serialize};

const SLOT_BYTES: usize = 128 * 1024;
const EPOCH_MAGIC: &[u8; 8] = b"ARGMGE01";
const CERT_MAGIC: &[u8; 8] = b"ARGMGC01";
const CERT_BYTES: usize = 4096;
pub(super) const FLAGS: u64 = REQUIRED_FEATURE_MANAGED_V3
    | REQUIRED_FEATURE_MANAGED_EPOCHS
    | REQUIRED_FEATURE_MANAGED_TOPOLOGY
    | REQUIRED_FEATURE_MANAGED_REPLACEMENT
    | REQUIRED_FEATURE_MANAGED_MULTI_REPLACEMENT
    | REQUIRED_FEATURE_MANAGED_BLOCK_AGGREGATES;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Epoch {
    pub number: u64,
    pub members: Vec<RawSuperblock>,
    pub previous: Vec<RawSuperblock>,
    pub replacements: BTreeSet<String>,
    pub source: Option<(u64, [u8; 32])>,
    pub next_disk_index: u32,
    pub k: u32,
    pub m: u32,
    pub active: Vec<Arena>,
    pub alternate: Vec<Arena>,
    pub regions: Vec<DataRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<super::segmented::SegmentLayout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spare_segments: Vec<super::segmented::SegmentLayout>,
}
impl Epoch {
    pub fn initial(headers: &[RawSuperblock]) -> Result<Self> {
        let (mut active, regions) = geometry(headers);
        let segments = super::segmented::initial(headers)?;
        if !segments.is_empty() {
            active = segments.iter().map(|s| s.arena.clone()).collect();
        }
        Ok(Self {
            number: 0,
            members: headers.to_vec(),
            previous: Vec::new(),
            replacements: BTreeSet::new(),
            source: None,
            next_disk_index: headers.len() as u32,
            k: headers[0].k,
            m: headers[0].m,
            active,
            alternate: Vec::new(),
            regions,
            segments,
            spare_segments: Vec::new(),
        })
    }
    pub(super) fn validate(&self, headers: &[RawSuperblock]) -> Result<()> {
        if self.number == 0 {
            return if *self == Self::initial(headers)? {
                Ok(())
            } else {
                Err(bad("invalid initial arena epoch"))
            };
        }
        if self.members.is_empty()
            || self.members.len() > LIMIT
            || self.previous.is_empty()
            || self.source.is_none()
            || self.previous.len() > LIMIT
            || self.k == 0
            || self.k.checked_add(self.m).map(|n| n as usize) != Some(self.members.len())
            || self.next_disk_index > 10000
        {
            return Err(bad("invalid managed membership/layout"));
        }
        for members in [&self.members, &self.previous] {
            let mut ids = BTreeSet::new();
            let mut uuids = BTreeSet::new();
            for sb in members {
                if sb.pool_uuid != headers[0].pool_uuid
                    || sb.required_feature_flags != headers[0].required_feature_flags
                    || sb.generation != 1
                    || sb.disk_id != format!("disk-{:04}", sb.disk_index)
                    || sb.disk_index >= self.next_disk_index
                    || !ids.insert(&sb.disk_id)
                    || !uuids.insert(sb.device_uuid)
                    || RawSuperblock::decode(&sb.encode())? != *sb
                {
                    return Err(bad("invalid epoch member identity"));
                }
                sb.validate_device_capacity(
                    sb.backup_superblock_offset
                        .checked_add(BACKUP_REGION_SIZE)
                        .ok_or_else(|| bad("member capacity overflow"))?,
                )?;
            }
            if members.windows(2).any(|w| w[0].disk_id >= w[1].disk_id) {
                return Err(bad("unsorted epoch members"));
            }
        }
        let mut changed = 0;
        for sb in &self.members {
            for old in self
                .previous
                .iter()
                .filter(|old| old.disk_id == sb.disk_id || old.device_uuid == sb.device_uuid)
            {
                if old == sb {
                    continue;
                }
                let mut expected = old.clone();
                expected.device_uuid = sb.device_uuid;
                if !self.replacements.contains(&sb.disk_id)
                    || old.device_uuid == sb.device_uuid
                    || expected != *sb
                {
                    return Err(bad("disk identity reuse in topology"));
                }
                changed += 1;
            }
        }
        if !self.replacements.is_empty() {
            if changed != self.replacements.len()
                || self.members.len() != self.previous.len()
                || self
                    .members
                    .iter()
                    .zip(&self.previous)
                    .any(|(a, b)| a.disk_id != b.disk_id)
            {
                return Err(bad("invalid replacement membership"));
            }
        } else if changed != 0 {
            return Err(bad("unexpected replacement identity"));
        }
        if headers[0].required_feature_flags & super::segmented::FLAG != 0 {
            return super::segmented::validate(self, headers);
        }
        if !self.segments.is_empty() || !self.spare_segments.is_empty() {
            return Err(bad("unexpected segmented geometry"));
        }
        if self.active.len() != self.members.len()
            || self.alternate.len() != self.members.len()
            || self.regions.len() != self.members.len()
        {
            return Err(bad("invalid epoch membership geometry"));
        }
        for (((sb, a), b), r) in self
            .members
            .iter()
            .zip(&self.active)
            .zip(&self.alternate)
            .zip(&self.regions)
        {
            let data_end = sb
                .data
                .offset
                .checked_add(sb.data.length)
                .ok_or_else(|| bad("data geometry overflow"))?;
            if r.disk_id != sb.disk_id
                || r.start != sb.data.offset
                || r.end <= r.start
                || r.end > data_end
                || r.block_size != 4096
                || !r.end.is_multiple_of(4096)
            {
                return Err(bad("invalid epoch region"));
            }
            for arena in [a, b] {
                let end = arena
                    .offset
                    .checked_add(arena.length)
                    .ok_or_else(|| bad("arena overflow"))?;
                if arena.disk_id != sb.disk_id
                    || arena.length < 8 * 4096
                    || !arena.offset.is_multiple_of(4096)
                    || !arena.length.is_multiple_of(4096)
                    || arena.offset < r.end
                    || end > data_end
                {
                    return Err(bad("invalid epoch arena"));
                }
            }
            if a.length != b.length
                || a.offset < b.offset + b.length && b.offset < a.offset + a.length
            {
                return Err(bad("overlapping epoch arenas"));
            }
        }
        Ok(())
    }
}
fn offset(sb: &RawSuperblock, slot: usize) -> Result<u64> {
    let end = CATALOG_BYTES + 2 * SLOT_BYTES + 2 * CERT_BYTES;
    if sb.allocator.length < end as u64 {
        return Err(bad("allocator region too small for epoch slots"));
    }
    Ok(sb.allocator.offset + CATALOG_BYTES as u64 + slot as u64 * SLOT_BYTES as u64)
}
pub(super) fn encode(epoch: &Epoch, headers: &[RawSuperblock]) -> Result<Vec<u8>> {
    epoch.validate(headers)?;
    if epoch.number == 0 {
        return Err(bad("initial epoch has no serialized vote"));
    }
    let bytes = serde_json::to_vec(epoch)?;
    if bytes.len() > SLOT_BYTES - 80 {
        return Err(bad("epoch descriptor exceeds slot"));
    }
    let mut out = vec![0; SLOT_BYTES];
    out[..8].copy_from_slice(EPOCH_MAGIC);
    out[8..12].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
    out[16..48].copy_from_slice(&Sha256::digest(encode_catalog(headers)?));
    out[48..48 + bytes.len()].copy_from_slice(&bytes);
    let digest = Sha256::digest(&out[..SLOT_BYTES - 32]);
    out[SLOT_BYTES - 32..].copy_from_slice(&digest);
    Ok(out)
}
fn decode(bytes: &[u8], headers: &[RawSuperblock], slot: usize) -> Result<Option<Epoch>> {
    if bytes.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    if &bytes[..8] != EPOCH_MAGIC
        || bytes[12..16] != [0; 4]
        || bytes[16..48] != Sha256::digest(encode_catalog(headers)?)[..]
        || bytes[SLOT_BYTES - 32..] != Sha256::digest(&bytes[..SLOT_BYTES - 32])[..]
    {
        return Err(ArgosError::CorruptedMetadata(
            "corrupt managed arena epoch vote".into(),
        ));
    }
    let len = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if len == 0 || len > SLOT_BYTES - 80 || bytes[48 + len..SLOT_BYTES - 32].iter().any(|&b| b != 0)
    {
        return Err(ArgosError::CorruptedMetadata(
            "invalid epoch vote length".into(),
        ));
    }
    let epoch: Epoch = serde_json::from_slice(&bytes[48..48 + len])?;
    epoch.validate(headers)?;
    if epoch.number == 0 || epoch.number % 2 != slot as u64 {
        return Err(ArgosError::CorruptedMetadata(
            "epoch vote stored in incorrect slot".into(),
        ));
    }
    Ok(Some(epoch))
}
fn write_slot(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    slot: usize,
    bytes: &[u8],
) -> Result<()> {
    let pos = offset(sb, slot)?;
    backend.write_at(&sb.disk_id, pos, bytes)?;
    backend.flush_device(&sb.disk_id)?;
    let mut actual = vec![0; SLOT_BYTES];
    backend.read_at(&sb.disk_id, pos, &mut actual)?;
    if actual != bytes {
        return Err(bad("epoch vote readback failed"));
    }
    Ok(())
}
pub(super) fn initialize(backend: &dyn StorageBackend, sb: &RawSuperblock) -> Result<()> {
    for slot in 0..2 {
        backend.write_at(&sb.disk_id, offset(sb, slot)?, &vec![0; SLOT_BYTES])?;
        backend.write_at(&sb.disk_id, cert_offset(sb, slot)?, &[0; CERT_BYTES])?;
    }
    backend.flush_device(&sb.disk_id)
}
fn cert_offset(sb: &RawSuperblock, slot: usize) -> Result<u64> {
    offset(sb, 0)?;
    Ok(sb.allocator.offset + (CATALOG_BYTES + 2 * SLOT_BYTES + slot * CERT_BYTES) as u64)
}
fn cert_bytes(epoch: &Epoch, headers: &[RawSuperblock], sb: &RawSuperblock) -> Result<Vec<u8>> {
    let mut bytes = vec![0; CERT_BYTES];
    bytes[..8].copy_from_slice(CERT_MAGIC);
    bytes[8..16].copy_from_slice(&epoch.number.to_be_bytes());
    bytes[16..48].copy_from_slice(&Sha256::digest(encode(epoch, headers)?));
    bytes[48..64].copy_from_slice(sb.device_uuid.as_bytes());
    let digest = Sha256::digest(&bytes[..CERT_BYTES - 32]);
    bytes[CERT_BYTES - 32..].copy_from_slice(&digest);
    Ok(bytes)
}
fn read_certificate(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    slot: usize,
) -> Result<Option<(u64, [u8; 32])>> {
    let mut bytes = vec![0; CERT_BYTES];
    backend.read_at(&sb.disk_id, cert_offset(sb, slot)?, &mut bytes)?;
    if bytes.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    if &bytes[..8] != CERT_MAGIC
        || bytes[48..64] != sb.device_uuid.as_bytes()[..]
        || bytes[64..CERT_BYTES - 32].iter().any(|b| *b != 0)
        || bytes[CERT_BYTES - 32..] != Sha256::digest(&bytes[..CERT_BYTES - 32])[..]
    {
        return Err(ArgosError::CorruptedMetadata(
            "corrupt managed arena certificate".into(),
        ));
    }
    let epoch = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
    if epoch == 0 || epoch % 2 != slot as u64 {
        return Err(ArgosError::CorruptedMetadata(
            "invalid arena certificate epoch".into(),
        ));
    }
    Ok(Some((epoch, bytes[16..48].try_into().unwrap())))
}
pub(super) fn certify(
    backend: &dyn StorageBackend,
    genesis: &[RawSuperblock],
    epoch: &Epoch,
    supplied: &[RawSuperblock],
) -> Result<()> {
    if epoch.number == 0 {
        return Ok(());
    }
    let slot = (epoch.number % 2) as usize;
    for sb in supplied
        .iter()
        .filter(|s| contains(&epoch.members, s) || contains(&epoch.previous, s))
    {
        let expected = cert_bytes(epoch, genesis, sb)?;
        if read_certificate(backend, sb, slot)?
            == Some((epoch.number, Sha256::digest(encode(epoch, genesis)?).into()))
        {
            continue;
        }
        let pos = cert_offset(sb, slot)?;
        backend.write_at(&sb.disk_id, pos, &expected)?;
        backend.flush_device(&sb.disk_id)?;
        let mut actual = vec![0; CERT_BYTES];
        backend.read_at(&sb.disk_id, pos, &mut actual)?;
        if actual != expected {
            return Err(bad("arena certificate readback mismatch"));
        }
    }
    Ok(())
}
fn contains(members: &[RawSuperblock], sb: &RawSuperblock) -> bool {
    members.iter().any(|m| m == sb)
}
fn member_union(epoch: &Epoch) -> Vec<RawSuperblock> {
    let mut result = epoch.previous.clone();
    for sb in &epoch.members {
        if !contains(&result, sb) {
            result.push(sb.clone());
        }
    }
    result.sort_by(|a, b| a.disk_id.cmp(&b.disk_id));
    result
}
fn required_voters(epoch: &Epoch) -> Vec<RawSuperblock> {
    member_union(epoch)
        .into_iter()
        .filter(|sb| {
            // The failed predecessor cannot vote on its own replacement. The
            // remaining old voters must still constitute an old majority.
            !epoch.replacements.contains(&sb.disk_id) || contains(&epoch.members, sb)
        })
        .collect()
}
type Vote = (RawSuperblock, Option<Epoch>);
fn quorum(epoch: &Epoch, members: &[RawSuperblock], votes: &[Vote]) -> bool {
    votes
        .iter()
        .filter(|(sb, v)| contains(members, sb) && v.as_ref() == Some(epoch))
        .count()
        > members.len() / 2
}
fn identity(epoch: &Epoch, genesis: &[RawSuperblock]) -> Result<[u8; 32]> {
    Ok(Sha256::digest(encode(epoch, genesis)?).into())
}
#[derive(Clone, Debug)]
pub(super) struct DamagedSlot {
    sb: RawSuperblock,
    slot: usize,
    vote: bool,
    certificate: bool,
}
pub(super) struct Selection {
    pub epoch: Epoch,
    pub votes: Vec<Vote>,
    pub needs_audit: bool,
    pub verify_prior: Option<Epoch>,
    pub damaged: Vec<DamagedSlot>,
}
pub(super) fn select(
    backend: &dyn StorageBackend,
    genesis: &[RawSuperblock],
    supplied: &[RawSuperblock],
) -> Result<Selection> {
    let initial = Epoch::initial(genesis)?;
    let mut votes = Vec::new();
    let mut certificates = Vec::new();
    let mut damaged = Vec::new();
    let mut certificate_bounds = Vec::new();
    let mut uncertain_latest = BTreeMap::new();
    let mut candidates = BTreeMap::from([(0, initial.clone())]);
    for sb in supplied {
        let mut latest = contains(genesis, sb).then(|| initial.clone());
        let mut uncertain_vote = false;
        for slot in 0..2 {
            let cert = match read_certificate(backend, sb, slot) {
                Ok(value) => {
                    if let Some(cert) = value {
                        certificates.push((sb.clone(), cert));
                    }
                    false
                }
                Err(ArgosError::CorruptedMetadata(_)) => true,
                Err(err) => return Err(err),
            };
            let mut bytes = vec![0; SLOT_BYTES];
            backend.read_at(&sb.disk_id, offset(sb, slot)?, &mut bytes)?;
            let (epoch, vote) = match decode(&bytes, genesis, slot) {
                Ok(epoch) => (epoch, false),
                Err(ArgosError::CorruptedMetadata(_) | ArgosError::Json(_)) => (None, true),
                Err(err) => return Err(err),
            };
            if cert {
                let bound = epoch
                    .as_ref()
                    .ok_or_else(|| {
                        bad("damaged configuration certificate lacks an intact matching vote")
                    })?
                    .number;
                certificate_bounds.push(bound);
            }
            if cert || vote {
                damaged.push(DamagedSlot {
                    sb: sb.clone(),
                    slot,
                    vote,
                    certificate: cert,
                });
            }
            uncertain_vote |= vote;
            if let Some(epoch) = epoch {
                if !contains(&epoch.members, sb) && !contains(&epoch.previous, sb) {
                    return Err(bad("epoch vote not bound to device identity"));
                }
                if candidates
                    .get(&epoch.number)
                    .is_some_and(|old| old != &epoch)
                {
                    return Err(bad("divergent same-number arena epochs"));
                }
                candidates.insert(epoch.number, epoch.clone());
                if latest.as_ref().is_none_or(|old| epoch.number > old.number) {
                    latest = Some(epoch);
                }
            }
        }
        if uncertain_vote {
            uncertain_latest.insert(sb.disk_id.clone(), latest.take());
        }
        votes.push((sb.clone(), latest));
    }
    let mut chosen = None;
    for epoch in candidates.values().rev() {
        if !quorum(epoch, &epoch.members, &votes) {
            continue;
        }
        let certified = if epoch.number == 0 {
            false
        } else {
            let digest = identity(epoch, genesis)?;
            certificates.iter().any(|(sb, (number, hash))| {
                *number == epoch.number
                    && *hash == digest
                    && (contains(&epoch.members, sb) || contains(&epoch.previous, sb))
            })
        };
        if epoch.number == 0 || certified || quorum(epoch, &epoch.previous, &votes) {
            chosen = Some(epoch.clone());
            break;
        }
    }
    // If neither configuration has a majority, an interrupted transition
    // may be completed only with the whole union exclusively present.
    // Every voter must still be at the adjacent predecessor or this
    // staged epoch (new devices have no predecessor vote).
    let mut verify_prior = None;
    let chosen = if let Some(chosen) = chosen {
        chosen
    } else {
        if !damaged.is_empty() {
            return Err(bad("configuration damage without independent joint quorum"));
        }
        let newer = votes
            .iter()
            .filter_map(|(_, v)| v.as_ref())
            .max_by_key(|e| e.number)
            .ok_or_else(|| bad("no managed arena configuration"))?;
        if newer.number == 0
            || !required_voters(newer)
                .iter()
                .all(|sb| contains(supplied, sb))
        {
            return Err(bad(
                "no joint configuration quorum; reopen complete old/new member union",
            ));
        }
        let prior = candidates.get(&(newer.number - 1));
        if prior.is_none_or(|p| p.members != newer.previous)
            || votes
                .iter()
                .filter(|(sb, _)| contains(&required_voters(newer), sb))
                .any(|(sb, v)| match v {
                    Some(e) => e != newer && Some(e) != prior,
                    None => contains(&newer.previous, sb),
                })
        {
            return Err(bad("no recoverable adjacent managed topology"));
        }
        verify_prior = prior.cloned();
        newer.clone()
    };
    let digest = if chosen.number == 0 {
        None
    } else {
        Some(identity(&chosen, genesis)?)
    };
    if certificates
        .iter()
        .any(|(_, (n, hash))| *n > chosen.number || *n == chosen.number && Some(*hash) != digest)
    {
        return Err(bad(
            "cannot roll back behind certified managed configuration",
        ));
    }
    let present = chosen
        .members
        .iter()
        .filter(|sb| contains(supplied, sb))
        .count();
    if present <= chosen.members.len() / 2 {
        return Err(bad("insufficient selected configuration members"));
    }
    if present != chosen.members.len()
        && votes
            .iter()
            .any(|(sb, v)| contains(&chosen.members, sb) && v.as_ref() != Some(&chosen))
    {
        return Err(bad("mixed active votes require complete pool recovery"));
    }
    for (sb, vote) in &votes {
        if contains(&chosen.members, sb)
            && vote
                .as_ref()
                .is_some_and(|e| e.number.abs_diff(chosen.number) > 1)
        {
            return Err(bad("distant active configuration vote"));
        }
    }
    if !damaged.is_empty() {
        if present != chosen.members.len() || certificate_bounds.iter().any(|n| *n > chosen.number)
        {
            return Err(bad("configuration slot damage requires complete current pool and non-regressing certificate evidence"));
        }
        if damaged
            .iter()
            .any(|slot| !contains(&chosen.members, &slot.sb))
        {
            return Err(bad("damaged retired configuration voter must be omitted"));
        }
    }
    let needs_audit = chosen.number > 0
        && !certificates.iter().any(|(sb, (n, hash))| {
            *n == chosen.number
                && Some(*hash) == digest
                && (contains(&chosen.members, sb) || contains(&chosen.previous, sb))
        });
    // Selection excluded damaged voters. Reconciliation still needs
    // their intact slot to clear a known, uncommitted future vote.
    for (sb, vote) in &mut votes {
        if let Some(known) = uncertain_latest.remove(&sb.disk_id) {
            if known
                .as_ref()
                .is_some_and(|e| e.number.abs_diff(chosen.number) > 1)
            {
                return Err(bad("damaged voter has distant epoch history"));
            }
            *vote = known;
        }
    }
    Ok(Selection {
        epoch: chosen,
        votes,
        needs_audit: needs_audit || !damaged.is_empty(),
        verify_prior,
        damaged,
    })
}
/// Repair only after independent configuration selection and a complete
/// authenticated metadata audit. Never infer authority from torn bytes.
pub(super) fn repair_damaged(
    backend: &dyn StorageBackend,
    genesis: &[RawSuperblock],
    chosen: &Epoch,
    damaged: &[DamagedSlot],
) -> Result<()> {
    for slot in damaged {
        let current = chosen.number > 0 && (chosen.number % 2) as usize == slot.slot;
        if slot.vote {
            let bytes = if current {
                encode(chosen, genesis)?
            } else {
                vec![0; SLOT_BYTES]
            };
            write_slot(backend, &slot.sb, slot.slot, &bytes)?;
        }
        if slot.certificate {
            let bytes = if current {
                cert_bytes(chosen, genesis, &slot.sb)?
            } else {
                vec![0; CERT_BYTES]
            };
            let pos = cert_offset(&slot.sb, slot.slot)?;
            backend.write_at(&slot.sb.disk_id, pos, &bytes)?;
            backend.flush_device(&slot.sb.disk_id)?;
            let mut actual = vec![0; CERT_BYTES];
            backend.read_at(&slot.sb.disk_id, pos, &mut actual)?;
            if actual != bytes {
                return Err(bad("configuration certificate repair readback mismatch"));
            }
        }
    }
    Ok(())
}
pub(super) fn reconcile(
    backend: &dyn StorageBackend,
    genesis: &[RawSuperblock],
    chosen: &Epoch,
    votes: &[Vote],
) -> Result<()> {
    for (sb, vote) in votes {
        // Only current members can be rolled back from an uncommitted
        // higher vote. Retired devices never regain voting eligibility.
        if !contains(&chosen.members, sb) && !contains(&chosen.previous, sb) {
            continue;
        }
        if vote.as_ref() == Some(chosen) {
            continue;
        }
        if vote.as_ref().is_some_and(|v| v.number > chosen.number) && !contains(&chosen.members, sb)
        {
            continue;
        }
        if chosen.number > 0 {
            write_slot(
                backend,
                sb,
                (chosen.number % 2) as usize,
                &encode(chosen, genesis)?,
            )?;
        }
        if let Some(epoch) = vote.as_ref().filter(|v| v.number > chosen.number) {
            if epoch.number != chosen.number + 1 {
                return Err(bad("invalid future minority vote"));
            }
            write_slot(
                backend,
                sb,
                (epoch.number % 2) as usize,
                &vec![0; SLOT_BYTES],
            )?;
        }
    }
    Ok(())
}
pub(super) fn publish(
    backend: &dyn StorageBackend,
    genesis: &[RawSuperblock],
    epoch: &Epoch,
) -> Result<()> {
    let bytes = encode(epoch, genesis)?;
    let union = required_voters(epoch);
    if union
        .iter()
        .filter(|s| contains(&epoch.previous, s))
        .count()
        <= epoch.previous.len() / 2
        || union.iter().filter(|s| contains(&epoch.members, s)).count() <= epoch.members.len() / 2
    {
        return Err(bad("replacement lacks joint quorum"));
    }
    // All old and new devices are exclusively available for a topology
    // change. Prepare the union before issuing any configuration certificate.
    for sb in &union {
        write_slot(backend, sb, (epoch.number % 2) as usize, &bytes)?;
    }
    certify(backend, genesis, epoch, &union)
}
impl ManagedPool {
    /// Offline, same-member metadata growth or compaction. Consumes the
    /// source handle, so errors after the first vote require reopen.
    pub fn grow_metadata(mut self, bytes: u64) -> Result<Self> {
        self.grow_metadata_inner(bytes)?;
        Ok(self)
    }
    pub(crate) fn grow_metadata_mounted(&mut self, bytes: u64) -> Result<()> {
        let result = self.grow_metadata_inner(bytes);
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    fn grow_metadata_inner(&mut self, bytes: u64) -> Result<()> {
        if !self.epoch.segments.is_empty() {
            return Err(bad("use extend-metadata for segmented pools"));
        }
        let next = self.plan_growth(bytes)?;
        let staged = self
            .fs
            .stage_arena_switch(next.active.clone(), &next.regions)?;
        publish(&*staged.metadata_backend(), &self.headers, &next)?;
        self.fs = staged;
        self.epoch = next;
        Ok(())
    }
    fn plan_growth(&self, bytes: u64) -> Result<Epoch> {
        self.plan_growth_mode(bytes, false)
    }
    pub(super) fn plan_growth_mode(&self, bytes: u64, replacing: bool) -> Result<Epoch> {
        if (!replacing && self.available.len() != self.epoch.members.len())
            || bytes == 0
            || !bytes.is_multiple_of(4096)
        {
            return Err(bad("growth requires all members and page-aligned capacity"));
        }
        let mut next = self.epoch.clone();
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("arena epoch exhausted"))?;
        if next.alternate.iter().all(|a| a.length >= bytes) && !next.alternate.is_empty() {
            std::mem::swap(&mut next.active, &mut next.alternate);
        } else {
            let size = bytes.max(next.active.iter().map(|a| a.length).max().unwrap_or(0));
            let reserve = size
                .checked_mul(2)
                .ok_or_else(|| bad("arena reserve overflow"))?;
            next.active.clear();
            next.alternate.clear();
            for region in &mut next.regions {
                let start = region
                    .end
                    .checked_sub(reserve)
                    .filter(|start| *start > region.start)
                    .ok_or_else(|| bad("insufficient free data tail for metadata pair"))?;
                next.active.push(Arena {
                    disk_id: region.disk_id.clone(),
                    offset: start,
                    length: size,
                });
                next.alternate.push(Arena {
                    disk_id: region.disk_id.clone(),
                    offset: start + size,
                    length: size,
                });
                region.end = start;
            }
        }
        next.validate(&self.headers)?;
        Ok(next)
    }
    /// Return abandoned arena reserves to the data allocator. Repack the
    /// current-sized pair at the high end of each member. Only the new
    /// active arena is written before the old configuration is fenced.
    pub fn reclaim_metadata(mut self) -> Result<Self> {
        self.reclaim_metadata_inner()?;
        Ok(self)
    }
    pub(crate) fn reclaim_metadata_mounted(&mut self) -> Result<()> {
        let result = self.reclaim_metadata_inner();
        if result.is_err() {
            self.fs.fence_configuration();
        }
        result
    }
    fn reclaim_metadata_inner(&mut self) -> Result<()> {
        let next = self.plan_reclaim()?;
        let staged = self
            .fs
            .stage_arena_switch(next.active.clone(), &next.regions)?;
        publish(&*staged.metadata_backend(), &self.headers, &next)?;
        self.fs = staged;
        self.epoch = next;
        Ok(())
    }
    fn plan_reclaim(&self) -> Result<Epoch> {
        if !self.epoch.segments.is_empty() {
            return Err(bad("segmented compaction not supported"));
        }
        if self.available.len() != self.epoch.members.len() || self.epoch.alternate.is_empty() {
            return Err(bad(
                "reclaim requires complete pool and reserved arena pair",
            ));
        }
        let mut next = self.epoch.clone();
        next.number = next
            .number
            .checked_add(1)
            .ok_or_else(|| bad("arena epoch exhausted"))?;
        next.previous = self.epoch.members.clone();
        next.replacements.clear();
        next.source = Some(self.fs.metadata_identity());
        for (((sb, active), alternate), region) in next
            .members
            .iter()
            .zip(&mut next.active)
            .zip(&mut next.alternate)
            .zip(&mut next.regions)
        {
            let size = active.length;
            let end = sb
                .data
                .offset
                .checked_add(sb.data.length)
                .ok_or_else(|| bad("data geometry overflow"))?;
            let start = end
                .checked_sub(size.checked_mul(2).ok_or_else(|| bad("reserve overflow"))?)
                .ok_or_else(|| bad("reserve overflow"))?;
            if start < region.end {
                return Err(bad("reclaim would consume existing data space"));
            }
            let old = active.clone();
            let overlaps =
                |offset: u64| offset < old.offset + old.length && old.offset < offset + size;
            let (target, other) = if !overlaps(start) {
                (start, start + size)
            } else if !overlaps(start + size) {
                (start + size, start)
            } else {
                return Err(bad(
                    "reclaim needs disjoint staging arena; rotate current pair and retry",
                ));
            };
            active.offset = target;
            alternate.offset = other;
            alternate.length = size;
            region.end = start;
        }
        next.validate(&self.headers)?;
        Ok(next)
    }
    pub fn metadata_epoch(&self) -> u64 {
        self.epoch.number
    }
    pub fn metadata_arenas(&self) -> &[Arena] {
        &self.epoch.active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;
    const MIB: u64 = 1024 * 1024;
    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool, u64) {
        fixture_with_segments(false)
    }
    fn fixture_with_segments(
        segmented: bool,
    ) -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool, u64) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * MIB)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut pool = if segmented {
            ManagedPool::format_segmented(BackendKind::LoopBlock, &paths, 2, 1, "epoch-test")
        } else {
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "epoch-test")
        }
        .unwrap();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"historic", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"current!", &pool.layout)
            .unwrap();
        (dir, paths, pool, id)
    }
    fn verify(pool: &ManagedPool, id: u64) {
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn growth_and_compaction_preserve_snapshots_and_reuse_reserved_pair() {
        let (_dir, paths, pool, id) = fixture();
        let initial = pool.fs.capacity_usage().unwrap();
        let pool = pool.grow_metadata(12 * MIB).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        let arena = pool.metadata_arenas().to_vec();
        assert_eq!(arena[0].length, 12 * MIB);
        let capacity = pool.fs.capacity_usage().unwrap();
        for (a, b) in initial.iter().zip(&capacity) {
            assert_eq!(a.capacity - b.capacity, 24 * MIB);
        }
        verify(&pool, id);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)
            .unwrap()
            .grow_metadata(12 * MIB)
            .unwrap();
        assert_eq!(pool.metadata_epoch(), 2);
        assert_ne!(pool.metadata_arenas(), arena);
        assert_eq!(pool.fs.capacity_usage().unwrap(), capacity);
        verify(&pool, id);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)
            .unwrap()
            .grow_metadata(12 * MIB)
            .unwrap();
        assert_eq!(pool.metadata_epoch(), 3);
        assert_eq!(pool.metadata_arenas(), arena);
        verify(&pool, id);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        assert_eq!(pool.metadata_epoch(), 3);
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
    }
    #[test]
    fn interrupted_epoch_votes_recover_by_majority() {
        for (written, expected) in [(0, 0), (1, 0), (2, 1), (3, 1)] {
            let (_dir, paths, mut pool, id) = fixture();
            let next = pool.plan_growth(12 * MIB).unwrap();
            let staged = pool
                .fs
                .stage_arena_switch(next.active.clone(), &next.regions)
                .unwrap();
            let backend = staged.metadata_backend();
            let bytes = encode(&next, &pool.headers).unwrap();
            for sb in pool.headers.iter().take(written) {
                write_slot(&*backend, sb, 1, &bytes).unwrap();
            }
            drop(backend);
            drop(staged);
            drop(pool);
            let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
            assert_eq!(pool.metadata_epoch(), expected);
            verify(&pool, id);
            // Reconciliation must leave the selected config usable for writes
            // and an additional epoch change.
            pool.fs
                .write_at("live", id, 0, b"updated!", &pool.layout)
                .unwrap();
            drop(pool);
            let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)
                .unwrap()
                .grow_metadata(12 * MIB)
                .unwrap();
            assert_eq!(pool.metadata_epoch(), expected + 1);
            assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"updated!");
            assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        }
    }
    #[test]
    fn segmented_interrupted_extension_votes_recover_by_majority() {
        for (written, expected) in [(0, 0), (1, 0), (2, 1), (3, 1)] {
            let (_dir, paths, pool, id) = fixture_with_segments(true);
            let pool = pool.extend_metadata(2 * MIB).unwrap();
            let backend = pool.fs.metadata_backend();
            for (i, sb) in pool.epoch.members.iter().enumerate() {
                backend
                    .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                    .unwrap();
                if i >= written {
                    write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
                }
                backend.flush_device(&sb.disk_id).unwrap();
            }
            drop(backend);
            drop(pool);
            let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
            assert_eq!(pool.metadata_epoch(), expected);
            verify(&pool, id);
            let pool = if expected == 0 {
                pool.extend_metadata(2 * MIB).unwrap()
            } else {
                pool
            };
            assert_eq!(pool.metadata_epoch(), 1);
            verify(&pool, id);
            let pool = pool.extend_metadata(2 * MIB).unwrap();
            assert_eq!(pool.metadata_epoch(), 2);
            verify(&pool, id);
        }
    }
    #[test]
    fn certificate_prevents_rollback_when_new_votes_disappear() {
        let (_dir, paths, pool, _) = fixture();
        let pool = pool.grow_metadata(12 * MIB).unwrap();
        let backend = pool.fs.metadata_backend();
        for sb in pool.headers.iter().take(2) {
            write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
        }
        drop(backend);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..2], true).is_err());
    }
}

#[cfg(test)]
mod even_tests {
    use super::*;
    #[test]
    fn even_member_half_prepare_finishes_verified_stage() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect::<Vec<_>>();
        let mut pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 2, "even").unwrap();
        let next = pool.plan_growth(12 * 1024 * 1024).unwrap();
        let staged = pool
            .fs
            .stage_arena_switch(next.active.clone(), &next.regions)
            .unwrap();
        let backend = staged.metadata_backend();
        for sb in pool.headers.iter().take(2) {
            write_slot(&*backend, sb, 1, &encode(&next, &pool.headers).unwrap()).unwrap();
        }
        drop(backend);
        drop(staged);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..3], true).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        pool.fs.audit().unwrap();
    }
    #[test]
    fn growth_refuses_insufficient_tail_without_switching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("member.img");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(64 * 1024 * 1024)
            .unwrap();
        let paths = vec![path];
        let pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 1, 0, "full").unwrap();
        let txid = pool.fs.txid();
        assert!(pool.grow_metadata(32 * 1024 * 1024).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 0);
        assert_eq!(pool.fs.txid(), txid);
        pool.fs.audit().unwrap();
    }
}

#[cfg(test)]
mod topology_interrupt_tests {
    use super::*;
    #[test]
    fn interrupted_add_from_single_member_recovers_only_with_complete_union() {
        for segmented in [false, true] {
            interrupted_add(segmented);
        }
    }
    fn interrupted_add(segmented: bool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut pool = if segmented {
            ManagedPool::format_segmented(
                BackendKind::LoopBlock,
                &paths[..1],
                1,
                0,
                "add-interrupt",
            )
        } else {
            ManagedPool::format(BackendKind::LoopBlock, &paths[..1], 1, 0, "add-interrupt")
        }
        .unwrap();
        let file = pool
            .fs
            .create(
                "live",
                1,
                b"data",
                crate::storage::raw::paged_metadata::objects::NamespaceKind::File,
                0o600,
                0,
                0,
            )
            .unwrap();
        pool.fs
            .write_at("live", file, 0, b"source", &pool.layout)
            .unwrap();
        let pool = pool.reconfigure(&paths[1..], &[], 2, 1, None).unwrap();
        let backend = pool.fs.metadata_backend();
        // Reproduce the persisted state just after the first union vote:
        // staged new tree is complete, old member has prepared, new
        // devices have neither voted nor received a certificate.
        for sb in &pool.epoch.members {
            backend
                .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                .unwrap();
            if sb.disk_id != "disk-0000" {
                write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
            }
            backend.flush_device(&sb.disk_id).unwrap();
        }
        drop(backend);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[..1], false).is_err());
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        assert_eq!(pool.available.len(), 3);
        assert_eq!(pool.fs.read_at("live", file, 0, 100).unwrap(), b"source");
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
    }
}

#[cfg(test)]
mod joint_proof_tests {
    use super::*;
    #[test]
    fn new_majority_alone_cannot_activate_disjoint_membership() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..6)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(96 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "joint-proof").unwrap();
        let removed = pool.available.clone();
        let pool = pool.reconfigure(&paths[3..], &removed, 2, 1, None).unwrap();
        let old = FileBlockBackend::open_loop_exclusive(
            removed
                .iter()
                .cloned()
                .zip(paths[..3].iter().cloned())
                .collect(),
        )
        .unwrap();
        let union = pool.backend.join_claimed(&old).unwrap();
        // Simulate an interrupted prepare with new quorum but only one old
        // vote. No certificate may be fabricated from the new quorum alone.
        for sb in pool.epoch.members.iter().chain(pool.epoch.previous.iter()) {
            union
                .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                .unwrap();
            if removed.contains(&sb.disk_id) && sb.disk_id != "disk-0000" {
                write_slot(&union, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
            }
            union.flush_device(&sb.disk_id).unwrap();
        }
        drop(union);
        drop(old);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[3..], false).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 0);
        assert_eq!(pool.available, removed);
        pool.fs.audit().unwrap();
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[3..], false).is_err());
    }
}

#[cfg(test)]
mod replacement_tests {
    use super::*;
    #[test]
    fn interrupted_replacement_recovers_joint_vote_without_failed_device() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(64 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect::<Vec<_>>();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "replace").unwrap();
        let id = pool
            .fs
            .create(
                "live",
                1,
                b"file",
                crate::storage::raw::paged_metadata::objects::NamespaceKind::File,
                0o600,
                0,
                0,
            )
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..3], true).unwrap();
        let (pool, _) = pool.replace_missing("disk-0000", paths[3].clone()).unwrap();
        let backend = pool.fs.metadata_backend();
        // Only the new replacement and one survivor prepared. No certificate
        // exists yet. New quorum alone cannot finish without old source proof.
        for sb in &pool.epoch.members {
            backend
                .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                .unwrap();
            if sb.disk_id == "disk-0002" {
                write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
            }
            backend.flush_device(&sb.disk_id).unwrap();
        }
        drop(backend);
        drop(pool);
        let active = vec![paths[3].clone(), paths[1].clone(), paths[2].clone()];
        assert!(ManagedPool::open(BackendKind::LoopBlock, &active[..2], true).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"before");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn stale_staged_predecessor_cannot_be_published() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&p)
                    .unwrap()
                    .set_len(64 * 1024 * 1024)
                    .unwrap();
                p
            })
            .collect::<Vec<_>>();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..3], 2, 1, "replace").unwrap();
        let id = pool
            .fs
            .create(
                "live",
                1,
                b"file",
                crate::storage::raw::paged_metadata::objects::NamespaceKind::File,
                0o600,
                0,
                0,
            )
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..3], true).unwrap();
        let (pool, _) = pool.replace_missing("disk-0000", paths[3].clone()).unwrap();
        let descriptor = encode(&pool.epoch, &pool.headers).unwrap();
        let epoch = pool.epoch.clone();
        let backend = pool.fs.metadata_backend();
        for sb in &epoch.members {
            backend
                .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                .unwrap();
            if sb.disk_id != "disk-0000" {
                write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
            }
            backend.flush_device(&sb.disk_id).unwrap();
        }
        drop(backend);
        drop(pool);
        // Original full pool was reopened and written before a later attempt
        // to finish the abandoned replacement.
        let mut old = ManagedPool::open(BackendKind::LoopBlock, &paths[..3], false).unwrap();
        old.fs
            .write_at("live", id, 0, b"after!", &old.layout)
            .unwrap();
        let sb = epoch
            .members
            .iter()
            .find(|s| s.disk_id == "disk-0001")
            .unwrap();
        write_slot(&*old.fs.metadata_backend(), sb, 1, &descriptor).unwrap();
        drop(old);
        let active = vec![paths[3].clone(), paths[1].clone(), paths[2].clone()];
        let result = ManagedPool::open(BackendKind::LoopBlock, &active, false);
        assert!(matches!(result,Err(e) if e.to_string().contains("predecessor advanced")));
    }
}

#[cfg(test)]
mod torn_slot_tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(64 * 1024 * 1024)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "torn")
            .unwrap()
            .grow_metadata(8 * 1024 * 1024)
            .unwrap();
        (dir, paths, pool)
    }
    #[test]
    fn repair_torn_vote_and_certificate_with_independent_quorum() {
        let (_dir, paths, pool) = fixture();
        let backend = pool.fs.metadata_backend();
        let sb = &pool.epoch.members[0];
        backend
            .write_at(&sb.disk_id, offset(sb, 1).unwrap(), b"TORN")
            .unwrap();
        backend.flush_device(&sb.disk_id).unwrap();
        drop(backend);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        let backend = pool.fs.metadata_backend();
        let sb = &pool.epoch.members[1];
        backend
            .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), b"TORN")
            .unwrap();
        backend.flush_device(&sb.disk_id).unwrap();
        drop(backend);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)
            .unwrap()
            .grow_metadata(8 * 1024 * 1024)
            .unwrap();
        assert_eq!(pool.metadata_epoch(), 2);
        pool.fs.audit().unwrap();
    }
    #[test]
    fn torn_vote_and_certificate_without_matching_evidence_refuse() {
        let (_dir, paths, pool) = fixture();
        let backend = pool.fs.metadata_backend();
        let sb = &pool.epoch.members[0];
        backend
            .write_at(&sb.disk_id, offset(sb, 1).unwrap(), b"TORN")
            .unwrap();
        backend
            .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), b"TORN")
            .unwrap();
        backend.flush_device(&sb.disk_id).unwrap();
        drop(backend);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths, false).is_err());
    }
}

#[cfg(test)]
mod reclaim_tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;
    const MIB: u64 = 1024 * 1024;
    #[test]
    fn reclaimed_reserve_is_published_only_by_new_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(112 * MIB)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "reclaim").unwrap();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"historic", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"current!", &pool.layout)
            .unwrap();
        let initial = pool.fs.capacity_usage().unwrap();
        let pool = pool
            .grow_metadata(8 * MIB)
            .unwrap()
            .grow_metadata(12 * MIB)
            .unwrap();
        let before = pool.fs.capacity_usage().unwrap();
        for (a, b) in initial.iter().zip(&before) {
            assert_eq!(a.capacity - b.capacity, 40 * MIB);
        }
        let mut pool = pool;
        let next = pool.plan_reclaim().unwrap();
        let staged = pool
            .fs
            .stage_arena_switch(next.active.clone(), &next.regions)
            .unwrap();
        // One uncommitted vote: original allocator geometry remains
        // authoritative even though the staged tree has larger data regions.
        write_slot(
            &*staged.metadata_backend(),
            &pool.headers[0],
            1,
            &encode(&next, &pool.headers).unwrap(),
        )
        .unwrap();
        drop(staged);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 2);
        assert_eq!(pool.fs.capacity_usage().unwrap(), before);
        let pool = pool.reclaim_metadata().unwrap();
        assert_eq!(pool.metadata_epoch(), 3);
        let reclaimed = pool.fs.capacity_usage().unwrap();
        for (a, b) in before.iter().zip(&reclaimed) {
            assert_eq!(b.capacity - a.capacity, 16 * MIB);
            assert_eq!(b.free - a.free, 16 * MIB);
        }
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"current!");
        pool.fs.audit().unwrap();
        drop(pool);
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false)
            .unwrap()
            .grow_metadata(12 * MIB)
            .unwrap();
        assert_eq!(pool.fs.capacity_usage().unwrap(), reclaimed);
        pool.fs
            .write_at("live", id, 0, b"after", &pool.layout)
            .unwrap();
        assert_eq!(pool.fs.read_at("saved", id, 0, 100).unwrap(), b"historic");
        pool.fs.audit().unwrap();
    }
}
