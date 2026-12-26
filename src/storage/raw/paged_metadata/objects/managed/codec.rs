//! Native Reed-Solomon whole-object encoding. The layout descriptor travels
//! with the current placement, independent of the namespace or old encoding.
use super::keys::{encoding_epoch, ObjectCipher};
use super::*;
use crate::data::crypto;
use crate::data::erasure::RsCodec;
use crate::types::{Compression, Shard, StorageTier};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObjectLayout {
    pub data_shards: usize,
    pub parity_shards: usize,
    pub devices: Vec<String>,
    pub compression: Compression,
    pub compression_level: i32,
    pub tier: StorageTier,
}

fn layout_id(k: usize, m: usize) -> String {
    format!("managed-rs-v1:{k}:{m}")
}

fn devices_distinct(devices: &[String]) -> bool {
    for index in 1..devices.len() {
        if devices[..index]
            .iter()
            .any(|prior| prior == &devices[index])
        {
            return false;
        }
    }
    true
}

pub(super) fn geometry(encoding: &FileBlock) -> Result<(usize, usize)> {
    let Some(tail) = encoding.layout_id.strip_prefix("managed-rs-v1:") else {
        return Err(ArgosError::IncompatibleFormat(
            "unknown managed object encoding".into(),
        ));
    };
    let (k, m) = tail
        .split_once(':')
        .ok_or_else(|| corrupt("invalid managed RS layout"))?;
    let k: usize = k
        .parse()
        .map_err(|_| corrupt("invalid managed RS data count"))?;
    let m: usize = m
        .parse()
        .map_err(|_| corrupt("invalid managed RS parity count"))?;
    let count = k
        .checked_add(m)
        .filter(|n| *n <= MAX_SHARDS)
        .ok_or_else(|| corrupt("managed RS shard count overflow"))?;
    if k == 0
        || count != encoding.shards.len()
        || layout_id(k, m) != encoding.layout_id
        || encoding.raw_size == 0
        || encoding.raw_size > MAX_PAYLOAD
        || encoding.shard_size == 0
        || encoding
            .shard_size
            .checked_mul(count)
            .is_none_or(|n| n > MAX_PAYLOAD)
        || encoding.compressed_size == 0
        || encoding.compressed_size > encoding.shard_size * k
        || encoding
            .shards
            .iter()
            .enumerate()
            .any(|(i, s)| s.slot != i || s.size != encoding.shard_size)
    {
        return Err(corrupt("invalid managed RS geometry"));
    }
    encoding_epoch(encoding)?;
    if !encoding.encrypted
        && (!encoding.nonce_hex.is_empty() || encoding.stripe_id != "managed-rs-v1")
    {
        return Err(corrupt("invalid native plaintext encoding identity"));
    }
    if encoding.encrypted && encoding.compressed_size <= 16 {
        return Err(corrupt("truncated encrypted payload"));
    }
    Ok((k, m))
}

pub(super) fn encode(data: &[u8], layout: &ObjectLayout) -> Result<(FileBlock, Vec<Vec<u8>>)> {
    encode_with(data, layout, None, ContentDigest::Blake3)
}

/// Encode one plaintext block. Free-standing so the worker pool needs no
/// handle to the graph: a plaintext encoding does not depend on the object id,
/// which is why batched encoding is restricted to plaintext pools. The
/// placeholder id only feeds the record's field layout, never the bytes.
fn encode_plaintext(
    data: &[u8],
    layout: &ObjectLayout,
    algorithm: ContentDigest,
) -> Result<(FileBlock, Vec<Vec<u8>>)> {
    encode_with(data, layout, None, algorithm)
}
fn encode_with(
    data: &[u8],
    layout: &ObjectLayout,
    cipher: Option<&ObjectCipher<'_>>,
    algorithm: ContentDigest,
) -> Result<(FileBlock, Vec<Vec<u8>>)> {
    let k = layout.data_shards;
    let m = layout.parity_shards;
    let count = k
        .checked_add(m)
        .filter(|n| *n <= MAX_SHARDS)
        .ok_or_else(|| invalid("invalid managed RS shard count"))?;
    if data.is_empty()
        || data.len() > MAX_PAYLOAD
        || k == 0
        || layout.devices.len() != count
        || !devices_distinct(&layout.devices)
    {
        return Err(invalid(
            "managed RS requires distinct devices and bounded nonempty data",
        ));
    }
    let mut compressed =
        crate::data::compression::compress(data, layout.compression, layout.compression_level)?;
    let digest = algorithm.encode(data);
    let (stripe_id, nonce_hex, encrypted) = if let Some(cipher) = cipher {
        let (nonce, ciphertext) = crypto::encrypt_with_key(
            cipher.key,
            &compressed,
            &cipher.aad(data.len(), layout.compression, &digest),
        )?;
        compressed = ciphertext;
        (
            format!("managed-rs-enc-v1:{}", cipher.epoch),
            hex::encode(nonce),
            true,
        )
    } else {
        ("managed-rs-v1".into(), String::new(), false)
    };
    let shard_size = compressed.len().div_ceil(k);
    if shard_size
        .checked_mul(count)
        .is_none_or(|n| n > MAX_PAYLOAD)
    {
        return Err(invalid("encoded object exceeds payload budget"));
    }
    let compressed_size = compressed.len();
    let shards = if k == 1 && m == 0 {
        // Single-shard objects need neither padding nor a Reed-Solomon copy.
        vec![compressed]
    } else {
        compressed.resize(shard_size * k, 0);
        let data_shards = compressed
            .chunks_exact(shard_size)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        // `encode` would clone these shards again before parity generation.
        RsCodec::new(k, m)?.encode_owned(data_shards)?
    };
    // With a single uncompressed plaintext shard the raw and shard
    // digests cover exactly the same bytes. The allocator independently
    // verifies the shard hash before staging any ownership.
    let identity_payload =
        k == 1 && m == 0 && !encrypted && layout.compression == Compression::None;
    let encoding = FileBlock {
        layout_id: layout_id(k, m),
        stripe_id,
        raw_offset: 0,
        raw_size: data.len(),
        raw_sha256: digest.clone(),
        codec: layout.compression,
        encrypted,
        nonce_hex,
        compressed_size,
        shard_size,
        shards: shards
            .iter()
            .enumerate()
            .map(|(slot, bytes)| Shard {
                slot,
                disk_id: layout.devices[slot].clone(),
                location: None,
                relpath: Default::default(),
                sha256: if identity_payload {
                    digest.clone()
                } else {
                    algorithm.encode(bytes)
                },
                checksum_block_size: 0,
                subblock_sha256: Vec::new(),
                size: bytes.len(),
            })
            .collect(),
        storage_class: layout.tier,
    };
    geometry(&encoding)?;
    Ok((encoding, shards))
}

