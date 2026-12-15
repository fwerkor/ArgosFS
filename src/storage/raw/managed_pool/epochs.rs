//! Identity-bound configuration epochs. A fresh tree is fully certified
//! before voting. Publication requires both old and new majorities.
use super::*;
use serde::{Deserialize, Serialize};

// Fixed bootstrap envelope: leave the remaining reserved allocator space
// untouched. The payload uses the shared, bounded compressed record codec.
const SLOT_BYTES: usize = 1024 * 1024;
const EPOCH_MAGIC: &[u8; 8] = b"ARGMGE03";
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
    /// Independent redundancy groups. Fresh formats derive these from the
    /// member `vdev_index` fields; single-vdev pools have exactly one entry.
    #[serde(default)]
    pub vdevs: Vec<Vdev>,
    /// Physical capacity admitted by a certified resize. Genesis headers
    /// remain immutable; their original backup area is never allocated.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub grown_ends: BTreeMap<String, u64>,
    pub active: Vec<Arena>,
    pub regions: Vec<DataRegion>,
}
fn derive_vdevs(headers: &[RawSuperblock]) -> Result<Vec<Vdev>> {
    if headers.is_empty() {
        return Err(bad("empty managed member set"));
    }
    let mut groups: BTreeMap<u32, Vec<&RawSuperblock>> = BTreeMap::new();
    for sb in headers {
        groups.entry(sb.vdev_index).or_default().push(sb);
    }
    let mut vdevs = Vec::with_capacity(groups.len());
    for (id, group) in groups {
        let first = group[0];
        if first.k == 0
            || first.k.checked_add(first.m).map(|n| n as usize) != Some(group.len())
            || group.iter().any(|sb| sb.k != first.k || sb.m != first.m)
        {
            return Err(bad("invalid vdev member grouping"));
        }
        let mut devices: Vec<String> = group.iter().map(|sb| sb.disk_id.clone()).collect();
        devices.sort();
        vdevs.push(Vdev {
            id,
            data_shards: first.k,
            parity_shards: first.m,
            devices,
        });
    }
    Ok(vdevs)
}

