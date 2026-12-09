//! Pool-wide erasure-coded metadata blocks.
//!
//! The logical metadata arena remains a single byte-addressable device. Every
//! fixed-size logical block is encoded with the same Reed-Solomon codec and
//! the same `k+m` geometry as data, then stored as one shard per member in the
//! physical metadata region. Two shard banks per logical block make block
//! replacement crash-safe: a torn write cannot destroy the previous generation
//! that an older retained metadata root may still reference.
use super::ec_worker;
use super::epochs::Epoch;
use super::*;
use crate::backend::{BackendCapabilities, DeviceId, StorageBackend};
use crate::data::erasure::RsCodec;
use crate::storage::raw::paged_metadata::{Arena, EC_METADATA_ARENA_ID};
use crate::types::DiskStatus;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const MAGIC: &[u8; 8] = b"ARGECM01";
const HEADER_BYTES: u64 = 128;
const ALIGN: u64 = 512;
const CACHE_BYTES: usize = 64 * 1024 * 1024;
const DIRTY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Header {
    block: u64,
    generation: u64,
    shard: usize,
    k: usize,
    m: usize,
    block_size: u32,
    shard_payload: u32,
    block_digest: [u8; 32],
    shard_digest: [u8; 32],
}

#[derive(Clone)]
struct Member {
    disk_id: String,
    index: usize,
    spans: Vec<(u64, u64)>,
    total: u64,
}

/// Immutable geometry and pool identity needed to validate one header. It is
/// copied into worker jobs so they never borrow the backend.
#[derive(Clone, Copy)]
struct HeaderFormat {
    pool: [u8; 16],
    k: usize,
    m: usize,
    block_size: u64,
    shard_payload: usize,
    shard_stride: u64,
}

struct Cached {
    bytes: Vec<u8>,
    generation: u64,
}

struct Dirty {
    bytes: Vec<u8>,
    generation: u64,
}

#[derive(Default)]
struct State {
    dirty: BTreeMap<u64, Dirty>,
    dirty_bytes: usize,
    cached: BTreeMap<u64, Cached>,
    cached_bytes: usize,
    order: VecDeque<u64>,
    /// Last generation this mount successfully read or wrote per block. The
    /// hint lets a repeat read touch only the current bank instead of both.
    hints: BTreeMap<u64, u64>,
}

/// Result of the cheap header probe that precedes the full two-bank scan.
enum Probe {
    /// The probe and every remaining member agreed on one generation.
    Found(Vec<(usize, Header)>),
    /// Every probed bank was empty, which is what an unwritten block looks
    /// like. The caller still verifies a non-zero block before zero-filling.
    Empty,
    /// The probe was ambiguous, torn or incomplete; scan every member.
    Uncertain,
}

pub(super) struct EcMetadataBackend {
    inner: Arc<dyn StorageBackend>,
    members: Vec<Member>,
    available: BTreeSet<String>,
    k: usize,
    m: usize,
    block_size: u64,
    shard_payload: usize,
    shard_stride: u64,
    logical_len: u64,
    pool: [u8; 16],
    state: Mutex<State>,
}

fn align_up(value: u64, align: u64) -> u64 {
    value.div_ceil(align) * align
}

fn part<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N].try_into().unwrap()
}

fn header_bytes(header: &Header, pool: &[u8; 16], shard_digest: [u8; 32]) -> Vec<u8> {
    let mut out = vec![0u8; HEADER_BYTES as usize];
    out[..8].copy_from_slice(MAGIC);
    out[8..16].copy_from_slice(&header.block.to_le_bytes());
    out[16..24].copy_from_slice(&header.generation.to_le_bytes());
    out[24..26].copy_from_slice(&(header.shard as u16).to_le_bytes());
    out[26..28].copy_from_slice(&(header.k as u16).to_le_bytes());
    out[28..30].copy_from_slice(&(header.m as u16).to_le_bytes());
    out[30..34].copy_from_slice(&header.block_size.to_le_bytes());
    out[34..38].copy_from_slice(&header.shard_payload.to_le_bytes());
    out[38..70].copy_from_slice(&header.block_digest);
    out[70..102].copy_from_slice(&shard_digest);
    out[102..118].copy_from_slice(pool);
    out
}

#[allow(clippy::too_many_arguments)] // fixed on-disk header fields, not a public API
fn parse_header(
    bytes: &[u8],
    pool: &[u8; 16],
    block: u64,
    shard: usize,
    k: usize,
    m: usize,
    block_size: u64,
    shard_payload: usize,
) -> Option<(Header, [u8; 32])> {
    if bytes.len() < HEADER_BYTES as usize
        || &bytes[..8] != MAGIC
        || bytes[102..118] != pool[..]
        || u64::from_le_bytes(part::<8>(bytes, 8)) != block
        || usize::from(u16::from_le_bytes(part::<2>(bytes, 24))) != shard
        || usize::from(u16::from_le_bytes(part::<2>(bytes, 26))) != k
        || usize::from(u16::from_le_bytes(part::<2>(bytes, 28))) != m
        || u64::from(u32::from_le_bytes(part::<4>(bytes, 30))) != block_size
        || usize::try_from(u32::from_le_bytes(part::<4>(bytes, 34))).ok()? != shard_payload
        || bytes[118..HEADER_BYTES as usize].iter().any(|b| *b != 0)
    {
        return None;
    }
    let header = Header {
        block,
        generation: u64::from_le_bytes(part::<8>(bytes, 16)),
        shard,
        k,
        m,
        block_size: u32::try_from(block_size).ok()?,
        shard_payload: u32::try_from(shard_payload).ok()?,
        block_digest: part::<32>(bytes, 38),
        shard_digest: part::<32>(bytes, 70),
    };
    Some((header, part::<32>(bytes, 70)))
}

fn slot_offset(member: &Member, block: u64, generation: u64, shard_stride: u64) -> Result<u64> {
    let bank = generation % 2;
    let slot = block
        .checked_mul(2)
        .and_then(|n| n.checked_add(bank))
        .ok_or_else(|| bad("EC metadata slot index overflow"))?;
    let offset = slot
        .checked_mul(shard_stride)
        .ok_or_else(|| bad("EC metadata slot offset overflow"))?;
    if offset + shard_stride > member.total {
        return Err(bad("EC metadata slot outside member region"));
    }
    Ok(offset)
}

fn read_member(
    backend: &dyn StorageBackend,
    member: &Member,
    offset: u64,
    buf: &mut [u8],
) -> Result<()> {
    let end = offset
        .checked_add(buf.len() as u64)
        .ok_or_else(|| bad("EC metadata read overflow"))?;
    if end > member.total {
        return Err(bad("EC metadata shard read outside member region"));
    }
    let mut remaining = offset;
    let mut done = 0usize;
    for &(start, span_end) in &member.spans {
        let length = span_end - start;
        if remaining >= length {
            remaining -= length;
            continue;
        }
        let within = remaining;
        let take = ((length - within) as usize).min(buf.len() - done);
        backend.read_at(&member.disk_id, start + within, &mut buf[done..done + take])?;
        done += take;
        remaining = 0;
        if done == buf.len() {
            return Ok(());
        }
    }
    Err(bad("short EC metadata shard read"))
}