/// Rotate which device holds each encoded shard slot in bounded groups.
///
/// Shard slots keep their erasure-coding meaning: slots `0..k` are data and
/// slots `k..k+m` are parity. Only the slot-to-device assignment moves. A
/// group of consecutive blocks shares one assignment so each member receives
/// longer contiguous data runs; the next group rotates the data/parity roles.
/// Object IDs advance by one plus one allocation ID per shard, so dividing by
/// `(device_count + 1) * DATA_ROTATION_GROUP_BLOCKS` gives approximately one
/// rotation every `DATA_ROTATION_GROUP_BLOCKS` native data blocks even across
/// mixed transactions. The pointer is self-describing, so existing blocks keep
/// their original mapping and remain readable unchanged.
fn rotate_shard_devices(encoding: &mut FileBlock, object: u64) -> Result<()> {
    let devices = encoding
        .shards
        .iter()
        .map(|shard| shard.disk_id.clone())
        .collect::<Vec<_>>();
    if devices.is_empty() || !devices_distinct(&devices) {
        return Err(corrupt("invalid shard device mapping"));
    }
    let stride = devices.len() as u64 + 1;
    let group = object / stride.saturating_mul(super::DATA_ROTATION_GROUP_BLOCKS);
    let rotation = (group % devices.len() as u64) as usize;
    for (slot, shard) in encoding.shards.iter_mut().enumerate() {
        shard.disk_id = devices[(slot + rotation) % devices.len()].clone();
    }
    Ok(())
}

fn decode_with(
    encoding: &FileBlock,
    shards: Vec<Option<Vec<u8>>>,
    cipher: Option<&ObjectCipher<'_>>,
) -> Result<Vec<u8>> {
    let (k, m) = geometry(encoding)?;
    if shards.len() != k + m {
        return Err(corrupt("managed RS shard count mismatch"));
    }
    let recovered = RsCodec::reconstruct_cached(k, m, shards)?;
    for (i, bytes) in recovered.iter().enumerate() {
        if bytes.len() != encoding.shard_size
            || !ContentDigest::matches(bytes, &encoding.shards[i].sha256)
        {
            return Err(ArgosError::Checksum(
                "managed RS reconstructed shard mismatch".into(),
            ));
        }
    }
    decode_data(encoding, recovered.into_iter().take(k).collect(), cipher)
}

fn owned_prefix(mut shards: Vec<Vec<u8>>, compressed_size: usize) -> Vec<u8> {
    if shards.len() == 1 {
        let mut data = shards.pop().unwrap();
        data.truncate(compressed_size);
        return data;
    }
    copy_prefix(shards.iter().map(Vec::as_slice), compressed_size)
}

fn copy_prefix<'a>(shards: impl IntoIterator<Item = &'a [u8]>, compressed_size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(compressed_size);
    for shard in shards {
        let need = compressed_size.saturating_sub(out.len());
        if need == 0 {
            break;
        }
        let n = need.min(shard.len());
        out.extend_from_slice(&shard[..n]);
    }
    out
}

fn decode_ptr_data(
    ptr: &BlockPtr,
    shards: Vec<Vec<u8>>,
    cipher: Option<&ObjectCipher<'_>>,
) -> Result<Vec<u8>> {
    let mut compressed = owned_prefix(shards, ptr.physical_size as usize);
    let raw_size = ptr.logical_size as usize;
    if ptr.key_epoch > 0 {
        let cipher = cipher
            .filter(|c| c.epoch == ptr.key_epoch)
            .ok_or_else(|| ArgosError::PermissionDenied("object key epoch is locked".into()))?;
        let digest = ContentDigest::format_bytes(ptr.digest_alg, &ptr.logical_digest);
        compressed = crypto::decrypt_with_key(
            cipher.key,
            &ptr.nonce,
            &compressed,
            &cipher.aad(raw_size, ptr.compression, &digest),
        )?;
    }
    let data = match ptr.compression {
        Compression::None => compressed,
        Compression::Lz4 => {
            if compressed.len() < 4
                || u32::from_le_bytes(compressed[..4].try_into().unwrap()) as usize != raw_size
            {
                return Err(corrupt("managed LZ4 size mismatch"));
            }
            lz4_flex::block::decompress(&compressed[4..], raw_size)
                .map_err(|_| corrupt("managed LZ4 decode failed"))?
        }
        Compression::Zstd => zstd::bulk::decompress(&compressed, raw_size)
            .map_err(|_| corrupt("managed Zstd decode failed"))?,
    };
    if data.len() != raw_size || ptr.digest_alg.digest(&data) != ptr.logical_digest {
        return Err(ArgosError::Checksum(
            "managed RS object content mismatch".into(),
        ));
    }
    Ok(data)
}

