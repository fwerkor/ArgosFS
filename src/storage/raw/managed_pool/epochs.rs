//! Identity-bound configuration epochs. A fresh tree is fully certified
//! before voting. Publication requires both old and new majorities.
use super::*;
use serde::{Deserialize, Serialize};

// Fixed bootstrap envelope: leave the remaining reserved allocator space
// untouched. The payload uses the shared, bounded compressed record codec.
const SLOT_BYTES: usize = 1024 * 1024;
const EPOCH_MAGIC: &[u8; 8] = b"ARGMGE03";
const EXTERNAL_MAGIC: &[u8; 8] = b"ARGMGX01";
const CERT_MAGIC: &[u8; 8] = b"ARGMGC01";
const CERT_BYTES: usize = 4096;
pub(super) const FLAGS: u64 = REQUIRED_FEATURE_MANAGED_METADATA
    | REQUIRED_FEATURE_MANAGED_EPOCHS
    | REQUIRED_FEATURE_MANAGED_TOPOLOGY
    | REQUIRED_FEATURE_MANAGED_REPLACEMENT
    | REQUIRED_FEATURE_MANAGED_MULTI_REPLACEMENT
    | REQUIRED_FEATURE_MANAGED_BLOCK_AGGREGATES
    | REQUIRED_FEATURE_MANAGED_ORDERED_ACL
    | REQUIRED_FEATURE_MANAGED_FULL_ADDRESS
    | REQUIRED_FEATURE_MANAGED_COMPACT_EPOCH
    | REQUIRED_FEATURE_MANAGED_ELASTIC_ADDRESS
    | REQUIRED_FEATURE_MANAGED_ELASTIC_VOTES;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Epoch {
    pub number: u64,
    pub members: Vec<RawSuperblock>,
    pub previous: Vec<RawSuperblock>,
    pub replacements: BTreeSet<String>,
    pub source: Option<(u64, [u8; 32])>,
    pub next_disk_index: u64,
    pub k: u32,
    pub m: u32,
    /// Physical capacity admitted by a certified resize. Genesis headers
    /// remain immutable; their original backup area is never allocated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub grown_ends: BTreeMap<String, u64>,
    /// Each parity has its own reserved physical payload extent. A new vote
    /// can replace only the inactive parity's reservation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vote_reserves: BTreeMap<String, [Option<RawRegion>; 2]>,
    pub active: Vec<Arena>,
    pub regions: Vec<DataRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<super::segmented::SegmentLayout>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spare_segments: Vec<super::segmented::SegmentLayout>,
}
impl Epoch {
    pub fn initial(headers: &[RawSuperblock]) -> Result<Self> {
        let regions = geometry(headers);
        let (segments, active) = if block_tree_enabled(headers) {
            let active = headers
                .iter()
                .map(|sb| Arena {
                    disk_id: sb.disk_id.clone(),
                    offset: sb.metadata.offset,
                    length: sb.metadata.length,
                })
                .collect();
            (Vec::new(), active)
        } else {
            let segments = super::segmented::initial(headers)?;
            let active = segments.iter().map(|s| s.arena.clone()).collect();
            (segments, active)
        };
        Ok(Self {
            number: 0,
            members: headers.to_vec(),
            previous: Vec::new(),
            replacements: BTreeSet::new(),
            source: None,
            next_disk_index: headers.len() as u64,
            k: headers[0].k,
            m: headers[0].m,
            grown_ends: BTreeMap::new(),
            vote_reserves: BTreeMap::new(),
            active,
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
            || self.next_disk_index > u64::from(u32::MAX) + 1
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
                    || sb.chunk_size != headers[0].chunk_size
                    || sb.disk_id != format!("disk-{:04}", sb.disk_index)
                    || u64::from(sb.disk_index) >= self.next_disk_index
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
        super::segmented::validate(self, headers)
    }
}
fn offset(sb: &RawSuperblock, slot: usize) -> Result<u64> {
    let end = CATALOG_BYTES + 2 * SLOT_BYTES + 2 * CERT_BYTES;
    if sb.allocator.length < end as u64 {
        return Err(bad("allocator region too small for epoch slots"));
    }
    Ok(sb.allocator.offset + CATALOG_BYTES as u64 + slot as u64 * SLOT_BYTES as u64)
}
fn payload(epoch: &Epoch) -> Result<Vec<u8>> {
    match super::super::paged_metadata::typed::encode_record(epoch) {
        Ok(bytes) => Ok(bytes),
        // The bounded small-record codec is an optimization, not an on-disk
        // topology limit. Very large descriptors use streaming-friendly JSON.
        Err(ArgosError::FileTooLarge(_)) => Ok(serde_json::to_vec(epoch)?),
        Err(err) => Err(err),
    }
}
fn envelope_len(payload: usize) -> Result<usize> {
    payload
        .checked_add(80)
        .and_then(|n| n.checked_add(4095))
        .map(|n| (n / 4096 * 4096).max(SLOT_BYTES))
        .ok_or_else(|| bad("configuration descriptor size overflow"))
}
pub(super) fn encoded_len(epoch: &Epoch) -> Result<u64> {
    Ok(envelope_len(payload(epoch)?.len())? as u64)
}
pub(super) fn reserve_for(epoch: &Epoch, disk: &str, slot: usize) -> Option<RawRegion> {
    epoch.vote_reserves.get(disk).and_then(|r| r[slot])
}
pub(super) fn slot_capacity(epoch: &Epoch, disk: &str, slot: usize) -> u64 {
    reserve_for(epoch, disk, slot).map_or(SLOT_BYTES as u64, |r| r.length)
}
pub(super) fn can_store(epoch: &Epoch, bytes: u64) -> bool {
    required_voters(epoch)
        .iter()
        .all(|sb| slot_capacity(epoch, &sb.disk_id, (epoch.number % 2) as usize) >= bytes)
}
pub(super) fn encode(epoch: &Epoch, headers: &[RawSuperblock]) -> Result<Vec<u8>> {
    epoch.validate(headers)?;
    if epoch.number == 0 {
        return Err(bad("initial epoch has no serialized vote"));
    }
    let bytes = payload(epoch)?;
    let size = envelope_len(bytes.len())?;
    if !can_store(epoch, size as u64) {
        return Err(bad(
            "configuration descriptor needs a larger physical reservation",
        ));
    }
    let mut out = vec![0; size];
    out[..8].copy_from_slice(EPOCH_MAGIC);
    out[8..16].copy_from_slice(&(bytes.len() as u64).to_be_bytes());
    out[16..48].copy_from_slice(&crate::util::digest(&encode_catalog(headers)?));
    out[48..48 + bytes.len()].copy_from_slice(&bytes);
    let digest = crate::util::digest(&out[..size - 32]);
    out[size - 32..].copy_from_slice(&digest);
    Ok(out)
}
fn decode(bytes: &[u8], headers: &[RawSuperblock], slot: usize) -> Result<Option<Epoch>> {
    if bytes.len() == SLOT_BYTES && bytes.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    let size = bytes.len();
    let damaged = || ArgosError::CorruptedMetadata("corrupt managed arena epoch vote".into());
    if size < SLOT_BYTES
        || !size.is_multiple_of(4096)
        || &bytes[..8] != EPOCH_MAGIC
        || bytes[16..48] != crate::util::digest(&encode_catalog(headers)?)[..]
        || bytes[size - 32..] != crate::util::digest(&bytes[..size - 32])[..]
    {
        return Err(damaged());
    }
    let len = usize::try_from(u64::from_be_bytes(bytes[8..16].try_into().unwrap()))
        .map_err(|_| damaged())?;
    if len == 0
        || len > size - 80
        || envelope_len(len)? != size
        || bytes[48 + len..size - 32].iter().any(|&b| b != 0)
    {
        return Err(damaged());
    }
    let data = &bytes[48..48 + len];
    let epoch: Epoch = if data.first() == Some(&b'{') {
        serde_json::from_slice(data)?
    } else {
        super::super::paged_metadata::typed::decode_record(data)?
    };
    epoch.validate(headers)?;
    if epoch.number == 0 || epoch.number % 2 != slot as u64 || !can_store(&epoch, size as u64) {
        return Err(damaged());
    }
    Ok(Some(epoch))
}
/// Read the fixed bootstrap anchor first. The digest authenticates every
/// external byte; the decoded epoch must in turn own the exact locator.
fn read_vote(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    genesis: &[RawSuperblock],
    slot: usize,
) -> Result<Option<Epoch>> {
    let mut anchor = vec![0; SLOT_BYTES];
    backend.read_at(&sb.disk_id, offset(sb, slot)?, &mut anchor)?;
    if &anchor[..8] != EXTERNAL_MAGIC {
        return decode(&anchor, genesis, slot);
    }
    let damaged = || ArgosError::CorruptedMetadata("corrupt external configuration vote".into());
    if anchor[64..80] != sb.device_uuid.as_bytes()[..]
        || anchor[88..SLOT_BYTES - 32].iter().any(|b| *b != 0)
        || anchor[SLOT_BYTES - 32..] != crate::util::digest(&anchor[..SLOT_BYTES - 32])[..]
    {
        return Err(damaged());
    }
    let len = u64::from_be_bytes(anchor[8..16].try_into().unwrap());
    let region = RawRegion {
        offset: u64::from_be_bytes(anchor[16..24].try_into().unwrap()),
        length: u64::from_be_bytes(anchor[24..32].try_into().unwrap()),
    };
    let capacity = backend.capacity(&sb.disk_id)?;
    if len < SLOT_BYTES as u64
        || len > region.length
        || !len.is_multiple_of(4096)
        || region.offset < sb.data.offset
        || !region.offset.is_multiple_of(4096)
        || !region.length.is_multiple_of(4096)
        || region
            .offset
            .checked_add(region.length)
            .is_none_or(|end| end > capacity)
    {
        return Err(damaged());
    }
    let len = usize::try_from(len).map_err(|_| damaged())?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| bad("configuration vote exceeds available memory"))?;
    bytes.resize(len, 0);
    backend.read_at(&sb.disk_id, region.offset, &mut bytes)?;
    if anchor[32..64] != crate::util::digest(&bytes)[..] {
        return Err(damaged());
    }
    let epoch = decode(&bytes, genesis, slot)?.ok_or_else(damaged)?;
    if epoch.number != u64::from_be_bytes(anchor[80..88].try_into().unwrap())
        || reserve_for(&epoch, &sb.disk_id, slot) != Some(region)
    {
        return Err(damaged());
    }
    Ok(Some(epoch))
}
fn write_vote(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    epoch: &Epoch,
    bytes: &[u8],
) -> Result<()> {
    let slot = (epoch.number % 2) as usize;
    if let Some(region) = reserve_for(epoch, &sb.disk_id, slot) {
        let capacity = backend.capacity(&sb.disk_id)?;
        if bytes.len() as u64 > region.length
            || region
                .offset
                .checked_add(region.length)
                .is_none_or(|end| end > capacity)
        {
            return Err(bad("external configuration vote exceeds reserved extent"));
        }
        backend.write_at(&sb.disk_id, region.offset, bytes)?;
        backend.flush_device(&sb.disk_id)?;
        let mut actual = vec![0; bytes.len()];
        backend.read_at(&sb.disk_id, region.offset, &mut actual)?;
        if actual != bytes {
            return Err(bad("external configuration vote readback failed"));
        }
        let mut anchor = vec![0; SLOT_BYTES];
        anchor[..8].copy_from_slice(EXTERNAL_MAGIC);
        anchor[8..16].copy_from_slice(&(bytes.len() as u64).to_be_bytes());
        anchor[16..24].copy_from_slice(&region.offset.to_be_bytes());
        anchor[24..32].copy_from_slice(&region.length.to_be_bytes());
        anchor[32..64].copy_from_slice(&crate::util::digest(bytes));
        anchor[64..80].copy_from_slice(sb.device_uuid.as_bytes());
        anchor[80..88].copy_from_slice(&epoch.number.to_be_bytes());
        let digest = crate::util::digest(&anchor[..SLOT_BYTES - 32]);
        anchor[SLOT_BYTES - 32..].copy_from_slice(&digest);
        write_slot(backend, sb, slot, &anchor)
    } else {
        if bytes.len() != SLOT_BYTES {
            return Err(bad("missing external configuration reservation"));
        }
        write_slot(backend, sb, slot, bytes)
    }
}
fn write_slot(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    slot: usize,
    bytes: &[u8],
) -> Result<()> {
    if bytes.len() != SLOT_BYTES {
        return Err(bad("invalid fixed configuration anchor size"));
    }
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
fn cert_bytes(epoch: &Epoch, identity: [u8; 32], sb: &RawSuperblock) -> Vec<u8> {
    let mut bytes = vec![0; CERT_BYTES];
    bytes[..8].copy_from_slice(CERT_MAGIC);
    bytes[8..16].copy_from_slice(&epoch.number.to_be_bytes());
    bytes[16..48].copy_from_slice(&identity);
    bytes[48..64].copy_from_slice(sb.device_uuid.as_bytes());
    let digest = crate::util::digest(&bytes[..CERT_BYTES - 32]);
    bytes[CERT_BYTES - 32..].copy_from_slice(&digest);
    bytes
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
        || bytes[CERT_BYTES - 32..] != crate::util::digest(&bytes[..CERT_BYTES - 32])[..]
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
    let digest = identity(epoch, genesis)?;
    for sb in supplied
        .iter()
        .filter(|s| contains(&epoch.members, s) || contains(&epoch.previous, s))
    {
        let expected = cert_bytes(epoch, digest, sb);
        if read_certificate(backend, sb, slot)? == Some((epoch.number, digest)) {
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
    Ok(crate::util::digest(&encode(epoch, genesis)?))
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
            let (epoch, vote) = match read_vote(backend, sb, genesis, slot) {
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
            if current {
                write_vote(backend, &slot.sb, chosen, &encode(chosen, genesis)?)?;
            } else {
                write_slot(backend, &slot.sb, slot.slot, &vec![0; SLOT_BYTES])?;
            }
        }
        if slot.certificate {
            let bytes = if current {
                cert_bytes(chosen, identity(chosen, genesis)?, &slot.sb)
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
            write_vote(backend, sb, chosen, &encode(chosen, genesis)?)?;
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
        write_vote(backend, sb, epoch, &bytes)?;
    }
    certify(backend, genesis, epoch, &union)
}
impl ManagedPool {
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
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 1, "epoch-test").unwrap();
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
    fn external_configuration_reservation_reopens_and_repairs_damaged_payload() {
        let (_dir, paths, mut pool, id) = fixture();
        let old = pool.fs.capacity_usage().unwrap();
        pool.reserve_configuration_mounted(2 * MIB).unwrap();
        assert_eq!(pool.metadata_epoch(), 2);
        assert!(pool
            .fs
            .capacity_usage()
            .unwrap()
            .iter()
            .zip(&old)
            .all(|(n, o)| n.capacity < o.capacity));
        for sb in &pool.epoch.members {
            for slot in 0..2 {
                assert!(slot_capacity(&pool.epoch, &sb.disk_id, slot) >= 2 * MIB);
            }
            let slot = (pool.epoch.number % 2) as usize;
            let mut magic = [0; 8];
            pool.backend
                .read_at(&sb.disk_id, offset(sb, slot).unwrap(), &mut magic)
                .unwrap();
            assert_eq!(&magic, EXTERNAL_MAGIC);
            assert_eq!(
                read_vote(&pool.backend, sb, &pool.headers, slot).unwrap(),
                Some(pool.epoch.clone())
            );
        }
        verify(&pool, id);
        pool.extend_metadata_mounted(MIB).unwrap();
        let epoch = pool.epoch.clone();
        let sb = &epoch.members[0];
        let slot = (epoch.number % 2) as usize;
        let extent = reserve_for(&epoch, &sb.disk_id, slot).unwrap();
        pool.backend
            .write_at(&sb.disk_id, extent.offset + 128, &[0xff; 32])
            .unwrap();
        pool.backend.flush_device(&sb.disk_id).unwrap();
        assert!(read_vote(&pool.backend, sb, &pool.headers, slot).is_err());
        drop(pool);
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.epoch, epoch);
        assert_eq!(
            read_vote(&pool.backend, sb, &pool.headers, slot).unwrap(),
            Some(epoch.clone())
        );
        verify(&pool, id);
        pool.compact_metadata_mounted().unwrap();
        verify(&pool, id);
        let larger = 8 * MIB;
        pool.reserve_configuration_mounted(larger).unwrap();
        for sb in &pool.epoch.members {
            for slot in 0..2 {
                assert!(slot_capacity(&pool.epoch, &sb.disk_id, slot) >= larger);
            }
        }
        verify(&pool, id);
        drop(pool);
        verify(
            &ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap(),
            id,
        );
    }

    #[test]
    fn external_configuration_votes_preserve_predecessor_on_interrupted_publication() {
        for written in [1, 2] {
            let (_dir, paths, mut pool, id) = fixture();
            pool.reserve_configuration_mounted(2 * MIB).unwrap();
            let prior = pool.epoch.clone();
            pool.extend_metadata_mounted(MIB).unwrap();
            let staged = pool.epoch.clone();
            let slot = (staged.number % 2) as usize;
            for (i, sb) in staged.members.iter().enumerate() {
                pool.backend
                    .write_at(
                        &sb.disk_id,
                        cert_offset(sb, slot).unwrap(),
                        &[0; CERT_BYTES],
                    )
                    .unwrap();
                if i >= written {
                    // No published anchor: the external bytes alone are not
                    // an eligible vote and do not destroy the predecessor.
                    write_slot(&pool.backend, sb, slot, &vec![0; SLOT_BYTES]).unwrap();
                }
                pool.backend.flush_device(&sb.disk_id).unwrap();
            }
            drop(pool);
            let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
            assert_eq!(
                pool.epoch.number,
                if written == 1 {
                    prior.number
                } else {
                    staged.number
                }
            );
            verify(&pool, id);
            if written == 1 {
                pool.ensure_metadata_headroom(512).unwrap();
            }
            assert_eq!(pool.epoch.number, staged.number);
            verify(&pool, id);
        }
    }

    #[test]
    fn descriptor_larger_than_inline_slot_round_trips_external_extent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.img");
        let capacity = 4 * 1024 * MIB;
        std::fs::File::create(&path)
            .unwrap()
            .set_len(capacity)
            .unwrap();
        let mut sb = RawSuperblock::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "disk-0000".into(),
            0,
            1,
            0,
            65536,
            capacity,
            "external".into(),
        )
        .unwrap();
        sb.required_feature_flags = FLAGS | super::super::segmented::FLAG;
        super::super::segmented::provision_header(&mut sb).unwrap();
        let headers = vec![sb.clone()];
        let mut epoch = Epoch::initial(&headers).unwrap();
        epoch.number = 1;
        epoch.previous = headers.clone();
        epoch.source = Some((1, [11; 32]));
        let region = &mut epoch.regions[0];
        let end = region.end;
        let start = region.start + 4096;
        region.end = start;
        // A large fragmented geometry with alternating metadata and data
        // pages. Construct directly to avoid quadratic fixture generation.
        for i in 0..220_000u64 {
            let at = start + i * 8192;
            epoch.segments[0].segments.push(RawRegion {
                offset: at,
                length: 4096,
            });
            region.additional.push((at + 4096, at + 8192));
        }
        region.additional.last_mut().unwrap().1 = end;
        let size = encoded_len(&epoch).unwrap();
        assert!(size > SLOT_BYTES as u64, "encoded length {size}");
        super::super::segmented::plan_vote_storage(&mut epoch, 0).unwrap();
        let bytes = encode(&epoch, &headers).unwrap();
        assert!(bytes.len() > SLOT_BYTES);
        let backend =
            FileBlockBackend::open_loop_exclusive(vec![(sb.disk_id.clone(), path)]).unwrap();
        write_vote(&backend, &sb, &epoch, &bytes).unwrap();
        assert_eq!(
            read_vote(&backend, &sb, &headers, 1).unwrap(),
            Some(epoch.clone())
        );
        let reserve = reserve_for(&epoch, &sb.disk_id, 1).unwrap();
        backend
            .write_at(&sb.disk_id, reserve.offset + 100, &[0xff; 8])
            .unwrap();
        assert!(read_vote(&backend, &sb, &headers, 1).is_err());
    }

    #[test]
    fn configuration_descriptor_handles_full_coding_width_and_many_segments() {
        let uuid = Uuid::new_v4();
        let headers = (0..LIMIT)
            .map(|index| {
                let mut sb = RawSuperblock::new(
                    uuid,
                    Uuid::new_v4(),
                    format!("disk-{index:04}"),
                    index as u32,
                    128,
                    128,
                    65536,
                    96 * MIB,
                    "full-width".into(),
                )
                .unwrap();
                sb.required_feature_flags = FLAGS | super::super::segmented::FLAG;
                super::super::segmented::provision_header(&mut sb).unwrap();
                sb
            })
            .collect::<Vec<_>>();
        let catalog = encode_catalog(&headers).unwrap();
        assert_eq!(decode_catalog(&catalog).unwrap(), headers);
        let mut epoch = Epoch::initial(&headers).unwrap();
        epoch.number = 1;
        epoch.previous = headers.clone();
        epoch.source = Some((1, [42; 32]));
        epoch.next_disk_index = 10_001;
        // These are disjoint physical pages, deliberately not merged:
        // logical order is reverse physical order, as in tail extensions.
        for (layout, region) in epoch.segments.iter_mut().zip(&mut epoch.regions) {
            for _ in 0..130 {
                let offset = region.end - 4096;
                region.carve_extent(offset, 4096).unwrap();
                layout.segments.push(RawRegion {
                    offset,
                    length: 4096,
                });
            }
        }
        assert!(epoch.segments.iter().all(|l| l.segments.len() == 131));
        let bytes = encode(&epoch, &headers).unwrap();
        assert_eq!(decode(&bytes, &headers, 1).unwrap(), Some(epoch.clone()));
        epoch.next_disk_index = u64::from(u32::MAX) + 1;
        let bytes = encode(&epoch, &headers).unwrap();
        assert_eq!(decode(&bytes, &headers, 1).unwrap(), Some(epoch.clone()));
        epoch.next_disk_index += 1;
        assert!(encode(&epoch, &headers).is_err());
        let mut corrupt = bytes;
        corrupt[100] ^= 0xff;
        assert!(decode(&corrupt, &headers, 1).is_err());
    }

    #[test]
    fn interrupted_physical_growth_recovers_old_or_new_capacity_by_quorum() {
        for written in [1, 2] {
            let (_dir, paths, mut pool, id) = fixture();
            let original = pool.metadata_address_bytes();
            for path in &paths {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_len(192 * MIB)
                    .unwrap();
            }
            assert_eq!(pool.grow_members_mounted().unwrap(), 288 * MIB);
            let expanded = pool.metadata_address_bytes();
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
            let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
            assert_eq!(pool.metadata_epoch(), u64::from(written >= 2));
            assert_eq!(
                pool.metadata_address_bytes(),
                if written >= 2 {
                    expanded.clone()
                } else {
                    original
                }
            );
            verify(&pool, id);
            if written == 1 {
                assert_eq!(pool.grow_members_mounted().unwrap(), 288 * MIB);
            }
            assert_eq!(pool.metadata_address_bytes(), expanded);
            verify(&pool, id);
        }
    }

    #[test]
    fn segmented_interrupted_extension_votes_recover_by_majority() {
        for (written, expected) in [(0, 0), (1, 0), (2, 1), (3, 1)] {
            let (_dir, paths, pool, id) = fixture();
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
        let pool = pool.extend_metadata(12 * MIB).unwrap();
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
        let pool = ManagedPool::format(BackendKind::LoopBlock, &paths, 2, 2, "even")
            .unwrap()
            .extend_metadata(12 * 1024 * 1024)
            .unwrap();
        let backend = pool.fs.metadata_backend();
        for sb in &pool.epoch.members {
            backend
                .write_at(&sb.disk_id, cert_offset(sb, 1).unwrap(), &[0; CERT_BYTES])
                .unwrap();
        }
        for sb in pool.epoch.members.iter().skip(2) {
            write_slot(&*backend, sb, 1, &vec![0; SLOT_BYTES]).unwrap();
        }
        drop(backend);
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
        assert!(pool.extend_metadata(64 * 1024 * 1024).is_err());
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
        let mut pool =
            ManagedPool::format(BackendKind::LoopBlock, &paths[..1], 1, 0, "add-interrupt")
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
            .extend_metadata(8 * 1024 * 1024)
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
            .extend_metadata(8 * 1024 * 1024)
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