fn write_to(backend: &dyn StorageBackend, member: &Member, offset: u64, buf: &[u8]) -> Result<()> {
    let end = offset
        .checked_add(buf.len() as u64)
        .ok_or_else(|| bad("EC metadata write overflow"))?;
    if end > member.total {
        return Err(bad("EC metadata shard write outside member region"));
    }
    let mut remaining = offset;
    let mut done = 0usize;
    for &(start, span_end) in &member.spans {
        let length = span_end - start;
        if remaining >= length {
            remaining -= length;
            continue;
        }
        let within = remaining;
        let take = ((length - within) as usize).min(buf.len() - done);
        backend.write_at(&member.disk_id, start + within, &buf[done..done + take])?;
        done += take;
        remaining = 0;
        if done == buf.len() {
            return Ok(());
        }
    }
    Err(bad("short EC metadata shard write"))
}

/// Map one logical shard range through the member's physical spans so a
/// batched write can address the same bytes as `write_to`.
fn physical_ranges<'a>(
    member: &Member,
    offset: u64,
    buf: &'a [u8],
) -> Result<Vec<(u64, &'a [u8])>> {
    let end = offset
        .checked_add(buf.len() as u64)
        .ok_or_else(|| bad("EC metadata write overflow"))?;
    if end > member.total {
        return Err(bad("EC metadata shard write outside member region"));
    }
    let mut remaining = offset;
    let mut done = 0usize;
    let mut ranges = Vec::new();
    for &(start, span_end) in &member.spans {
        let length = span_end - start;
        if remaining >= length {
            remaining -= length;
            continue;
        }
        let within = remaining;
        let take = ((length - within) as usize).min(buf.len() - done);
        ranges.push((start + within, &buf[done..done + take]));
        done += take;
        remaining = 0;
        if done == buf.len() {
            return Ok(ranges);
        }
    }
    Err(bad("short EC metadata shard write"))
}

impl HeaderFormat {
    fn read_header(
        &self,
        backend: &dyn StorageBackend,
        member: &Member,
        block: u64,
        bank: u64,
    ) -> Result<Option<(Header, [u8; 32])>> {
        let offset = slot_offset(member, block, bank, self.shard_stride)?;
        let mut bytes = vec![0u8; HEADER_BYTES as usize];
        read_member(backend, member, offset, &mut bytes)?;
        if bytes.iter().all(|b| *b == 0) {
            return Ok(None);
        }
        Ok(parse_header(
            &bytes,
            &self.pool,
            block,
            member.index,
            self.k,
            self.m,
            self.block_size,
            self.shard_payload,
        ))
    }

    fn read_payload(
        &self,
        backend: &dyn StorageBackend,
        member: &Member,
        block: u64,
        generation: u64,
    ) -> Result<Vec<u8>> {
        let offset = slot_offset(member, block, generation, self.shard_stride)? + HEADER_BYTES;
        let mut payload = vec![0u8; self.shard_payload];
        read_member(backend, member, offset, &mut payload)?;
        Ok(payload)
    }
}

impl EcMetadataBackend {
    pub(super) fn open(
        inner: Arc<dyn StorageBackend>,
        epoch: &Epoch,
        available: &BTreeSet<String>,
    ) -> Result<Self> {
        let first = epoch
            .members
            .first()
            .ok_or_else(|| bad("empty metadata membership"))?;
        let block_size = first.chunk_size;
        if !block_size.is_multiple_of(4096) {
            return Err(bad("EC metadata requires a 4 KiB-aligned block size"));
        }
        let k = epoch.k as usize;
        let m = epoch.m as usize;
        if k == 0 || k.checked_add(m) != Some(epoch.members.len()) {
            return Err(bad("EC metadata geometry disagrees with membership"));
        }
        let shard_payload = block_size.div_ceil(k as u64) as usize;
        let shard_stride = align_up(HEADER_BYTES + shard_payload as u64, ALIGN);
        let mut members = Vec::with_capacity(epoch.members.len());
        let mut minimum = u64::MAX;
        for (index, sb) in epoch.members.iter().enumerate() {
            let layout = epoch
                .segments
                .iter()
                .find(|layout| layout.disk_id == sb.disk_id)
                .ok_or_else(|| bad("missing EC metadata segment layout"))?;
            let mut spans = layout
                .segments
                .iter()
                .chain(std::iter::once(&layout.map))
                .filter(|region| region.length != 0)
                .map(|region| (region.offset, region.offset + region.length))
                .collect::<Vec<_>>();
            spans.sort_unstable();
            let total = spans.iter().try_fold(0u64, |total, (start, end)| {
                total
                    .checked_add(end - start)
                    .ok_or_else(|| bad("EC metadata shard capacity overflow"))
            })?;
            minimum = minimum.min(total);
            members.push(Member {
                disk_id: sb.disk_id.clone(),
                index,
                spans,
                total,
            });
        }
        let slots = minimum / (2 * shard_stride);
        let logical_len = slots
            .checked_mul(block_size)
            .filter(|len| *len >= 8 * 4096)
            .ok_or_else(|| bad("EC metadata shard region is too small"))?;
        Ok(Self {
            inner,
            members,
            available: available.clone(),
            k,
            m,
            block_size,
            shard_payload,
            shard_stride,
            logical_len,
            pool: *first.pool_uuid.as_bytes(),
            state: Mutex::new(State::default()),
        })
    }

    pub(super) fn arena(&self) -> Arena {
        Arena {
            disk_id: EC_METADATA_ARENA_ID.into(),
            offset: 0,
            length: self.logical_len,
        }
    }

    /// Per-member shard bytes needed to back `logical` bytes of the logical
    /// arena with two banks. Used to size an EC staging bank before the target
    /// geometry exists.
    pub(super) fn span_bytes_for_logical(k: usize, block_size: u64, logical: u64) -> u64 {
        let shard_payload = block_size.div_ceil(k.max(1) as u64);
        let stride = align_up(HEADER_BYTES + shard_payload, ALIGN);
        logical.div_ceil(block_size).saturating_mul(2 * stride)
    }

    /// Logical arena length implied by an epoch's shard layout. This mirrors
    /// `open` without needing a backend so topology planning can size a
    /// staging bank before the target geometry exists.
    pub(super) fn logical_len_for(epoch: &Epoch, k: usize, block_size: u64) -> Result<u64> {
        let shard_payload = block_size.div_ceil(k.max(1) as u64) as usize;
        let stride = align_up(HEADER_BYTES + shard_payload as u64, ALIGN);
        let mut minimum = u64::MAX;
        for sb in &epoch.members {
            let layout = epoch
                .segments
                .iter()
                .find(|layout| layout.disk_id == sb.disk_id)
                .ok_or_else(|| bad("missing EC metadata segment layout"))?;
            let total = layout
                .segments
                .iter()
                .chain(std::iter::once(&layout.map))
                .filter(|region| region.length != 0)
                .try_fold(0u64, |total, region| {
                    total
                        .checked_add(region.length)
                        .ok_or_else(|| bad("EC metadata shard capacity overflow"))
                })?;
            minimum = minimum.min(total);
        }
        Ok(minimum / (2 * stride) * block_size)
    }