fn decode_data(
    encoding: &FileBlock,
    shards: Vec<Vec<u8>>,
    cipher: Option<&ObjectCipher<'_>>,
) -> Result<Vec<u8>> {
    decode_compressed(
        encoding,
        owned_prefix(shards, encoding.compressed_size),
        cipher,
    )
}

fn decode_data_refs(
    encoding: &FileBlock,
    shards: &[Vec<u8>],
    cipher: Option<&ObjectCipher<'_>>,
) -> Result<Vec<u8>> {
    decode_compressed(
        encoding,
        copy_prefix(shards.iter().map(Vec::as_slice), encoding.compressed_size),
        cipher,
    )
}

fn decode_compressed(
    encoding: &FileBlock,
    mut compressed: Vec<u8>,
    cipher: Option<&ObjectCipher<'_>>,
) -> Result<Vec<u8>> {
    if let Some(epoch) = encoding_epoch(encoding)? {
        let cipher = cipher
            .filter(|c| c.epoch == epoch)
            .ok_or_else(|| ArgosError::PermissionDenied("object key epoch is locked".into()))?;
        let nonce =
            hex::decode(&encoding.nonce_hex).map_err(|_| corrupt("invalid object nonce"))?;
        compressed = crypto::decrypt_with_key(
            cipher.key,
            &nonce,
            &compressed,
            &cipher.aad(encoding.raw_size, encoding.codec, &encoding.raw_sha256),
        )?;
    }
    // Limit decompression by authenticated logical size (including malformed
    // compressed streams). No unbounded decode_all or size-prefixed LZ4.
    let data = match encoding.codec {
        Compression::None => compressed,
        Compression::Lz4 => {
            if compressed.len() < 4
                || u32::from_le_bytes(compressed[..4].try_into().unwrap()) as usize
                    != encoding.raw_size
            {
                return Err(corrupt("managed LZ4 size mismatch"));
            }
            lz4_flex::block::decompress(&compressed[4..], encoding.raw_size)
                .map_err(|_| corrupt("managed LZ4 decode failed"))?
        }
        Compression::Zstd => zstd::bulk::decompress(&compressed, encoding.raw_size)
            .map_err(|_| corrupt("managed Zstd decode failed"))?,
    };
    if data.len() != encoding.raw_size || !ContentDigest::matches(&data, &encoding.raw_sha256) {
        return Err(ArgosError::Checksum(
            "managed RS object content mismatch".into(),
        ));
    }
    Ok(data)
}

type EncodeOutcome = Result<(FileBlock, Vec<Vec<u8>>)>;

/// One worker's inbox. A batch is one message, so the per-batch cost is a
/// single wakeup per worker instead of a lock plus a wakeup per block, which
/// is what made encode coordination show up as futex waits.
struct EncodePool {
    inboxes: Vec<std::sync::mpsc::SyncSender<PoolWork>>,
    workers: usize,
}

/// One unit of work: a batch of block bytes plus the shared result table.
///
/// The batch owns its input bytes and its layout, and carries no borrowed
/// pointer. A worker that is still running therefore cannot observe freed
/// memory regardless of how the submitter returns: dropping the last queued
/// message or the last `Arc` only releases data the batch itself owns. The
/// deadline and channel-error paths rely on exactly that, so this must stay
/// owned even if it costs one copy per block.
struct PoolWork {
    /// Each job is (result slot, object id, owned block bytes).
    jobs: std::sync::Arc<[(usize, u64, Vec<u8>)]>,
    layout: ObjectLayout,
    algorithm: ContentDigest,
    results: std::sync::Arc<Vec<std::sync::Mutex<Option<EncodeOutcome>>>>,
    submitter: std::thread::Thread,
    next: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Counts finished jobs, not workers. A worker that never dequeues its
    /// batch contributes nothing and cannot satisfy the barrier.
    completed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl EncodePool {
    fn new(workers: usize) -> Self {
        let mut inboxes = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (tx, rx) = std::sync::mpsc::sync_channel::<PoolWork>(4);
            std::thread::Builder::new()
                .name("argosfs-encode".into())
                .spawn(move || {
                    while let Ok(work) = rx.recv() {
                        let mut done = 0usize;
                        loop {
                            let index =
                                work.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if index >= work.jobs.len() {
                                break;
                            }
                            let (slot, _id, data) = &work.jobs[index];
                            let encoded = encode_plaintext(data, &work.layout, work.algorithm);
                            // Each slot is written exactly once and only read
                            // after the batch completes. A private mutex keeps
                            // that store off the other workers' critical path.
                            *work.results[*slot].lock().expect("encode results") = Some(encoded);
                            done += 1;
                        }
                        // Count what this worker actually finished, not the
                        // batch size, or several workers would each claim the
                        // whole batch and the submitter would stop early.
                        let previous = work
                            .completed
                            .fetch_add(done, std::sync::atomic::Ordering::Release);
                        if done > 0
                            && previous < work.jobs.len()
                            && previous + done >= work.jobs.len()
                        {
                            work.submitter.unpark();
                        }
                    }
                })
                .expect("spawn encode worker");
            inboxes.push(tx);
        }
        Self { inboxes, workers }
    }

