//! Same-membership arena switches. A fresh tree is fully certified before
//! any configuration vote is written. Each member votes only its highest
//! durable epoch. An old and new majority cannot coexist.
use super::*;
use serde::{Deserialize, Serialize};

const SLOT_BYTES: usize = 128 * 1024;
const EPOCH_MAGIC: &[u8; 8] = b"ARGMGE01";
const CERT_MAGIC: &[u8; 8] = b"ARGMGC01";
const CERT_BYTES: usize = 4096;
pub(super) const FLAGS: u64 = REQUIRED_FEATURE_MANAGED_V3 | REQUIRED_FEATURE_MANAGED_EPOCHS;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Epoch {
    pub number: u64,
    pub active: Vec<Arena>,
    pub alternate: Vec<Arena>,
    pub regions: Vec<DataRegion>,
}
impl Epoch {
    pub fn initial(headers: &[RawSuperblock]) -> Self {
        let (active, regions) = geometry(headers);
        Self {
            number: 0,
            active,
            alternate: Vec::new(),
            regions,
        }
    }
    fn validate(&self, headers: &[RawSuperblock]) -> Result<()> {
        if self.number == 0 {
            return if *self == Self::initial(headers) {
                Ok(())
            } else {
                Err(bad("invalid initial arena epoch"))
            };
        }
        if self.active.len() != headers.len()
            || self.alternate.len() != headers.len()
            || self.regions.len() != headers.len()
        {
            return Err(bad("invalid epoch membership"));
        }
        for (((sb, a), b), r) in headers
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
fn encode(epoch: &Epoch, headers: &[RawSuperblock]) -> Result<Vec<u8>> {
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
        return Err(bad("corrupt managed arena epoch vote"));
    }
    let len = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if len == 0 || len > SLOT_BYTES - 80 || bytes[48 + len..SLOT_BYTES - 32].iter().any(|&b| b != 0)
    {
        return Err(bad("invalid epoch vote length"));
    }
    let epoch: Epoch = serde_json::from_slice(&bytes[48..48 + len])?;
    epoch.validate(headers)?;
    if epoch.number == 0 || epoch.number % 2 != slot as u64 {
        return Err(bad("epoch vote stored in incorrect slot"));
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
        return Err(bad("corrupt managed arena certificate"));
    }
    let epoch = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
    if epoch == 0 || epoch % 2 != slot as u64 {
        return Err(bad("invalid arena certificate epoch"));
    }
    Ok(Some((epoch, bytes[16..48].try_into().unwrap())))
}
pub(super) fn certify(
    backend: &dyn StorageBackend,
    headers: &[RawSuperblock],
    epoch: &Epoch,
    present: &BTreeSet<String>,
) -> Result<()> {
    if epoch.number == 0 {
        return Ok(());
    }
    let slot = (epoch.number % 2) as usize;
    for sb in headers.iter().filter(|s| present.contains(&s.disk_id)) {
        let expected = cert_bytes(epoch, headers, sb)?;
        if read_certificate(backend, sb, slot)?
            == Some((epoch.number, Sha256::digest(encode(epoch, headers)?).into()))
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
pub(super) fn select(
    backend: &dyn StorageBackend,
    headers: &[RawSuperblock],
    present: &BTreeSet<String>,
) -> Result<(Epoch, Vec<(String, Epoch)>)> {
    let mut votes = Vec::new();
    let mut certificates = Vec::new();
    for sb in headers.iter().filter(|s| present.contains(&s.disk_id)) {
        let mut latest = Epoch::initial(headers);
        for slot in 0..2 {
            if let Some(cert) = read_certificate(backend, sb, slot)? {
                certificates.push(cert);
            }
            let mut bytes = vec![0; SLOT_BYTES];
            backend.read_at(&sb.disk_id, offset(sb, slot)?, &mut bytes)?;
            if let Some(epoch) = decode(&bytes, headers, slot)? {
                if epoch.number > latest.number {
                    latest = epoch;
                }
            }
        }
        votes.push((sb.disk_id.clone(), latest));
    }
    let majority = votes.iter().find_map(|(_, epoch)| {
        (votes.iter().filter(|(_, other)| other == epoch).count() > headers.len() / 2)
            .then_some(epoch.clone())
    });
    // Even-member prepare can stop exactly halfway. With every member
    // exclusively open and an exact adjacent-epoch split, neither old
    // nor new config could have independently admitted writes. Finish
    // the fully staged newer epoch after checking its authenticated tree.
    let chosen = if let Some(epoch) = majority {
        epoch
    } else if present.len() == headers.len() && headers.len().is_multiple_of(2) {
        let newer = votes
            .iter()
            .map(|(_, e)| e)
            .max_by_key(|e| e.number)
            .ok_or_else(|| bad("missing epoch votes"))?;
        let older = votes
            .iter()
            .map(|(_, e)| e)
            .min_by_key(|e| e.number)
            .unwrap();
        if older.number.checked_add(1) != Some(newer.number)
            || votes.iter().filter(|(_, e)| e == newer).count() != headers.len() / 2
            || votes.iter().any(|(_, e)| e != older && e != newer)
        {
            return Err(bad("no recoverable managed arena epoch majority"));
        }
        newer.clone()
    } else {
        return Err(bad(
            "no majority for managed arena epoch; reopen all members",
        ));
    };
    if present.len() != headers.len() && votes.iter().any(|(_, e)| e != &chosen) {
        return Err(bad("mixed arena votes require complete pool recovery"));
    }
    let digest = if chosen.number == 0 {
        None
    } else {
        Some(<[u8; 32]>::from(Sha256::digest(encode(&chosen, headers)?)))
    };
    if certificates.iter().any(|(epoch, hash)| {
        *epoch > chosen.number || *epoch == chosen.number && Some(*hash) != digest
    }) {
        return Err(bad("cannot roll back behind certified managed arena epoch"));
    }
    if votes.iter().any(|(_, e)| {
        e.number.abs_diff(chosen.number) > 1 || e.number == chosen.number && e != &chosen
    }) {
        return Err(bad("inconsistent managed arena epoch history"));
    }
    Ok((chosen, votes))
}
pub(super) fn reconcile(
    backend: &dyn StorageBackend,
    headers: &[RawSuperblock],
    chosen: &Epoch,
    votes: &[(String, Epoch)],
) -> Result<()> {
    for (disk, epoch) in votes {
        if epoch == chosen {
            continue;
        }
        let sb = headers
            .iter()
            .find(|sb| &sb.disk_id == disk)
            .ok_or_else(|| bad("unknown epoch voter"))?;
        // Restore the majority choice while keeping that majority intact.
        if chosen.number > 0 {
            write_slot(
                backend,
                sb,
                (chosen.number % 2) as usize,
                &encode(chosen, headers)?,
            )?;
        }
        if epoch.number > chosen.number {
            if epoch.number % 2 == chosen.number % 2 && chosen.number != 0 {
                return Err(bad("invalid distant minority epoch"));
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
    headers: &[RawSuperblock],
    epoch: &Epoch,
) -> Result<()> {
    let bytes = encode(epoch, headers)?;
    for sb in headers {
        write_slot(backend, sb, (epoch.number % 2) as usize, &bytes)?;
    }
    certify(
        backend,
        headers,
        epoch,
        &headers.iter().map(|s| s.disk_id.clone()).collect(),
    )
}
impl ManagedPool {
    /// Offline, same-member metadata growth or compaction. Consumes the
    /// source handle, so errors after the first vote require reopen.
    pub fn grow_metadata(mut self, bytes: u64) -> Result<Self> {
        let next = self.plan_growth(bytes)?;
        let staged = self
            .fs
            .stage_arena_switch(next.active.clone(), &next.regions)?;
        publish(&*staged.metadata_backend(), &self.headers, &next)?;
        self.fs = staged;
        self.epoch = next;
        Ok(self)
    }
    fn plan_growth(&self, bytes: u64) -> Result<Epoch> {
        if self.available.len() != self.headers.len() || bytes == 0 || !bytes.is_multiple_of(4096) {
            return Err(bad("growth requires all members and page-aligned capacity"));
        }
        let mut next = self.epoch.clone();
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