    /// Zero every shard header in a freshly staged arena. The staging bank may
    /// be carved from data that once held an older EC bank, so stale but valid
    /// headers must not make an unwritten block look partially initialized.
    pub(super) fn clear_headers(&self) -> Result<()> {
        const BATCH_BLOCKS: u64 = 256;
        let blocks = self.logical_len / self.block_size;
        let mut start = 0u64;
        while start < blocks {
            let end = (start + BATCH_BLOCKS).min(blocks);
            let mut per_member: Vec<Vec<(u64, Vec<u8>)>> =
                (0..self.members.len()).map(|_| Vec::new()).collect();
            for block in start..end {
                for bank in 0..2u64 {
                    for member in &self.members {
                        if !self.available.contains(&member.disk_id) {
                            continue;
                        }
                        let offset = slot_offset(member, block, bank, self.shard_stride)?;
                        per_member[member.index].push((offset, vec![0; HEADER_BYTES as usize]));
                    }
                }
            }
            self.write_member_batches(per_member)?;
            start = end;
        }
        self.flush_members()
    }

    /// Copy every logical block of a same-length source arena into a fresh
    /// target arena. Blocks are read and written whole and both target banks
    /// are filled with the same content, turning the strided shard slots into
    /// one contiguous write run per member. The caller must have cleared the
    /// target headers first; unwritten blocks then stay empty.
    pub(super) fn copy_blocks_to(&self, target: &EcMetadataBackend) -> Result<()> {
        if self.block_size != target.block_size || self.logical_len != target.logical_len {
            return Err(bad(
                "EC metadata block copy requires identical logical arena geometry",
            ));
        }
        const BATCH_BLOCKS: u64 = 64;
        let blocks = self.logical_len / self.block_size;
        let mut start = 0u64;
        while start < blocks {
            let end = (start + BATCH_BLOCKS).min(blocks);
            let mut per_member: Vec<Vec<(u64, Vec<u8>)>> =
                (0..target.members.len()).map(|_| Vec::new()).collect();
            for block in start..end {
                let Some((bytes, _generation)) = self.read_block_disk(block, None)? else {
                    continue;
                };
                // Fill both banks with the same content. The bank slots for
                // one logical block are adjacent, so a run of blocks becomes
                // one large contiguous write per member instead of one tiny
                // strided shard write per bank. Generation 2 is the newer
                // bank; generation 1 is the crash-safe previous copy.
                let newer = target.encode_block(&bytes, block, 2)?;
                let older = target.encode_block(&bytes, block, 1)?;
                for (index, (newer, older)) in newer.into_iter().zip(older).enumerate() {
                    let member = &target.members[index];
                    if !target.available.contains(&member.disk_id) {
                        continue;
                    }
                    let newer_offset = slot_offset(member, block, 2, target.shard_stride)?;
                    let older_offset = slot_offset(member, block, 1, target.shard_stride)?;
                    per_member[index].push((newer_offset, newer));
                    per_member[index].push((older_offset, older));
                }
            }
            target.write_member_batches(per_member)?;
            start = end;
        }
        target.flush_members()
    }

    fn is_meta(&self, id: &str) -> bool {
        id == EC_METADATA_ARENA_ID
    }

    fn header_format(&self) -> HeaderFormat {
        HeaderFormat {
            pool: self.pool,
            k: self.k,
            m: self.m,
            block_size: self.block_size,
            shard_payload: self.shard_payload,
            shard_stride: self.shard_stride,
        }
    }

    /// Reconstruct the current shard generation for one missing member.
    /// Both banks are scanned because a crash may leave the newest bank
    /// incomplete; `read_block_disk` selects the newest reconstructible
    /// generation. Only that generation is written to the replacement.
    pub(super) fn rebuild_missing_member(
        &self,
        target: &str,
        destination: &dyn StorageBackend,
    ) -> Result<u64> {
        let member = self
            .members
            .iter()
            .find(|member| member.disk_id == target)
            .ok_or_else(|| bad("EC replacement target is not a configured member"))?;
        if self.available.contains(target) {
            return Err(bad("EC replacement target is still available"));
        }
        let mut written = 0u64;
        let blocks = self.logical_len / self.block_size;
        for block in 0..blocks {
            let Some((bytes, generation)) = self.read_block_disk(block, None)? else {
                continue;
            };
            let shards = self.encode_block(&bytes, block, generation)?;
            let shard = shards
                .get(member.index)
                .ok_or_else(|| bad("EC replacement shard index is missing"))?;
            let offset = slot_offset(member, block, generation, self.shard_stride)?;
            write_to(destination, member, offset, shard)?;
            written = written
                .checked_add(1)
                .ok_or_else(|| bad("EC replacement block count overflow"))?;
            if written.is_multiple_of(64) {
                destination.flush_device(&member.disk_id)?;
            }
        }
        destination.flush_device(&member.disk_id)?;
        Ok(written)
    }

    fn encode_block(&self, bytes: &[u8], block: u64, generation: u64) -> Result<Vec<Vec<u8>>> {
        if bytes.len() as u64 != self.block_size {
            return Err(bad("EC metadata block has the wrong size"));
        }
        let mut padded = vec![0u8; self.k * self.shard_payload];
        padded[..bytes.len()].copy_from_slice(bytes);
        let data = padded
            .chunks_exact(self.shard_payload)
            .map(|chunk| chunk.to_vec())
            .collect::<Vec<_>>();
        let shards = RsCodec::new(self.k, self.m)?.encode(&data)?;
        let block_digest = crate::util::digest(bytes);
        let mut encoded = Vec::with_capacity(shards.len());
        for (index, payload) in shards.iter().enumerate() {
            let digest = crate::util::digest(payload);
            let header = Header {
                block,
                generation,
                shard: index,
                k: self.k,
                m: self.m,
                block_size: self.block_size as u32,
                shard_payload: self.shard_payload as u32,
                block_digest,
                shard_digest: digest,
            };
            let mut shard = vec![0u8; self.shard_stride as usize];
            let header = header_bytes(&header, &self.pool, digest);
            shard[..header.len()].copy_from_slice(&header);
            shard[header.len()..header.len() + payload.len()].copy_from_slice(payload);
            encoded.push(shard);
        }
        Ok(encoded)
    }