    fn encode(
        &self,
        layout: &ObjectLayout,
        blocks: &[&[u8]],
        id_seed: u64,
        encrypted: bool,
        algorithm: ContentDigest,
    ) -> Result<Vec<(FileBlock, Vec<Vec<u8>>)>> {
        let total = blocks.len();
        // The batch owns a copy of every block. Encoding already produces the
        // payload copy it returns, so the extra copy here is bounded by the
        // group size and it buys a hard guarantee: no worker can hold a
        // pointer into caller memory after this function returns, on the
        // deadline path or the channel-error path.
        let work_jobs: std::sync::Arc<[_]> = blocks
            .iter()
            .enumerate()
            .map(|(index, data)| (index, id_seed + index as u64, data.to_vec()))
            .collect();
        let results = std::sync::Arc::new(
            (0..total)
                .map(|_| std::sync::Mutex::new(None::<EncodeOutcome>))
                .collect::<Vec<_>>(),
        );
        let next = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let workers = self.workers.min(total);
        let _ = encrypted;
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let submitter = std::thread::current();
        for sender in self.inboxes.iter().take(workers) {
            let work = PoolWork {
                jobs: std::sync::Arc::clone(&work_jobs),
                layout: layout.clone(),
                algorithm,
                results: results.clone(),
                next: next.clone(),
                completed: completed.clone(),
                submitter: submitter.clone(),
            };
            sender
                .send(work)
                .map_err(|_| ArgosError::Message("encode worker unavailable".into()))?;
        }
        // The submitter encodes too. Waiting would put this thread to sleep on
        // a futex for exactly as long as the batch takes, which showed up as the
        // largest single item in a write; joining the work removes that wait and
        // gives the batch one more core on the same batch data.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if index >= total {
                break;
            }
            let (slot, _id, data) = &work_jobs[index];
            let encoded = encode_plaintext(data, layout, algorithm);
            *results[*slot].lock().expect("encode results") = Some(encoded);
            completed.fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        while completed.load(std::sync::atomic::Ordering::Acquire) < total {
            if std::time::Instant::now() > deadline {
                return Err(ArgosError::Message(
                    "payload encode workers did not complete".into(),
                ));
            }
            // An earlier `unpark` makes the next `park_timeout` return at once.
            std::thread::park_timeout(std::time::Duration::from_millis(50));
        }
        let collected = results
            .iter()
            .map(|slot| {
                slot.lock()
                    .expect("encode results")
                    .take()
                    .expect("encode slot")
            })
            .collect();
        collected
    }
}

fn encode_pool() -> &'static EncodePool {
    static POOL: std::sync::OnceLock<EncodePool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        // Sixteen is enough to saturate the hash pipeline for the batch sizes
        // the write queue forms, and it bounds the resident threads a mount
        // keeps alive. Above this the extra workers only add idle threads.
        let workers = crate::util::cached_parallelism().clamp(1, 16);
        EncodePool::new(workers)
    })
}