fn validate_vdevs(epoch: &Epoch, headers: &[RawSuperblock]) -> Result<()> {
    if epoch.vdevs.is_empty() || epoch.vdevs.len() > LIMIT {
        return Err(bad("invalid managed vdev set"));
    }
    let member_ids = headers
        .iter()
        .map(|sb| sb.disk_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    let mut seen_ids = BTreeSet::new();
    for vdev in &epoch.vdevs {
        if !seen_ids.insert(vdev.id)
            || vdev.data_shards == 0
            || vdev.devices.is_empty()
            || vdev.devices.len() > LIMIT
            || vdev
                .data_shards
                .checked_add(vdev.parity_shards)
                .map(|n| n as usize)
                != Some(vdev.devices.len())
        {
            return Err(bad("invalid managed vdev geometry"));
        }
        for device in &vdev.devices {
            if !member_ids.contains(device.as_str()) || !seen.insert(device.as_str()) {
                return Err(bad("managed vdev device membership mismatch"));
            }
            let sb = headers
                .iter()
                .find(|sb| &sb.disk_id == device)
                .ok_or_else(|| bad("managed vdev unknown member"))?;
            if sb.vdev_index != vdev.id {
                return Err(bad("managed vdev member geometry mismatch"));
            }
        }
    }
    let first = &epoch.vdevs[0];
    if seen.len() != headers.len() || epoch.k != first.data_shards || epoch.m != first.parity_shards
    {
        return Err(bad("managed vdev set does not cover every member"));
    }
    Ok(())
}

impl Epoch {
    pub fn initial(headers: &[RawSuperblock]) -> Result<Self> {
        let vdevs = derive_vdevs(headers)?;
        let first = vdevs
            .first()
            .ok_or_else(|| bad("managed pool requires at least one vdev"))?;
        let regions = geometry(headers);
        let active = headers
            .iter()
            .map(|sb| Arena {
                disk_id: sb.disk_id.clone(),
                offset: sb.metadata.offset,
                length: sb.metadata.length,
            })
            .collect();
        Ok(Self {
            number: 0,
            members: headers.to_vec(),
            previous: Vec::new(),
            replacements: BTreeSet::new(),
            source: None,
            next_disk_index: headers.len() as u64,
            k: first.data_shards,
            m: first.parity_shards,
            vdevs,
            grown_ends: BTreeMap::new(),
            active,
            regions,
        })
    }

    pub(super) fn root_members(&self) -> Vec<String> {
        if self.vdevs.len() <= 1 {
            self.members.iter().map(|sb| sb.disk_id.clone()).collect()
        } else {
            self.vdevs[0].devices.clone()
        }
    }

    pub(super) fn root_arenas(&self) -> Vec<Arena> {
        let roots = self.root_members().into_iter().collect::<BTreeSet<_>>();
        self.active
            .iter()
            .filter(|arena| roots.contains(&arena.disk_id))
            .cloned()
            .collect()
    }

    pub(super) fn vdev_for_disk(&self, disk: &str) -> Option<&Vdev> {
        self.vdevs
            .iter()
            .find(|v| v.devices.iter().any(|d| d == disk))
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
            || self.next_disk_index > u64::from(u32::MAX) + 1
        {
            return Err(bad("invalid managed membership/layout"));
        }
        validate_vdevs(self, &self.members)?;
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
        super::geometry::validate(self, headers)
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
        Err(ArgosError::FileTooLarge(_)) => Ok(serde_json::to_vec(epoch)?),
        Err(err) => Err(err),
    }
}
pub(super) fn encode(epoch: &Epoch, headers: &[RawSuperblock]) -> Result<Vec<u8>> {
    epoch.validate(headers)?;
    if epoch.number == 0 {
        return Err(bad("initial epoch has no serialized vote"));
    }
    let bytes = payload(epoch)?;
    if bytes.len() > SLOT_BYTES - 80 {
        return Err(bad("configuration descriptor exceeds epoch slot size"));
    }
    let mut out = vec![0; SLOT_BYTES];
    out[..8].copy_from_slice(EPOCH_MAGIC);
    out[8..16].copy_from_slice(&(bytes.len() as u64).to_be_bytes());
    out[16..48].copy_from_slice(&crate::util::digest(&encode_catalog(headers)?));
    out[48..48 + bytes.len()].copy_from_slice(&bytes);
    let digest = crate::util::digest(&out[..SLOT_BYTES - 32]);
    out[SLOT_BYTES - 32..].copy_from_slice(&digest);
    Ok(out)
}
fn decode(bytes: &[u8], headers: &[RawSuperblock], slot: usize) -> Result<Option<Epoch>> {
    if bytes.len() == SLOT_BYTES && bytes.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    let damaged = || ArgosError::CorruptedMetadata("corrupt managed arena epoch vote".into());
    if bytes.len() != SLOT_BYTES
        || &bytes[..8] != EPOCH_MAGIC
        || bytes[16..48] != crate::util::digest(&encode_catalog(headers)?)[..]
        || bytes[SLOT_BYTES - 32..] != crate::util::digest(&bytes[..SLOT_BYTES - 32])[..]
    {
        return Err(damaged());
    }
    let len = usize::try_from(u64::from_be_bytes(bytes[8..16].try_into().unwrap()))
        .map_err(|_| damaged())?;
    if len == 0 || len > SLOT_BYTES - 80 || bytes[48 + len..SLOT_BYTES - 32].iter().any(|&b| b != 0)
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
    if epoch.number == 0 || epoch.number % 2 != slot as u64 {
        return Err(damaged());
    }
    Ok(Some(epoch))
}
fn read_vote(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    genesis: &[RawSuperblock],
    slot: usize,
) -> Result<Option<Epoch>> {
    let mut bytes = vec![0; SLOT_BYTES];
    backend.read_at(&sb.disk_id, offset(sb, slot)?, &mut bytes)?;
    decode(&bytes, genesis, slot)
}
fn write_vote(
    backend: &dyn StorageBackend,
    sb: &RawSuperblock,
    epoch: &Epoch,
    bytes: &[u8],
) -> Result<()> {
    let slot = (epoch.number % 2) as usize;
    write_slot(backend, sb, slot, bytes)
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
fn root_ids(members: &[RawSuperblock]) -> BTreeSet<String> {
    if let Some(first) = members.first() {
        let has_multiple = members.iter().any(|sb| sb.vdev_index != first.vdev_index);
        if !has_multiple {
            return members.iter().map(|sb| sb.disk_id.clone()).collect();
        }
        let min_vdev = members.iter().map(|sb| sb.vdev_index).min().unwrap();
        members
            .iter()
            .filter(|sb| sb.vdev_index == min_vdev)
            .map(|sb| sb.disk_id.clone())
            .collect()
    } else {
        BTreeSet::new()
    }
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
    let roots = root_ids(members);
    let count = votes
        .iter()
        .filter(|(sb, v)| {
            roots.contains(&sb.disk_id) && contains(members, sb) && v.as_ref() == Some(epoch)
        })
        .count();
    !roots.is_empty() && count > roots.len() / 2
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
    let roots = root_ids(&chosen.members);
    let present_roots = chosen
        .members
        .iter()
        .filter(|sb| roots.contains(&sb.disk_id) && contains(supplied, sb))
        .count();
    if present_roots <= roots.len() / 2 {
        return Err(bad("insufficient selected configuration members"));
    }
    if present != chosen.members.len()
        && votes.iter().any(|(sb, v)| {
            roots.contains(&sb.disk_id)
                && contains(&chosen.members, sb)
                && v.as_ref() != Some(&chosen)
        })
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
    let old_roots = root_ids(&epoch.previous);
    let new_roots = root_ids(&epoch.members);
    let old_votes = union
        .iter()
        .filter(|s| old_roots.contains(&s.disk_id) && contains(&epoch.previous, s))
        .count();
    let new_votes = union
        .iter()
        .filter(|s| new_roots.contains(&s.disk_id) && contains(&epoch.members, s))
        .count();
    if old_roots.is_empty()
        || new_roots.is_empty()
        || old_votes <= old_roots.len() / 2
        || new_votes <= new_roots.len() / 2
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
    fn configuration_descriptor_handles_full_coding_width() {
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
                sb.required_feature_flags = BLOCK_TREE_FLAGS;
                set_metadata_length(
                    &mut sb,
                    crate::storage::raw::paged_metadata::block_tree::ROOT_RING_SIZE,
                )
                .unwrap();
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
            let original: Vec<u64> = pool
                .fs
                .capacity_usage()
                .unwrap()
                .into_iter()
                .map(|u| u.capacity)
                .collect();
            for path in &paths {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_len(192 * MIB)
                    .unwrap();
            }
            assert_eq!(pool.grow_members_mounted().unwrap(), 288 * MIB);
            let expanded: Vec<u64> = pool
                .fs
                .capacity_usage()
                .unwrap()
                .into_iter()
                .map(|u| u.capacity)
                .collect();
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
            let current: Vec<u64> = pool
                .fs
                .capacity_usage()
                .unwrap()
                .into_iter()
                .map(|u| u.capacity)
                .collect();
            assert_eq!(
                current,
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
            let after: Vec<u64> = pool
                .fs
                .capacity_usage()
                .unwrap()
                .into_iter()
                .map(|u| u.capacity)
                .collect();
            assert_eq!(after, expanded);
            verify(&pool, id);
        }
    }

    #[test]
    fn certificate_prevents_rollback_when_new_votes_disappear() {
        let (_dir, paths, pool, _) = fixture();
        let pool = pool.reconfigure(&[], &[], 1, 2).unwrap();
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
            .reconfigure(&[], &[], 3, 1)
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
        let pool = pool.reconfigure(&paths[1..], &[], 2, 1).unwrap();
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
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), 1);
        assert_eq!(pool.available.len(), 3);
        assert_eq!(pool.fs.read_at("live", file, 0, 100).unwrap(), b"source");
        // Evacuate pre-existing 1+0 metadata/data blocks off disk-0000 onto the
        // new 2+1 layout before verifying degraded open without disk-0000.
        let evac_layout = ObjectLayout {
            data_shards: 1,
            parity_shards: 1,
            devices: vec!["disk-0001".into(), "disk-0002".into()],
            ..pool.layout.clone()
        };
        pool.fs.start_evacuation("disk-0000", evac_layout).unwrap();
        for _ in 0..32 {
            if pool.fs.evacuation_step(64).unwrap().complete {
                break;
            }
        }
        pool.fs.cancel_evacuation().unwrap();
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
        // Add new members, evacuate old members, then remove old members.
        let mut pool = pool.reconfigure(&paths[3..], &[], 3, 3).unwrap();
        let new_members: Vec<String> = pool
            .available
            .iter()
            .filter(|id| !removed.contains(id))
            .cloned()
            .collect();
        let target_layout = ObjectLayout {
            data_shards: 2,
            parity_shards: 1,
            devices: new_members.clone(),
            ..pool.layout.clone()
        };
        for disk in &removed {
            pool.fs
                .start_evacuation(disk, target_layout.clone())
                .unwrap();
            for _ in 0..32 {
                if pool.fs.evacuation_step(64).unwrap().complete {
                    break;
                }
            }
            assert!(pool.fs.evacuation_progress().unwrap().unwrap().complete);
            pool.fs.cancel_evacuation().unwrap();
        }
        pool.reclaim_metadata_mounted().unwrap();
        let pool = pool.reconfigure(&[], &removed, 2, 1).unwrap();
        let old = FileBlockBackend::open_loop_exclusive(
            removed
                .iter()
                .cloned()
                .zip(paths[..3].iter().cloned())
                .collect(),
        )
        .unwrap();
        let union = pool.backend.join_claimed(&old).unwrap();
        let epoch_num = pool.epoch.number;
        let slot = (epoch_num % 2) as usize;
        // Simulate an interrupted prepare with new majority (2 of 3) but an
        // old majority (4 of 6: all 3 removed + new_members[0]) still at the
        // previous epoch. No certificate may be fabricated from the new quorum.
        for sb in pool.epoch.members.iter().chain(pool.epoch.previous.iter()) {
            union
                .write_at(
                    &sb.disk_id,
                    cert_offset(sb, slot).unwrap(),
                    &[0; CERT_BYTES],
                )
                .unwrap();
            if removed.contains(&sb.disk_id) || sb.disk_id == new_members[0] {
                write_slot(&union, sb, slot, &vec![0; SLOT_BYTES]).unwrap();
            }
            union.flush_device(&sb.disk_id).unwrap();
        }
        drop(union);
        drop(old);
        drop(pool);
        assert!(ManagedPool::open(BackendKind::LoopBlock, &paths[3..], false).is_err());
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.metadata_epoch(), epoch_num - 1);
        assert_eq!(pool.available.len(), 6);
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
        assert!(matches!(result, Err(e) if e.to_string().contains("predecessor advanced")));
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
            .reconfigure(&[], &[], 1, 2)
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
            .reconfigure(&[], &[], 2, 1)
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