    fn decode_candidate(
        &self,
        block: u64,
        generation: u64,
        block_digest: [u8; 32],
        candidates: &[(usize, Header)],
    ) -> Result<Option<(Vec<u8>, u64)>> {
        let mut shards = vec![None; self.k + self.m];
        let mut verified = 0usize;
        let mut cursor = 0usize;
        // Read only the k shards the codec needs, in parallel. If a shard is
        // stale or unreadable, try the next candidate instead of reading every
        // member on every block.
        while verified < self.k && cursor < candidates.len() {
            let take = (self.k - verified).min(candidates.len() - cursor);
            let batch = &candidates[cursor..cursor + take];
            let format = self.header_format();
            let jobs = batch
                .iter()
                .filter(|&&(index, header)| index < self.k + self.m && header.shard == index)
                .map(|&(index, header)| {
                    let backend = self.inner.clone();
                    let member = self.members[index].clone();
                    let digest = header.shard_digest;
                    move || {
                        let payload = format
                            .read_payload(&*backend, &member, block, generation)
                            .ok();
                        match payload {
                            Some(payload) if crate::util::digest(&payload) == digest => {
                                (index, Some(payload))
                            }
                            _ => (index, None),
                        }
                    }
                })
                .collect::<Vec<_>>();
            for result in ec_worker::scatter(jobs) {
                // A panicking shard read is just an unreadable shard; the
                // candidate loop can try the next member.
                if let Ok((index, Some(payload))) = result {
                    if shards[index].is_none() {
                        shards[index] = Some(payload);
                        verified += 1;
                    }
                }
            }
            cursor += take;
        }
        if verified < self.k {
            return Ok(None);
        }
        let decoded = RsCodec::new(self.k, self.m)?.reconstruct(shards)?;
        let mut bytes = Vec::with_capacity(self.block_size as usize);
        for shard in decoded.iter().take(self.k) {
            bytes.extend_from_slice(shard);
        }
        bytes.truncate(self.block_size as usize);
        if crate::util::digest(&bytes) != block_digest {
            return Ok(None);
        }
        Ok(Some((bytes, generation)))
    }

    fn available_members(&self) -> Vec<&Member> {
        self.members
            .iter()
            .filter(|member| self.available.contains(&member.disk_id))
            .collect()
    }

    /// Read one bank's headers from a set of members in parallel. Every member
    /// gets one entry; `None` means the slot was empty or the header was torn.
    fn read_bank(
        &self,
        block: u64,
        bank: u64,
        members: &[&Member],
    ) -> Result<Vec<(usize, Option<Header>)>> {
        let format = self.header_format();
        let jobs = members
            .iter()
            .map(|member| {
                let backend = self.inner.clone();
                let member = (*member).clone();
                move || -> Result<(usize, Option<Header>)> {
                    let header = format.read_header(&*backend, &member, block, bank)?;
                    Ok((member.index, header.map(|(header, _)| header)))
                }
            })
            .collect::<Vec<_>>();
        ec_worker::first_error(
            ec_worker::scatter(jobs),
            "EC metadata header reader worker panicked",
        )
    }

    fn decode_headers(
        &self,
        block: u64,
        scanned: Vec<(usize, Header)>,
    ) -> Result<Option<(Vec<u8>, u64)>> {
        let mut groups = BTreeMap::<(u64, [u8; 32]), Vec<(usize, Header)>>::new();
        for (index, header) in scanned {
            groups
                .entry((header.generation, header.block_digest))
                .or_default()
                .push((index, header));
        }
        let mut candidates = groups.into_iter().collect::<Vec<_>>();
        candidates.sort_by_key(|((generation, _), _)| std::cmp::Reverse(*generation));
        for ((generation, digest), group) in candidates {
            if group.len() < self.k {
                continue;
            }
            if let Some(decoded) = self.decode_candidate(block, generation, digest, &group)? {
                return Ok(Some(decoded));
            }
        }
        Ok(None)
    }

    /// Read only the bank carrying a generation this mount already read or
    /// wrote. Every available member must still present that generation, so a
    /// member that missed a write or a torn header forces a full rescan.
    fn read_hint_bank(&self, block: u64, generation: u64) -> Result<Option<(Vec<u8>, u64)>> {
        let available = self.available_members();
        if available.len() < self.k {
            return Ok(None);
        }
        let headers = self.read_bank(block, generation % 2, &available)?;
        let scanned = headers
            .into_iter()
            .filter_map(|(index, header)| header.map(|header| (index, header)))
            .collect::<Vec<_>>();
        if scanned.len() != available.len()
            || scanned
                .iter()
                .any(|(_, header)| header.generation != generation)
        {
            return Ok(None);
        }
        self.decode_headers(block, scanned)
    }

    /// Probe both banks on a few members, then read only the chosen bank from
    /// the rest. A disagreement, missing header or torn header abandons the
    /// probe and asks the caller for the full two-bank scan.
    ///
    /// Probing `m + 1` members guarantees that at least one probe holds the
    /// newest reconstructible generation: the codec only needs `k` of the
    /// `k + m` members, so at most `m` can be behind it. The newest generation
    /// seen on any probe is therefore a safe candidate, but it is only trusted
    /// after every remaining member reports the same generation and digest.
    fn probe_block(&self, block: u64) -> Result<Probe> {
        let available = self.available_members();
        if available.is_empty() {
            return Ok(Probe::Empty);
        }
        let probes = &available[..(self.m + 1).min(available.len())];
        let mut probe_headers = Vec::new();
        for bank in 0..2u64 {
            for (index, header) in self.read_bank(block, bank, probes)? {
                if let Some(header) = header {
                    probe_headers.push((index, header));
                }
            }
        }
        if probe_headers.is_empty() {
            return Ok(Probe::Empty);
        }
        let Some(newest) = probe_headers
            .iter()
            .max_by_key(|(_, header)| header.generation)
            .map(|(_, header)| (header.generation, header.block_digest))
        else {
            return Ok(Probe::Empty);
        };
        let (generation, digest) = newest;
        let probe_indices = probes
            .iter()
            .map(|member| member.index)
            .collect::<BTreeSet<_>>();
        let remaining = available
            .iter()
            .filter(|member| !probe_indices.contains(&member.index))
            .copied()
            .collect::<Vec<_>>();
        let mut scanned = probe_headers
            .into_iter()
            .filter(|(_, header)| header.generation == generation && header.block_digest == digest)
            .collect::<Vec<_>>();
        if !remaining.is_empty() {
            let headers = self.read_bank(block, generation % 2, &remaining)?;
            let mut matched = 0usize;
            for (index, header) in headers {
                match header {
                    Some(header)
                        if header.generation == generation && header.block_digest == digest =>
                    {
                        matched += 1;
                        scanned.push((index, header));
                    }
                    _ => return Ok(Probe::Uncertain),
                }
            }
            if matched != remaining.len() {
                return Ok(Probe::Uncertain);
            }
        }
        Ok(Probe::Found(scanned))
    }