impl ManagedObjectGraph {
    pub(super) fn encode_object(
        &self,
        id: u64,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<(FileBlock, Vec<Vec<u8>>)> {
        let cipher = self.write_cipher(id)?;
        encode_with(
            data,
            layout,
            cipher.as_ref(),
            ContentDigest::preferred(&self.graph.tree)?,
        )
    }

    /// Encode and verify a relocation using the block's existing digest
    /// algorithm. The returned payloads are ready for allocation and batch
    /// persistence; this does not touch the metadata tree.
    pub(super) fn encode_relocation_db(
        &self,
        db: &DataBlock,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<(FileBlock, Vec<Vec<u8>>)> {
        let cipher = self.write_cipher(db.object)?;
        let (mut encoding, shards) = encode_with(
            data,
            layout,
            cipher.as_ref(),
            ContentDigest::from_alg(db.ptr.digest_alg),
        )?;
        rotate_shard_devices(&mut encoding, db.object)?;
        let decoded = self.decode_object(
            db.object,
            &encoding,
            shards.iter().cloned().map(Some).collect(),
        )?;
        if decoded != data {
            return Err(corrupt("relocation encoding changed object bytes"));
        }
        Ok((encoding, shards))
    }

    pub(super) fn decode_data_block(
        &self,
        db: &DataBlock,
        shards: Vec<Option<Vec<u8>>>,
        converting: bool,
    ) -> Result<Vec<u8>> {
        let ptr = &db.ptr;
        let epoch = db.key_epoch();
        if epoch.is_none() && !converting && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        let cipher = epoch.map(|e| self.cipher(db.object, e)).transpose()?;
        let k = usize::from(ptr.k);
        let m = usize::from(ptr.m);
        if shards.len() != k + m {
            return Err(corrupt("managed RS shard count mismatch"));
        }
        let recovered = RsCodec::reconstruct_cached(k, m, shards)?;
        for (i, bytes) in recovered.iter().enumerate() {
            if bytes.len() != ptr.shard_size as usize
                || ptr.digest_alg.digest(bytes) != ptr.shards[i].digest
            {
                return Err(ArgosError::Checksum(
                    "managed RS reconstructed shard mismatch".into(),
                ));
            }
        }
        decode_ptr_data(
            ptr,
            recovered.into_iter().take(k).collect(),
            cipher.as_ref(),
        )
    }

    pub(super) fn decode_data_block_data(
        &self,
        db: &DataBlock,
        shards: Vec<Option<Vec<u8>>>,
    ) -> Result<Vec<u8>> {
        let ptr = &db.ptr;
        let epoch = db.key_epoch();
        if epoch.is_none() && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        let cipher = epoch.map(|e| self.cipher(db.object, e)).transpose()?;
        let k = usize::from(ptr.k);
        let m = usize::from(ptr.m);
        let recovered = RsCodec::reconstruct_data_cached(k, m, shards)?;
        if recovered.len() != k {
            return Err(corrupt("managed data shard count mismatch"));
        }
        for (index, bytes) in recovered.iter().enumerate() {
            if bytes.len() != ptr.shard_size as usize
                || ptr.digest_alg.digest(bytes) != ptr.shards[index].digest
            {
                return Err(ArgosError::Checksum(
                    "managed RS reconstructed data shard mismatch".into(),
                ));
            }
        }
        decode_ptr_data(ptr, recovered, cipher.as_ref())
    }

    pub(super) fn decode_object(
        &self,
        id: u64,
        encoding: &FileBlock,
        shards: Vec<Option<Vec<u8>>>,
    ) -> Result<Vec<u8>> {
        self.decode_object_mode(id, encoding, shards, false)
    }
    /// `converting` accepts a plaintext object even though the graph already
    /// has an active epoch. Only the conversion sweep may do that: it is
    /// rewriting exactly those objects, and refusing them would make a
    /// populated pool impossible to encrypt.
    pub(super) fn decode_object_mode(
        &self,
        id: u64,
        encoding: &FileBlock,
        shards: Vec<Option<Vec<u8>>>,
        converting: bool,
    ) -> Result<Vec<u8>> {
        let epoch = encoding_epoch(encoding)?;
        if epoch.is_none() && !converting && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        let cipher = epoch.map(|epoch| self.cipher(id, epoch)).transpose()?;
        decode_with(encoding, shards, cipher.as_ref())
    }
    pub(super) fn stage_native(
        &self,
        tx: &mut edit::Edit<'_>,
        view: &str,
        key: BlockKey,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<(DataBlock, Vec<Vec<u8>>)> {
        let (db, payloads) = self.stage_native_record(tx, data, layout)?;
        tx.replace_mapping(view, key, Some(db.clone()))?;
        Ok((db, payloads))
    }
    /// Encode one block without touching the transaction. Pure with respect
    /// to `&self` apart from the key registry, so independent blocks can be
    /// encoded concurrently; the caller assigns object IDs afterwards.
    pub(super) fn preencode(
        &self,
        placeholder_id: u64,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<(FileBlock, Vec<Vec<u8>>)> {
        self.encode_object(placeholder_id, data, layout)
    }

    /// Encode independent blocks on several threads.
    ///
    /// Per-block integrity work is CPU bound and dominated by hashing: on a
    /// CPU without SHA extensions a single core hashes at roughly 300 MiB/s,
    /// so a sequential write spends longer in hashing than in the device.
    /// Encoding is pure with respect to the graph, so the blocks can be
    /// encoded in parallel and only the transaction-dependent allocation
    /// stays serial. Results are returned in input order, and a failure is
    /// reported rather than silently dropped.
    pub(super) fn preencode_batch(
        &self,
        blocks: &[&[u8]],
        layout: &ObjectLayout,
        id_seed: u64,
        encrypted: bool,
    ) -> Result<Vec<(FileBlock, Vec<Vec<u8>>)>> {
        if blocks.len() < 2 || encrypted {
            return blocks
                .iter()
                .enumerate()
                .map(|(index, data)| self.preencode(id_seed + index as u64, data, layout))
                .collect();
        }
        // Scoped threads cost a stack reservation and a wakeup per batch, and
        // a streaming writer issues many batches. The pool is created once and
        // reused; each batch is broadcast to the workers and collected by
        // index, so results stay in input order.
        let pool = encode_pool();
        pool.encode(
            layout,
            blocks,
            id_seed,
            encrypted,
            ContentDigest::preferred(&self.graph.tree)?,
        )
    }

    /// Move an already encoded plaintext block onto its final object ID.
    ///
    /// Only the AEAD associated data binds an object ID, so a plaintext
    /// encoding contains nothing ID-dependent and needs no recomputation. An
    /// encrypted one binds the ID in its nonce and AAD and must be re-encoded
    /// by the caller, which is why batched encoding of encrypted pools stays
    /// on the ordered path.
    fn rebind_id(&self, encoding: FileBlock, _id: u64) -> Result<FileBlock> {
        if encoding.encrypted {
            return Err(ArgosError::Invalid(
                "encrypted encodings must bind the final object ID".into(),
            ));
        }
        Ok(encoding)
    }

    /// Stage a block that was already encoded by `preencode_batch`. Assigns
    /// the real object ID, allocates extents, and returns the inline `DataBlock`.
    pub(super) fn stage_preencoded_record(
        &self,
        tx: &mut edit::Edit<'_>,
        data: &[u8],
        mut encoding: FileBlock,
        payloads: Vec<Vec<u8>>,
    ) -> Result<(DataBlock, Vec<Vec<u8>>)> {
        let id = tx.id()?;
        encoding = self.rebind_id(encoding, id)?;
        rotate_shard_devices(&mut encoding, id)?;
        self.ensure_layout_available(&encoding)?;
        let encoding = Self::prepare_encoding(&self.regions, tx, encoding, &payloads, Some(data))?;
        self.verify_native_source(id, &encoding, &payloads, data)?;
        let db = Self::record_verified_placement(tx, id, encoding)?;
        Ok((db, payloads))
    }

    pub(super) fn stage_native_record(
        &self,
        tx: &mut edit::Edit<'_>,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<(DataBlock, Vec<Vec<u8>>)> {
        let id = tx.id()?;
        let (mut encoding, payloads) = self.encode_object(id, data, layout)?;
        rotate_shard_devices(&mut encoding, id)?;
        self.ensure_layout_available(&encoding)?;
        let encoding = Self::prepare_encoding(&self.regions, tx, encoding, &payloads, Some(data))?;
        self.verify_native_source(id, &encoding, &payloads, data)?;
        let db = Self::record_verified_placement(tx, id, encoding)?;
        Ok((db, payloads))
    }
    /// Verify the native encoding against the exact caller bytes after
    /// prepare_encoding has verified every shard. This is strictly a
    /// private construction path; external encodings and degraded reads
    /// continue to use the full recovery verifier.
    fn verify_native_source(
        &self,
        id: u64,
        encoding: &FileBlock,
        payloads: &[Vec<u8>],
        source: &[u8],
    ) -> Result<()> {
        let (k, m) = geometry(encoding)?;
        verify_placement(encoding)?;
        if payloads.len() != k + m || encoding.raw_size != source.len() {
            return Err(corrupt("native encoding source geometry mismatch"));
        }
        let epoch = encoding_epoch(encoding)?;
        if epoch.is_none() && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        if k == 1 && m == 0 && epoch.is_none() && encoding.codec == Compression::None {
            // The native encoder hashed the source, and prepare_encoding
            // checked byte equality. The disk readback independently checks
            // the persisted payload before certification.
            // `prepare_encoding` already compared this immutable payload
            // with the exact source bytes. The allocation below cannot alter
            // it, so comparing the full block a second time only repeats a
            // memory scan. Hash equality and the persisted readback still
            // independently authenticate the same content.
            if encoding.compressed_size != source.len()
                || encoding.shards[0].sha256 != encoding.raw_sha256
            {
                return Err(ArgosError::Checksum(
                    "native plaintext source mismatch".into(),
                ));
            }
        } else {
            let cipher = epoch.map(|epoch| self.cipher(id, epoch)).transpose()?;
            // All encoded shard hashes have already been independently
            // verified. No shard is missing, so recovery is unnecessary.
            // Decode the data shards, authenticate the raw digest/AEAD, and
            // compare exact bytes to the input.
            let decoded = decode_data_refs(encoding, &payloads[..k], cipher.as_ref())?;
            if decoded != source {
                return Err(ArgosError::Checksum(
                    "native decoded source mismatch".into(),
                ));
            }
        }
        Ok(())
    }
    pub(super) fn write_native_with_edit(
        &mut self,
        view: &str,
        key: BlockKey,
        data: &[u8],
        layout: &ObjectLayout,
        namespace_edit: impl FnOnce(&mut edit::Edit<'_>) -> Result<()>,
    ) -> Result<u64> {
        self.ensure_data_barrier()?;
        let mut tx = edit::Edit::new(&self.graph.tree)?;
        let (db, payloads) = self.stage_native(&mut tx, view, key, data, layout)?;
        namespace_edit(&mut tx)?;
        let changes = tx.finish_foreground()?;
        self.commit_foreground_payloads(changes, std::iter::once((&db.ptr, payloads)))?;
        Ok(db.object)
    }
    pub fn write_plain(
        &mut self,
        view: &str,
        key: BlockKey,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<u64> {
        self.write_native_with_edit(view, key, data, layout, |_| Ok(()))
    }
    pub fn read_plain(&self, view: &str, key: BlockKey) -> Result<Option<Vec<u8>>> {
        match self.graph.lookup(view, key)? {
            Some(db) => self.materialize(&db).map(Some),
            None => Ok(None),
        }
    }

    /// Copy one validated subrange into `dst`. A plaintext cache hit copies
    /// only that range. `Ok(None)` is a hole; `Ok(Some(n))` is the number of
    /// bytes written, which can be shorter than `dst` at the end of a block.
    pub fn copy_plain_range(
        &self,
        view: &str,
        key: BlockKey,
        within: usize,
        dst: &mut [u8],
    ) -> Result<Option<usize>> {
        let Some(db) = self.graph.lookup(view, key)? else {
            return Ok(None);
        };
        if db.external_layout.is_some() {
            return Err(ArgosError::IncompatibleFormat(
                "unknown managed object encoding".into(),
            ));
        }
        let epoch = db.key_epoch();
        if epoch.is_none() && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        let expected = db.ptr.logical_size as usize;
        if epoch.is_none() && self.block_cache.is_some() && within < expected {
            let n = dst.len().min(expected - within);
            let digest = db.digest_string();
            let cache_key = format!("object:{}:{digest}", db.object);
            if self.block_cache.as_ref().is_some_and(|cache| {
                cache.copy_range(&cache_key, Some(&digest), expected, within, &mut dst[..n])
            }) {
                return Ok(Some(n));
            }
        }
        let data = self.materialize(&db)?;
        if within >= data.len() {
            return Ok(Some(0));
        }
        let n = dst.len().min(data.len() - within);
        dst[..n].copy_from_slice(&data[within..within + n]);
        Ok(Some(n))
    }

    fn materialize(&self, db: &DataBlock) -> Result<Vec<u8>> {
        if db.external_layout.is_some() {
            return Err(ArgosError::IncompatibleFormat(
                "unknown managed object encoding".into(),
            ));
        }
        let ptr = &db.ptr;
        let k = usize::from(ptr.k);
        let epoch = db.key_epoch();
        if epoch.is_none() && self.active_key_epoch()?.is_some() {
            return Err(corrupt("plaintext object in encrypted graph"));
        }
        let digest_str = self.block_cache.as_ref().map(|_| db.digest_string());
        let cache_key = digest_str
            .as_deref()
            .map(|d| format!("object:{}:{d}", db.object));
        if let (Some(cache), Some(key)) = (&self.block_cache, cache_key.as_deref()) {
            if epoch.is_some() {
                cache.remove(key);
            } else if let Some(data) = cache.get(key, digest_str.as_deref()) {
                if ptr.logical_size as usize == data.len() {
                    return Ok(data);
                }
                cache.remove(key);
            }
        }
        let shards = self.read_shards_ptr(ptr, Some(k))?;
        let data = self.decode_materialized_block(db, shards)?;
        self.cache_materialized(db, &data, false);
        Ok(data)
    }

    fn decode_materialized_block(
        &self,
        db: &DataBlock,
        mut shards: Vec<Option<Vec<u8>>>,
    ) -> Result<Vec<u8>> {
        let ptr = &db.ptr;
        let k = usize::from(ptr.k);
        let epoch = db.key_epoch();
        let data = if shards[..k].iter().all(Option::is_some) {
            let cipher = epoch.map(|e| self.cipher(db.object, e)).transpose()?;
            if k == 1 && ptr.compression == Compression::None && epoch.is_none() {
                let data = shards
                    .swap_remove(0)
                    .ok_or_else(|| corrupt("missing verified data shard"))?;
                if ptr.shards[0].digest != ptr.logical_digest
                    || data.len() != ptr.logical_size as usize
                    || data.len() != ptr.physical_size as usize
                {
                    return Err(ArgosError::Checksum(
                        "identity payload digest or size mismatch".into(),
                    ));
                }
                data
            } else {
                shards.truncate(k);
                decode_ptr_data(
                    ptr,
                    shards.into_iter().map(Option::unwrap).collect(),
                    cipher.as_ref(),
                )?
            }
        } else {
            self.decode_data_block_data(db, shards)?
        };
        Ok(data)
    }

    fn cache_materialized(&self, db: &DataBlock, data: &[u8], prefetch: bool) {
        if db.key_epoch().is_some() {
            return;
        }
        if let Some(cache) = &self.block_cache {
            let digest = db.digest_string();
            let key = format!("object:{}:{digest}", db.object);
            if prefetch {
                cache.put_prefetched_verified(&key, data, &digest);
            } else {
                let _ = cache.put_verified(&key, data, &digest);
            }
        }
    }

    fn materialize_demand_row(&self, db: &DataBlock, row: Vec<Option<Vec<u8>>>) -> Result<Vec<u8>> {
        let k = usize::from(db.ptr.k);
        // A degraded batch may already contain enough verified parity to
        // reconstruct the data. Unexpected I/O or digest failures still get
        // the normal per-block retry and alternate parity selection.
        if row.iter().flatten().take(k).count() < k {
            return self.materialize(db);
        }
        let data = self.decode_materialized_block(db, row)?;
        self.cache_materialized(db, &data, false);
        Ok(data)
    }

    /// Materialize several blocks, coalescing their data-shard reads by
    /// member. A block marked `needed` is returned decoded; a block marked
    /// `false` is only an already-satisfied spacer so a cached block in a
    /// large window does not split a contiguous physical run into small I/Os.
    /// The first `demand_count` entries have already tried direct range
    /// copies. Only speculative entries still need a plaintext cache lookup.
    pub(super) fn materialize_blocks_marked(
        &self,
        blocks: &[(&DataBlock, bool)],
        demand_count: usize,
    ) -> Result<Vec<Option<Vec<u8>>>> {
        if blocks.is_empty() {
            return Ok(Vec::new());
        }
        let active_epoch = self.active_key_epoch()?;
        let mut results: Vec<Option<Vec<u8>>> = (0..blocks.len()).map(|_| None).collect();
        let mut pending = Vec::new();
        for (index, &(db, needed)) in blocks.iter().enumerate() {
            if !needed {
                continue;
            }
            if db.external_layout.is_some() {
                return Err(ArgosError::IncompatibleFormat(
                    "unknown managed object encoding".into(),
                ));
            }
            let epoch = db.key_epoch();
            if epoch.is_none() && active_epoch.is_some() {
                return Err(corrupt("plaintext object in encrypted graph"));
            }
            if let Some(cache) = self
                .block_cache
                .as_ref()
                .filter(|_| epoch.is_some() || index >= demand_count)
            {
                let digest = db.digest_string();
                let key = format!("object:{}:{digest}", db.object);
                if epoch.is_some() {
                    cache.remove(&key);
                } else if let Some(data) = cache.get(&key, Some(&digest)) {
                    if db.ptr.logical_size as usize == data.len() {
                        results[index] = Some(data);
                        continue;
                    }
                    cache.remove(&key);
                }
            }
            pending.push(index);
        }
        if !pending.is_empty() {
            let bridge_cached = blocks.len() >= 8 && pending.len() * 2 >= blocks.len();
            if bridge_cached {
                let batch = blocks
                    .iter()
                    .enumerate()
                    .map(|(index, &(db, needed))| (db, needed && results[index].is_none()))
                    .collect::<Vec<_>>();
                let rows = self.read_data_shards_batch(&batch, BatchRead::Demand)?;
                for (index, (row, &(db, needed))) in rows.into_iter().zip(batch.iter()).enumerate()
                {
                    if !needed || results[index].is_some() {
                        continue;
                    }
                    let data = self.materialize_demand_row(db, row)?;
                    results[index] = Some(data);
                }
            } else {
                let pending_blocks = pending
                    .iter()
                    .map(|&index| (blocks[index].0, true))
                    .collect::<Vec<_>>();
                let rows = self.read_data_shards_batch(&pending_blocks, BatchRead::Demand)?;
                for (row, &block_index) in rows.into_iter().zip(&pending) {
                    let db = blocks[block_index].0;
                    let data = self.materialize_demand_row(db, row)?;
                    results[block_index] = Some(data);
                }
            }
        }
        Ok(results)
    }

    /// Prefetch several blocks in one per-member pass into the volatile
    /// prefetched tier. Only healthy data shards are used; missing or damaged
    /// data is left for the demanded read path and its parity fallback.
    pub(super) fn prefetch_data_blocks(&self, blocks: &[(&DataBlock, bool)]) -> Result<()> {
        let needed_count = blocks.iter().filter(|(_, needed)| *needed).count();
        if needed_count == 0 {
            return Ok(());
        }
        if self.active_key_epoch()?.is_some() {
            return Ok(());
        }
        let bridge_cached = blocks.len() >= 8 && needed_count * 2 >= blocks.len();
        if bridge_cached {
            let rows = self.read_data_shards_batch(blocks, BatchRead::Prefetch)?;
            for (row, &(db, needed)) in rows.into_iter().zip(blocks.iter()) {
                if needed {
                    self.prefetch_materialized_row(db, row);
                }
            }
        } else {
            let wanted = blocks
                .iter()
                .copied()
                .filter(|(_, needed)| *needed)
                .collect::<Vec<_>>();
            let rows = self.read_data_shards_batch(&wanted, BatchRead::Prefetch)?;
            for (row, &(db, needed)) in rows.into_iter().zip(wanted.iter()) {
                debug_assert!(needed);
                self.prefetch_materialized_row(db, row);
            }
        }
        Ok(())
    }

    fn prefetch_materialized_row(&self, db: &DataBlock, row: Vec<Option<Vec<u8>>>) {
        if db.external_layout.is_some() || db.key_epoch().is_some() {
            return;
        }
        let k = usize::from(db.ptr.k);
        if k == 0 || row.len() < k || !row[..k].iter().all(Option::is_some) {
            return;
        }
        if let Ok(data) = self.decode_materialized_block(db, row) {
            self.cache_materialized(db, &data, true);
        }
    }
    pub(super) fn reencode_data_db(
        &mut self,
        db: &DataBlock,
        data: &[u8],
        layout: &ObjectLayout,
    ) -> Result<()> {
        let cipher = self.write_cipher(db.object)?;
        let (mut encoding, shards) = encode_with(
            data,
            layout,
            cipher.as_ref(),
            ContentDigest::from_alg(db.ptr.digest_alg),
        )?;
        rotate_shard_devices(&mut encoding, db.object)?;
        let verified = self.decode_object(
            db.object,
            &encoding,
            shards.iter().cloned().map(Some).collect(),
        )?;
        self.relocate_inner(db.object, db.revision, encoding, &shards, |_, _| {
            Ok(verified)
        })
    }
    pub fn reencode(&mut self, view: &str, key: BlockKey, layout: &ObjectLayout) -> Result<()> {
        let db = self
            .graph
            .lookup(view, key)?
            .ok_or_else(|| ArgosError::NotFound("object mapping".into()))?;
        let data = self
            .read_plain(view, key)?
            .ok_or_else(|| corrupt("object mapping disappeared"))?;
        self.reencode_data_db(&db, &data, layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encrypted_object_aad_rejects_cross_object_and_cross_pool_replay() {
        let key = [37; 32];
        let layout = ObjectLayout {
            data_shards: 1,
            parity_shards: 1,
            devices: vec!["a".into(), "b".into()],
            compression: Compression::Lz4,
            compression_level: 0,
            tier: StorageTier::Warm,
        };
        let cipher = ObjectCipher {
            pool: [1; 16],
            id: 9,
            epoch: 1,
            key: &key,
        };
        let data = b"content authenticated to immutable object identity";
        let (encoding, shards) =
            encode_with(data, &layout, Some(&cipher), ContentDigest::Blake3).unwrap();
        let shards = || shards.iter().cloned().map(Some).collect();
        assert_eq!(
            decode_with(&encoding, shards(), Some(&cipher)).unwrap(),
            data
        );
        for wrong in [
            ObjectCipher {
                pool: [2; 16],
                ..cipher
            },
            ObjectCipher { id: 10, ..cipher },
            ObjectCipher { epoch: 2, ..cipher },
        ] {
            assert!(decode_with(&encoding, shards(), Some(&wrong)).is_err());
        }
        assert!(decode_with(&encoding, shards(), None).is_err());
    }
}