    fn read_block_disk(&self, block: u64, hint: Option<u64>) -> Result<Option<(Vec<u8>, u64)>> {
        if let Some(generation) = hint {
            if let Some(decoded) = self.read_hint_bank(block, generation)? {
                return Ok(Some(decoded));
            }
        }
        match self.probe_block(block)? {
            Probe::Found(scanned) => {
                if let Some(decoded) = self.decode_headers(block, scanned)? {
                    return Ok(Some(decoded));
                }
            }
            Probe::Empty => return Ok(None),
            Probe::Uncertain => {}
        }
        // Full two-bank scan across every available member. This is the safe
        // path after a disagreement, a torn header or a stale hint.
        let available = self.available_members();
        let mut scanned = Vec::new();
        let format = self.header_format();
        let jobs = available
            .iter()
            .map(|member| {
                let backend = self.inner.clone();
                let member = (*member).clone();
                move || -> Result<Vec<(usize, Header)>> {
                    let mut found = Vec::new();
                    for bank in 0..2u64 {
                        if let Some((header, _digest)) =
                            format.read_header(&*backend, &member, block, bank)?
                        {
                            found.push((member.index, header));
                        }
                    }
                    Ok(found)
                }
            })
            .collect::<Vec<_>>();
        for headers in ec_worker::first_error(
            ec_worker::scatter(jobs),
            "EC metadata header reader worker panicked",
        )? {
            scanned.extend(headers);
        }
        self.decode_headers(block, scanned)
    }

    fn cache_insert(state: &mut State, block: u64, bytes: Vec<u8>, generation: u64) {
        if let Some(old) = state.cached.remove(&block) {
            state.cached_bytes = state.cached_bytes.saturating_sub(old.bytes.len());
        }
        state.cached_bytes += bytes.len();
        state.cached.insert(block, Cached { bytes, generation });
        state.order.push_back(block);
        while state.cached_bytes > CACHE_BYTES {
            let Some(old) = state.order.pop_front() else {
                state.cached.clear();
                state.cached_bytes = 0;
                break;
            };
            if let Some(entry) = state.cached.remove(&old) {
                state.cached_bytes = state.cached_bytes.saturating_sub(entry.bytes.len());
            }
        }
    }

    fn block_for_read(&self, state: &mut State, block: u64) -> Result<Vec<u8>> {
        if let Some(dirty) = state.dirty.get(&block) {
            return Ok(dirty.bytes.clone());
        }
        if let Some(cached) = state.cached.get(&block) {
            return Ok(cached.bytes.clone());
        }
        let hint = state.hints.get(&block).copied();
        match self.read_block_disk(block, hint)? {
            Some((bytes, generation)) => {
                state.hints.insert(block, generation);
                Self::cache_insert(state, block, bytes.clone(), generation);
                Ok(bytes)
            }
            None => {
                state.hints.remove(&block);
                // A never-written block reads as zeros. The metadata layer
                // checks its own page/root digests, so a torn or partially
                // initialized non-zero block must not be silently zeroed.
                if self.block_has_any_header(block)? {
                    return Err(ArgosError::CorruptedMetadata(format!(
                        "EC metadata block {block} has no reconstructible generation"
                    )));
                }
                Ok(vec![0; self.block_size as usize])
            }
        }
    }

    fn block_has_any_header(&self, block: u64) -> Result<bool> {
        let mut header = vec![0u8; HEADER_BYTES as usize];
        for member in &self.members {
            if !self.available.contains(&member.disk_id) {
                continue;
            }
            for bank in 0..2u64 {
                let offset = slot_offset(member, block, bank, self.shard_stride)?;
                read_member(&*self.inner, member, offset, &mut header)?;
                // Ignore unrelated stale bytes on a reused device. A header
                // that carries this pool's magic and UUID is evidence of a
                // partially written EC metadata block even if the rest of the
                // header is torn.
                if &header[..8] == MAGIC && header[102..118] == self.pool[..] {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn current_generation(&self, state: &mut State, block: u64) -> Result<u64> {
        if let Some(dirty) = state.dirty.get(&block) {
            return Ok(dirty.generation);
        }
        if let Some(cached) = state.cached.get(&block) {
            return Ok(cached.generation);
        }
        // A partially written newer bank is not a valid current generation.
        // Advance from the newest generation that still has at least k
        // verifiable shards, not merely the highest header number present.
        let hint = state.hints.get(&block).copied();
        let found = self.read_block_disk(block, hint)?;
        Ok(match found {
            Some((_, generation)) => {
                state.hints.insert(block, generation);
                generation
            }
            None => 0,
        })
    }

    fn flush_dirty(&self, state: &mut State) -> Result<()> {
        if state.dirty.is_empty() {
            return Ok(());
        }
        if self.available.len() != self.members.len() && self.available.len() <= self.k {
            return Err(ArgosError::Invalid(format!(
                "degraded EC metadata writes require more than {} available members (one spare), have {}",
                self.k,
                self.available.len()
            )));
        }
        let blocks = state
            .dirty
            .iter()
            .map(|(&block, dirty)| (block, dirty.bytes.clone(), dirty.generation))
            .collect::<Vec<_>>();
        // Encode each dirty block once and group the shards by member. One
        // batched write per member is much cheaper over USB than one small
        // write per block per member, and the member writes can run in
        // parallel because the shard offsets are independent.
        let mut per_member: Vec<Vec<(u64, Vec<u8>)>> =
            (0..self.members.len()).map(|_| Vec::new()).collect();
        for (block, bytes, generation) in &blocks {
            let shards = self.encode_block(bytes, *block, *generation)?;
            for (index, shard) in shards.into_iter().enumerate() {
                let member = &self.members[index];
                let offset = slot_offset(member, *block, *generation, self.shard_stride)?;
                per_member[index].push((offset, shard));
            }
        }
        self.write_member_batches(per_member)?;
        self.flush_members()?;
        for (block, bytes, generation) in blocks {
            state.dirty.remove(&block);
            state.hints.insert(block, generation);
            Self::cache_insert(state, block, bytes, generation);
        }
        state.dirty_bytes = 0;
        Ok(())
    }

    /// Write every member's shard batch concurrently. `write_batch` keeps the
    /// per-member ranges ordered and lets the backend use its batched I/O path
    /// instead of one small `write_at` per block.
    fn write_member_batches(&self, per_member: Vec<Vec<(u64, Vec<u8>)>>) -> Result<()> {
        let jobs = self
            .members
            .iter()
            .zip(per_member)
            .filter(|(member, writes)| {
                !writes.is_empty() && self.available.contains(&member.disk_id)
            })
            .map(|(member, writes)| {
                let backend = self.inner.clone();
                let member = member.clone();
                move || -> Result<()> {
                    let mut ranges = Vec::new();
                    for (offset, data) in &writes {
                        ranges.extend(physical_ranges(&member, *offset, data)?);
                    }
                    backend.write_batch(&member.disk_id, &ranges)
                }
            })
            .collect::<Vec<_>>();
        ec_worker::first_error(
            ec_worker::scatter(jobs),
            "EC metadata writer worker panicked",
        )
        .map(|_| ())
    }

    /// Flush the physical member devices concurrently. The EC backend wraps
    /// exactly these members, so this is the `flush_all` equivalent without
    /// the serial per-device `sync_all` loop.
    fn flush_members(&self) -> Result<()> {
        let jobs = self
            .members
            .iter()
            .filter(|member| self.available.contains(&member.disk_id))
            .map(|member| {
                let backend = self.inner.clone();
                let disk_id = member.disk_id.clone();
                move || backend.flush_device(&disk_id)
            })
            .collect::<Vec<_>>();
        ec_worker::first_error(
            ec_worker::scatter(jobs),
            "EC metadata flush worker panicked",
        )
        .map(|_| ())
    }

    fn write_file(&self, offset: u64, data: &[u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|end| *end <= self.logical_len)
            .ok_or_else(|| bad("EC metadata write outside logical arena"))?;
        let mut state = self.state.lock();
        let mut cursor = offset;
        let mut done = 0usize;
        while cursor < end {
            let block = cursor / self.block_size;
            let within = (cursor % self.block_size) as usize;
            let take = (data.len() - done).min(self.block_size as usize - within);
            let mut bytes = self.block_for_read(&mut state, block)?;
            bytes[within..within + take].copy_from_slice(&data[done..done + take]);
            let (generation, charged) = match state.dirty.get(&block) {
                Some(dirty) => (dirty.generation, false),
                None => (self.current_generation(&mut state, block)? + 1, true),
            };
            if charged {
                state.dirty_bytes += bytes.len();
            }
            state.dirty.insert(block, Dirty { bytes, generation });
            done += take;
            cursor += take as u64;
            if state.dirty_bytes >= DIRTY_BYTES {
                self.flush_dirty(&mut state)?;
            }
        }
        Ok(())
    }

    fn read_file(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|end| *end <= self.logical_len)
            .ok_or_else(|| bad("EC metadata read outside logical arena"))?;
        let mut state = self.state.lock();
        let mut cursor = offset;
        let mut done = 0usize;
        while cursor < end {
            let block = cursor / self.block_size;
            let within = (cursor % self.block_size) as usize;
            let take = (buf.len() - done).min(self.block_size as usize - within);
            let bytes = self.block_for_read(&mut state, block)?;
            buf[done..done + take].copy_from_slice(&bytes[within..within + take]);
            done += take;
            cursor += take as u64;
        }
        Ok(())
    }
}

impl StorageBackend for EcMetadataBackend {
    fn backend_kind(&self) -> BackendKind {
        self.inner.backend_kind()
    }

    fn list_devices(&self) -> Result<Vec<crate::backend::BackendDeviceInfo>> {
        self.inner.list_devices()
    }

    fn read_at(&self, device_id: &DeviceId, offset: u64, buf: &mut [u8]) -> Result<()> {
        if self.is_meta(device_id) {
            self.read_file(offset, buf)
        } else {
            self.inner.read_at(device_id, offset, buf)
        }
    }

    fn write_at(&self, device_id: &DeviceId, offset: u64, data: &[u8]) -> Result<()> {
        if self.is_meta(device_id) {
            self.write_file(offset, data)
        } else {
            self.inner.write_at(device_id, offset, data)
        }
    }

    fn flush_device(&self, device_id: &DeviceId) -> Result<()> {
        if self.is_meta(device_id) {
            let mut state = self.state.lock();
            self.flush_dirty(&mut state)
        } else {
            self.inner.flush_device(device_id)
        }
    }

    fn flush_all(&self) -> Result<()> {
        let mut state = self.state.lock();
        let had_dirty = !state.dirty.is_empty();
        self.flush_dirty(&mut state)?;
        if had_dirty {
            // flush_dirty already flushed the member devices.
            Ok(())
        } else {
            self.flush_members()
        }
    }

    fn drop_cache(&self, device_id: &DeviceId, offset: u64, length: u64) -> Result<()> {
        if self.is_meta(device_id) {
            Ok(())
        } else {
            self.inner.drop_cache(device_id, offset, length)
        }
    }

    fn capacity(&self, device_id: &DeviceId) -> Result<u64> {
        if self.is_meta(device_id) {
            Ok(self.logical_len)
        } else {
            self.inner.capacity(device_id)
        }
    }

    fn device_status(&self, device_id: &DeviceId) -> Result<DiskStatus> {
        if self.is_meta(device_id) {
            Ok(DiskStatus::Online)
        } else {
            self.inner.device_status(device_id)
        }
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.inner.capabilities()
    }

    fn metadata_page_limit(&self, device_id: &DeviceId, _allocator_offset: u64) -> Option<u64> {
        if self.is_meta(device_id) {
            Some(self.logical_len / 4096)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::raw::paged_metadata::objects::NamespaceKind;

    fn fixture_with(k: u32, m: u32) -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        fixture_with_capacity(k, m, 96 * 1024 * 1024)
    }

    fn fixture_with_capacity(
        k: u32,
        m: u32,
        capacity: u64,
    ) -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = (0..k + m)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(capacity)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let pool = ManagedPool::format_ec_with_block_size(
            BackendKind::LoopBlock,
            &paths,
            k,
            m,
            "ec-metadata",
            64 * 1024,
        )
        .unwrap();
        (dir, paths, pool)
    }

    fn fixture() -> (tempfile::TempDir, Vec<PathBuf>, ManagedPool) {
        fixture_with(2, 1)
    }

    /// Write several generations into the metadata tree, then reopen the EC
    /// backend directly so a test can inspect and perturb raw headers.
    fn reopen_ec(paths: &[PathBuf], epoch: &Epoch) -> (Arc<FileBlockBackend>, EcMetadataBackend) {
        let devices = paths
            .iter()
            .enumerate()
            .map(|(index, path)| (format!("disk-{index:04}"), path.clone()))
            .collect();
        let backend = Arc::new(FileBlockBackend::open_loop_exclusive(devices).unwrap());
        let all = (0..paths.len())
            .map(|index| format!("disk-{index:04}"))
            .collect::<BTreeSet<_>>();
        let ec = EcMetadataBackend::open(backend.clone(), epoch, &all).unwrap();
        (backend, ec)
    }

    fn pick_live_block(ec: &EcMetadataBackend, minimum_generation: u64) -> (u64, Vec<u8>, u64) {
        let blocks = ec.logical_len / ec.block_size;
        for block in 0..blocks {
            if let Some((bytes, generation)) = ec.read_block_disk(block, None).unwrap() {
                if generation >= minimum_generation {
                    return (block, bytes, generation);
                }
            }
        }
        panic!("no EC metadata block reached generation {minimum_generation}");
    }

    fn rewrite_generation(
        backend: &dyn StorageBackend,
        ec: &EcMetadataBackend,
        member: &Member,
        block: u64,
        actual: u64,
        claimed: u64,
    ) {
        let offset = slot_offset(member, block, actual, ec.shard_stride).unwrap();
        let mut header = vec![0u8; HEADER_BYTES as usize];
        read_member(backend, member, offset, &mut header).unwrap();
        header[16..24].copy_from_slice(&claimed.to_le_bytes());
        write_to(backend, member, offset, &header).unwrap();
        backend.flush_device(&member.disk_id).unwrap();
    }

    #[test]
    fn a_stale_member_header_does_not_hide_the_current_generation() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        for round in 0..4u8 {
            pool.fs
                .write_at("live", id, 0, &[b'a' + round; 64], &pool.layout)
                .unwrap();
            pool.fs.sync().unwrap();
        }
        let epoch = pool.epoch.clone();
        drop(pool);
        let (backend, ec) = reopen_ec(&paths, &epoch);
        let (block, bytes, generation) = pick_live_block(&ec, 2);
        let member = ec.members[0].clone();
        rewrite_generation(&*backend, &ec, &member, block, generation, generation - 2);

        // The generation hint still points at the current bank, but that
        // member now reports an older generation, so the read must rescan.
        let (hinted, hinted_generation) = ec
            .read_block_disk(block, Some(generation))
            .unwrap()
            .unwrap();
        assert_eq!(hinted, bytes);
        assert_eq!(hinted_generation, generation);
        let (cold, cold_generation) = ec.read_block_disk(block, None).unwrap().unwrap();
        assert_eq!(cold, bytes);
        assert_eq!(cold_generation, generation);
    }

    #[test]
    fn a_torn_member_header_does_not_hide_the_current_generation() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        for round in 0..4u8 {
            pool.fs
                .write_at("live", id, 0, &[b'a' + round; 64], &pool.layout)
                .unwrap();
            pool.fs.sync().unwrap();
        }
        let epoch = pool.epoch.clone();
        drop(pool);
        let (backend, ec) = reopen_ec(&paths, &epoch);
        let (block, bytes, generation) = pick_live_block(&ec, 2);
        let member = ec.members[0].clone();
        let offset = slot_offset(&member, block, generation, ec.shard_stride).unwrap();
        let mut header = vec![0u8; HEADER_BYTES as usize];
        read_member(&*backend, &member, offset, &mut header).unwrap();
        // The reserved padding must be zero; dirtying it keeps the magic so
        // block_has_any_header still sees a partially written block.
        header[118] = 1;
        write_to(&*backend, &member, offset, &header).unwrap();
        backend.flush_device(&member.disk_id).unwrap();
        assert!(ec.block_has_any_header(block).unwrap());

        let (hinted, hinted_generation) = ec
            .read_block_disk(block, Some(generation))
            .unwrap()
            .unwrap();
        assert_eq!(hinted, bytes);
        assert_eq!(hinted_generation, generation);
        let (cold, cold_generation) = ec.read_block_disk(block, None).unwrap().unwrap();
        assert_eq!(cold, bytes);
        assert_eq!(cold_generation, generation);
    }

    #[test]
    fn stale_probes_cannot_select_an_old_generation() {
        let (_dir, paths, mut pool) = fixture_with(3, 2);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        for round in 0..4u8 {
            pool.fs
                .write_at("live", id, 0, &[b'a' + round; 64], &pool.layout)
                .unwrap();
            pool.fs.sync().unwrap();
        }
        let epoch = pool.epoch.clone();
        drop(pool);
        let (backend, ec) = reopen_ec(&paths, &epoch);
        let (block, bytes, generation) = pick_live_block(&ec, 2);
        // Make two of the three probe members agree on an older generation.
        // The remaining members still hold the current one and must force the
        // full scan rather than return the stale probe result.
        for index in 1..=2 {
            let member = ec.members[index].clone();
            rewrite_generation(&*backend, &ec, &member, block, generation, generation - 2);
        }
        let (cold, cold_generation) = ec.read_block_disk(block, None).unwrap().unwrap();
        assert_eq!(cold, bytes);
        assert_eq!(cold_generation, generation);
    }

    #[test]
    fn ec_metadata_grows_the_arena_with_a_staged_reencode() {
        let (_dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives growth", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let epoch = pool.metadata_epoch();
        let before = pool.metadata_backed_bytes();
        let pool = pool.extend_metadata(2 * 1024 * 1024).unwrap();
        assert!(pool.metadata_epoch() > epoch);
        let after = pool.metadata_backed_bytes();
        assert!(after[0] > before[0], "{before:?} -> {after:?}");
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives growth"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives growth"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_reshapes_geometry_with_a_staged_reencode() {
        let (_dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"snapshot source", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives reshape", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let pool = pool.reconfigure(&[], &[], 1, 2, None).unwrap();
        assert_eq!(pool.layout.data_shards, 1);
        assert_eq!(pool.layout.parity_shards, 2);
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives reshape"
        );
        assert_eq!(
            pool.fs.read_at("saved", id, 0, 100).unwrap(),
            b"snapshot source"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives reshape"
        );
        assert_eq!(
            pool.fs.read_at("saved", id, 0, 100).unwrap(),
            b"snapshot source"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_adds_and_removes_a_member_with_a_staged_reencode() {
        let (dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives topology", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();

        let extra = dir.path().join("extra.img");
        std::fs::File::create(&extra)
            .unwrap()
            .set_len(512 * 1024 * 1024)
            .unwrap();
        let pool = pool.reconfigure(&[extra], &[], 2, 2, None).unwrap();
        assert_eq!(pool.available.len(), 4);
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives topology"
        );
        pool.fs.audit().unwrap();

        let pool = pool
            .reconfigure(&[], &["disk-0003".into()], 2, 1, None)
            .unwrap();
        assert_eq!(pool.available.len(), 3);
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives topology"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives topology"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_compacts_and_reclaims_staged_banks() {
        let (_dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives compaction", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let first = pool.metadata_epoch();
        let mut pool = pool.compact_metadata().unwrap();
        assert!(pool.metadata_epoch() > first);
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives compaction"
        );
        pool.fs.audit().unwrap();
        let second = pool.metadata_epoch();
        let released = pool.compact_metadata_mounted().unwrap();
        assert!(released > 0, "second compaction released nothing");
        assert!(
            pool.metadata_epoch() >= second + 2,
            "second compaction should publish a reclaim epoch"
        );
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives compaction"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives compaction"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_reclaims_the_previous_tail_bank_on_repeated_growth() {
        let (_dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives repeated growth", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let first = pool.metadata_epoch();
        let pool = pool.extend_metadata(4 * 1024 * 1024).unwrap();
        let after_first = pool.metadata_epoch();
        assert!(after_first > first);
        let pool = pool.extend_metadata(4 * 1024 * 1024).unwrap();
        assert!(
            pool.metadata_epoch() >= after_first + 2,
            "second growth should publish a reclaim epoch"
        );
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives repeated growth"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives repeated growth"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_accepts_an_explicit_arena_size() {
        let dir = tempfile::tempdir().unwrap();
        let capacity = 512 * 1024 * 1024;
        let paths = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.img"));
                std::fs::File::create(&path)
                    .unwrap()
                    .set_len(capacity)
                    .unwrap();
                path
            })
            .collect::<Vec<_>>();
        let too_large = ManagedPool::format_with_block_size_and_arena(
            BackendKind::LoopBlock,
            &paths,
            2,
            1,
            "ec-arena",
            64 * 1024,
            true,
            Some(capacity),
        );
        assert!(too_large.is_err());
        let mut pool = ManagedPool::format_with_block_size_and_arena(
            BackendKind::LoopBlock,
            &paths,
            2,
            1,
            "ec-arena",
            64 * 1024,
            true,
            Some(96 * 1024 * 1024),
        )
        .unwrap();
        assert!(
            pool.metadata_backed_bytes()[0] >= 80 * 1024 * 1024,
            "explicit arena was not honored: {:?}",
            pool.metadata_backed_bytes()
        );
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"explicit arena", &pool.layout)
            .unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"explicit arena"
        );
    }

    #[test]
    fn ec_metadata_reserves_configuration_payloads() {
        let (_dir, paths, mut pool) = fixture_with_capacity(2, 1, 512 * 1024 * 1024);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives reserve", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        let epoch = pool.metadata_epoch();
        let bytes = 2 * 1024 * 1024;
        let pool = pool.reserve_configuration(bytes).unwrap();
        assert!(pool.metadata_epoch() > epoch);
        for sb in &pool.epoch.members {
            for slot in 0..2 {
                assert!(
                    super::super::epochs::slot_capacity(&pool.epoch, &sb.disk_id, slot) >= bytes
                );
            }
        }
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives reserve"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives reserve"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_admits_larger_members_and_reopens() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives device growth", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        for path in &paths {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(192 * 1024 * 1024)
                .unwrap();
        }
        let epoch = pool.metadata_epoch();
        let added = pool.grow_members_mounted().unwrap();
        assert!(added > 0);
        assert!(pool.metadata_epoch() > epoch);
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives device growth"
        );
        pool.fs.audit().unwrap();
        drop(pool);

        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.read_at("live", id, 0, 100).unwrap(),
            b"survives device growth"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_reserves_a_large_initial_arena() {
        let (_dir, _paths, pool) = fixture();
        let backed = pool.metadata_backed_bytes();
        assert!(!backed.is_empty());
        // The 96 MiB fixture gets the legacy ~1.5 MiB metadata region without
        // the EC-specific capacity/12 reservation.
        assert!(
            backed[0] >= 32 * 1024 * 1024,
            "EC metadata arena is only {} bytes",
            backed[0]
        );
    }

    #[test]
    fn ec_metadata_pool_round_trips_and_reopens() {
        let (_dir, paths, mut pool) = fixture();
        assert!(pool.uses_ec_metadata());
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"ec metadata works", &pool.layout)
            .unwrap();
        pool.fs.fork_view("live", "saved", false).unwrap();
        pool.fs
            .write_at("live", id, 0, b"new contents!!!", &pool.layout)
            .unwrap();
        pool.fs.audit().unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert!(pool.uses_ec_metadata());
        assert_eq!(
            pool.fs.read_at("live", id, 0, 15).unwrap(),
            b"new contents!!!"
        );
        assert_eq!(
            pool.fs.read_at("saved", id, 0, 17).unwrap(),
            b"ec metadata works"
        );
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_reads_with_one_missing_member() {
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"survives", &pool.layout)
            .unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"survives");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_writes_with_one_missing_member_and_repairs_on_reopen() {
        let (_dir, paths, mut pool) = fixture_with(3, 2);
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"before", &pool.layout)
            .unwrap();
        pool.fs.sync().unwrap();
        drop(pool);

        // Four of five members still hold the latest metadata generation and
        // the pool still has one spare, so a metadata-only generation may
        // commit to that degraded quorum instead of being refused outright.
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        let second = pool
            .fs
            .create("live", 1, b"second", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs.sync().unwrap();
        assert_eq!(
            pool.fs.stat("live", second).unwrap().kind,
            NamespaceKind::File
        );
        drop(pool);

        // The returning member is stale for the blocks written while it was
        // absent. Reads must select the newest reconstructible generation and
        // a full sync must repair the stale member.
        let mut pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(
            pool.fs.stat("live", second).unwrap().kind,
            NamespaceKind::File
        );
        assert_eq!(pool.fs.read_at("live", id, 0, 100).unwrap(), b"before");
        pool.fs.sync().unwrap();
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_present_replacement_preserves_data() {
        let (dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"replacement", &pool.layout)
            .unwrap();
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let (pool, report) = pool
            .replace_present("disk-0000", replacement.clone())
            .unwrap();
        assert!(report.objects > 0);
        assert_eq!(pool.fs.read_at("live", id, 0, 11).unwrap(), b"replacement");
        pool.fs.audit().unwrap();
        drop(pool);
        let active = vec![replacement, paths[1].clone(), paths[2].clone()];
        let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 11).unwrap(), b"replacement");
        pool.fs.audit().unwrap();
    }
    #[test]
    fn ec_metadata_missing_replacement_rebuilds_shards() {
        let (dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"missing", &pool.layout)
            .unwrap();
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths[1..], true).unwrap();
        let replacement = dir.path().join("replacement.img");
        std::fs::File::create(&replacement)
            .unwrap()
            .set_len(96 * 1024 * 1024)
            .unwrap();
        let (pool, report) = pool
            .replace_missing("disk-0000", replacement.clone())
            .unwrap();
        assert!(report.objects > 0);
        assert_eq!(pool.fs.read_at("live", id, 0, 7).unwrap(), b"missing");
        pool.fs.audit().unwrap();
        drop(pool);
        let active = vec![replacement, paths[1].clone(), paths[2].clone()];
        let pool = ManagedPool::open(BackendKind::LoopBlock, &active, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 7).unwrap(), b"missing");
        pool.fs.audit().unwrap();
    }

    #[test]
    fn ec_metadata_reconstructs_damaged_shards_from_parity() {
        use std::io::{Seek, SeekFrom, Write};
        let (_dir, paths, mut pool) = fixture();
        let id = pool
            .fs
            .create("live", 1, b"file", NamespaceKind::File, 0o600, 0, 0)
            .unwrap();
        pool.fs
            .write_at("live", id, 0, b"parity", &pool.layout)
            .unwrap();
        let layout = pool.epoch.segments[0].clone();
        let mut spans = layout
            .segments
            .iter()
            .chain(std::iter::once(&layout.map))
            .map(|region| (region.offset, region.offset + region.length))
            .collect::<Vec<_>>();
        spans.sort_unstable();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&paths[0])
            .unwrap();
        let zeros = vec![0u8; 1024 * 1024];
        for (start, end) in spans {
            let mut cursor = start;
            while cursor < end {
                let len = (end - cursor).min(zeros.len() as u64) as usize;
                file.seek(SeekFrom::Start(cursor)).unwrap();
                file.write_all(&zeros[..len]).unwrap();
                cursor += len as u64;
            }
        }
        file.sync_all().unwrap();
        drop(file);
        drop(pool);
        let pool = ManagedPool::open(BackendKind::LoopBlock, &paths, false).unwrap();
        assert_eq!(pool.fs.read_at("live", id, 0, 6).unwrap(), b"parity");
        pool.fs.audit().unwrap();
    }
}
