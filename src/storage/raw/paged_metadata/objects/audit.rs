use super::*;
use spool::{ExternalSorter, RecordCursor, SortedCursor};

mod namespace_audit;
pub(crate) mod spool;

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct AuditReport {
    pub views: usize,
    pub logical_nodes: usize,
    pub namespace_nodes: usize,
    pub objects: usize,
    pub retired_edges: usize,
    pub retired_placements: usize,
    pub owned_extents: usize,
    pub free_extents: usize,
    pub free_bytes: u128,
    /// Inode count and logical bytes per storage tier on the live view.
    pub tiers: BTreeMap<crate::types::StorageTier, TierUsage>,
}

/// Per-tier live-namespace accounting, recomputed by the exhaustive audit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct TierUsage {
    pub inodes: u64,
    pub logical_bytes: u64,
}

fn number(bytes: &[u8]) -> Result<u64> {
    Ok(u64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| corrupt("invalid object graph ID key"))?,
    ))
}

fn push_id(sorter: &mut ExternalSorter, id: u64, kind: u8, next_id: u64) -> Result<()> {
    if id == 0 || id >= next_id {
        return Err(corrupt("duplicate or invalid logical allocation ID"));
    }
    let mut row = Vec::with_capacity(9);
    row.extend_from_slice(&id.to_be_bytes());
    row.push(kind);
    sorter.push(row)
}

fn push_edge(
    sorter: &mut ExternalSorter,
    kind: u8,
    id: u64,
    pointer: &impl Serialize,
) -> Result<()> {
    let mut row = Vec::with_capacity(9 + 128);
    row.push(kind);
    row.extend_from_slice(&id.to_be_bytes());
    row.extend_from_slice(&canonical_binary(pointer)?);
    sorter.push(row)
}

fn push_extent(
    sorter: &mut ExternalSorter,
    disk: &str,
    offset: u64,
    length: u64,
    is_free: bool,
) -> Result<()> {
    let mut row = disk_key_suffix(disk)?;
    row.extend_from_slice(&offset.to_be_bytes());
    row.extend_from_slice(&length.to_be_bytes());
    row.push(u8::from(is_free));
    sorter.push(row)
}

fn parse_extent(row: &[u8]) -> Result<(String, u64, u64, bool)> {
    if row.len() < 2 {
        return Err(corrupt("truncated physical extent audit row"));
    }
    let disk_len = u16::from_be_bytes(row[0..2].try_into().unwrap()) as usize;
    let disk_end = 2 + disk_len;
    if row.len() != disk_end + 17 {
        return Err(corrupt("truncated physical extent audit row"));
    }
    let disk = std::str::from_utf8(&row[2..disk_end])
        .map_err(|_| corrupt("invalid member ID in extent audit row"))?
        .to_owned();
    let offset = u64::from_be_bytes(row[disk_end..disk_end + 8].try_into().unwrap());
    let length = u64::from_be_bytes(row[disk_end + 8..disk_end + 16].try_into().unwrap());
    let is_free = match row[disk_end + 16] {
        0 => false,
        1 => true,
        _ => return Err(corrupt("invalid physical extent owner kind")),
    };
    Ok((disk, offset, length, is_free))
}

fn entry_key(entry: &[u8]) -> Result<[u8; 9]> {
    entry
        .get(..9)
        .ok_or_else(|| corrupt("truncated graph audit row"))?
        .try_into()
        .map_err(|_| corrupt("truncated graph audit row"))
}

fn peek_key(cursor: &SortedCursor) -> Result<Option<[u8; 9]>> {
    cursor.peek().map(entry_key).transpose()
}

struct AuditContext {
    state: Lifecycle,
    registry: Option<managed::KeyRegistry>,
    plaintext_before: Option<u64>,
    txid: u64,
}

impl AuditContext {
    fn verify_epoch(&self, key_epoch: Option<u64>, written: u64) -> Result<()> {
        if !self.state.managed {
            return Ok(());
        }
        match (key_epoch, &self.registry) {
            (None, None) => Ok(()),
            (None, Some(_)) if self.plaintext_before.is_some_and(|txid| written < txid) => Ok(()),
            (Some(epoch), Some(registry)) if registry.slots.contains_key(&epoch) => Ok(()),
            _ => Err(corrupt(
                "object refers to unavailable key epoch or violates encryption policy",
            )),
        }
    }
}

pub(super) fn run(tree: &TypedMetadata) -> Result<AuditReport> {
    let state: Lifecycle = decode_record(
        &tree
            .get(lifecycle_key())?
            .ok_or_else(|| corrupt("missing lifecycle"))?,
    )?;
    let registry = tree
        .get(managed::registry_key())?
        .map(|v| decode_record::<managed::KeyRegistry>(&v))
        .transpose()?;
    if let Some(registry) = &registry {
        registry.validate()?;
    }
    let context = AuditContext {
        state,
        registry,
        plaintext_before: None,
        txid: tree.txid(),
    };
    let context = AuditContext {
        plaintext_before: context.registry.as_ref().and_then(|r| r.registered_txid),
        ..context
    };

    let mut views = BTreeMap::<String, View>::new();
    let mut id_sort = ExternalSorter::new();
    let mut pointer_sort = ExternalSorter::new();
    let mut ledger_sort = ExternalSorter::new();
    let mut edge_sort = ExternalSorter::new();
    let mut shared_sort = ExternalSorter::new();
    let mut data_sort = ExternalSorter::new();
    let mut extent_sort = ExternalSorter::new();

    let mut logical_nodes = 0usize;
    let mut namespace_nodes = 0usize;
    let mut retired_edges = 0usize;
    let mut retired_placements = 0usize;
    let mut owned_extents = 0usize;

    let domains = tree.block_tree().catalog_domains()?;
    for domain in domains {
        if matches!(domain, 14 | 15 | 0xff00) || (context.state.managed && matches!(domain, 8 | 9))
        {
            // Internal snapshot, deadlist/retired-metadata domains are not part
            // of the logical object graph audit. Managed allocator domains are
            // fully validated by the streaming free-index and partition audit
            // below; skipping them here avoids reading hundreds of thousands of
            // `REGION`/`FREE` records just to ignore them.
            continue;
        }
        let mut cursor = RecordCursor::domain(tree, domain)?;
        while let Some((key, value)) = cursor.next()? {
            match domain {
                VIEW => {
                    let name = std::str::from_utf8(&key.as_bytes()[2..])
                        .map_err(|_| corrupt("invalid view name"))?
                        .to_owned();
                    if view_key(&name)? != key {
                        return Err(corrupt("invalid view key"));
                    }
                    let view: View = decode_record(&value)?;
                    push_id(&mut id_sort, view.id, 0, context.state.next_id)?;
                    if let Some(root) = view.root {
                        push_edge(&mut edge_sort, 0, root.id, &root)?;
                    }
                    if let Some(root) = &view.namespace {
                        push_edge(&mut edge_sort, 1, root.id(), root)?;
                    }
                    views.insert(name, view);
                }
                19 => {
                    // SHARED_REF is traversed only when comparing against leaf
                    // edge counts after the data-block join below.
                    let id = number(&key.as_bytes()[2..])?;
                    let count: u64 = decode_record(&value)?;
                    if count < 2 {
                        return Err(corrupt("sparse shared refcount below 2"));
                    }
                    let mut row = Vec::with_capacity(16);
                    row.extend_from_slice(&id.to_be_bytes());
                    row.extend_from_slice(&count.to_be_bytes());
                    shared_sort.push(row)?;
                }
                NODE => {
                    let suffix = &key.as_bytes()[2..];
                    if suffix.len() == 9 {
                        let id = namespace::node_id(suffix)?;
                        push_id(&mut id_sort, id, 2, context.state.next_id)?;
                        let node: namespace::NsNode = decode_record(&value)?;
                        let pointer = node.body.descriptor(id)?;
                        let mut row = Vec::with_capacity(9 + 64);
                        row.push(1);
                        row.extend_from_slice(&id.to_be_bytes());
                        row.extend_from_slice(&canonical_binary(&pointer)?);
                        pointer_sort.push(row)?;
                        if let namespace::NsBody::Branch(children) = &node.body {
                            for child in children {
                                push_edge(&mut edge_sort, 1, child.id(), child)?;
                            }
                        }
                        namespace_nodes += 1;
                    } else {
                        let id = number(suffix)?;
                        push_id(&mut id_sort, id, 1, context.state.next_id)?;
                        let node: Node = decode_record(&value)?;
                        let pointer = node.body.descriptor(id)?;
                        let mut row = Vec::with_capacity(9 + 128);
                        row.push(0);
                        row.extend_from_slice(&id.to_be_bytes());
                        row.extend_from_slice(&canonical_binary(&pointer)?);
                        pointer_sort.push(row)?;
                        match &node.body {
                            NodeBody::Branch(children) => {
                                for child in children {
                                    push_edge(&mut edge_sort, 0, child.id, child)?;
                                }
                            }
                            NodeBody::Leaf(items) => {
                                for (_, db) in items {
                                    db.validate()?;
                                    if !valid_id(db.object, context.state.next_id)
                                        || !valid_id(db.ptr.block_id, context.state.next_id)
                                    {
                                        return Err(corrupt(
                                            "data block ID out of lifecycle bounds",
                                        ));
                                    }
                                    let encoded = encode_binary_record(db)?;
                                    let mut row = Vec::with_capacity(8 + encoded.len());
                                    row.extend_from_slice(&db.ptr.block_id.to_be_bytes());
                                    row.extend_from_slice(&encoded);
                                    data_sort.push(row)?;
                                }
                            }
                        }
                        logical_nodes += 1;
                    }
                }
                NODE_REF => {
                    let suffix = &key.as_bytes()[2..];
                    if suffix.len() == 9 {
                        let id = namespace::node_id(suffix)?;
                        let ledger: NodeLedger<namespace::NsRef> = decode_record(&value)?;
                        let mut row = Vec::with_capacity(17 + 64);
                        row.push(1);
                        row.extend_from_slice(&id.to_be_bytes());
                        row.extend_from_slice(&ledger.refs.to_be_bytes());
                        row.extend_from_slice(&canonical_binary(&ledger.pointer)?);
                        ledger_sort.push(row)?;
                    } else {
                        let id = number(suffix)?;
                        let ledger: NodeLedger<NodeRef> = decode_record(&value)?;
                        let mut row = Vec::with_capacity(17 + 128);
                        row.push(0);
                        row.extend_from_slice(&id.to_be_bytes());
                        row.extend_from_slice(&ledger.refs.to_be_bytes());
                        row.extend_from_slice(&canonical_binary(&ledger.pointer)?);
                        ledger_sort.push(row)?;
                    }
                }
                RETIRE => {
                    let suffix = &key.as_bytes()[2..];
                    let (&tag, tail) = suffix
                        .split_first()
                        .ok_or_else(|| corrupt("invalid retirement key"))?;
                    let id = number(tail)?;
                    push_id(&mut id_sort, id, 3, context.state.next_id)?;
                    match tag {
                        b'N' => {
                            let record: RetiredNode = decode_record(&value)?;
                            if record.eligible_after == 0
                                || record.eligible_after > context.txid.saturating_add(1)
                            {
                                return Err(corrupt("invalid retirement barrier"));
                            }
                            push_edge(&mut edge_sort, 0, record.root.id, &record.root)?;
                            retired_edges += 1;
                        }
                        b'S' => {
                            let record: namespace::NsRetired = decode_record(&value)?;
                            if record.eligible_after == 0
                                || record.eligible_after > context.txid.saturating_add(1)
                            {
                                return Err(corrupt("invalid namespace retirement barrier"));
                            }
                            push_edge(&mut edge_sort, 1, record.root.id(), &record.root)?;
                            retired_edges += 1;
                        }
                        b'E' => {
                            let record: RetiredExtents = decode_record(&value)?;
                            record.validate_structure()?;
                            if record.retired_at > context.txid {
                                return Err(corrupt("invalid retired extents barrier"));
                            }
                            for &epoch in &record.key_epochs {
                                context.verify_epoch(Some(epoch), record.retired_at)?;
                            }
                            if let Some(max_pt) = record.plaintext_max_txid {
                                context.verify_epoch(None, max_pt)?;
                            }
                            retired_placements += 1;
                            owned_extents = owned_extents
                                .checked_add(record.extents.len())
                                .ok_or_else(|| corrupt("audit reference overflow"))?;
                            for (disk, offset, length) in &record.extents {
                                push_extent(&mut extent_sort, disk, *offset, *length, false)?;
                            }
                        }
                        _ => return Err(corrupt("unknown retirement record")),
                    }
                }
                8 | 9 => {
                    // Allocator records are validated by the streaming
                    // allocator audit below when the graph is managed.
                }
                LIFECYCLE if key == lifecycle_key() => {}
                LIFECYCLE
                    if context.state.managed
                        && key == super::key(LIFECYCLE, b"compression-policy") =>
                {
                    let (_, level): (crate::types::Compression, i32) = decode_record(&value)?;
                    if !(-7..=22).contains(&level) {
                        return Err(corrupt("invalid compression policy"));
                    }
                }
                LIFECYCLE if context.state.managed && key == managed::observations_key() => {
                    let records: BTreeMap<String, managed::MemberObservation> =
                        decode_record(&value)?;
                    if records.keys().any(|id| id.is_empty()) {
                        return Err(corrupt("invalid member observations"));
                    }
                    for record in records.values() {
                        record.validate()?;
                    }
                }
                LIFECYCLE if context.state.managed && key == managed::registry_key() => {}
                LIFECYCLE
                    if context.state.managed && key == managed::deferred_commit_policy_key() =>
                {
                    decode_record::<crate::types::DeferredCommitPolicy>(&value)?
                        .validate()
                        .map_err(|e| corrupt(&format!("invalid deferred commit policy: {e}")))?;
                }
                LIFECYCLE if context.state.managed && key == managed::evacuation_key() => {
                    decode_record::<managed::EvacuationProgress>(&value)?.validate()?;
                }
                LIFECYCLE if context.state.managed && key == managed::scrub_key() => {
                    decode_record::<managed::ScrubProgress>(&value)?
                        .validate(context.state.next_id)?;
                }
                _ => return Err(corrupt("foreign record in isolated object graph")),
            }
        }
    }

    if !views.get("live").is_some_and(|v| v.writable && v.id == 1) {
        return Err(corrupt("missing active live view"));
    }

    // 1. Validate every allocated logical ID is in range and unique.
    {
        let mut ids = SortedCursor::new(id_sort.finish()?)?;
        let mut previous = None::<u64>;
        while let Some(row) = ids.take()? {
            if row.len() != 9 {
                return Err(corrupt("truncated logical allocation audit row"));
            }
            let id = u64::from_be_bytes(row[0..8].try_into().unwrap());
            if previous == Some(id) {
                return Err(corrupt("duplicate or invalid logical allocation ID"));
            }
            previous = Some(id);
        }
    }

    // 2. Node descriptors, ownership ledgers, branch/root edges and refcounts.
    {
        let mut pointers = SortedCursor::new(pointer_sort.finish()?)?;
        let mut ledgers = SortedCursor::new(ledger_sort.finish()?)?;
        let mut edges = SortedCursor::new(edge_sort.finish()?)?;
        loop {
            let pk = peek_key(&pointers)?;
            let lk = peek_key(&ledgers)?;
            let ek = peek_key(&edges)?;
            let next = [pk, lk, ek].into_iter().flatten().min();
            let Some(key) = next else {
                break;
            };
            let pointer_row = if pk == Some(key) {
                let row = pointers.take()?.unwrap();
                if peek_key(&pointers)? == Some(key) {
                    return Err(corrupt("node ownership ledger count mismatch"));
                }
                Some(row)
            } else {
                None
            };
            let ledger_row = if lk == Some(key) {
                let row = ledgers.take()?.unwrap();
                if peek_key(&ledgers)? == Some(key) {
                    return Err(corrupt("node ownership ledger count mismatch"));
                }
                Some(row)
            } else {
                None
            };
            let kind = key[0];
            if pointer_row.is_none() && ledger_row.is_none() {
                if edges
                    .peek()
                    .is_some_and(|entry| entry.get(..9) == Some(key.as_slice()))
                {
                    return Err(corrupt(if kind == 0 {
                        "dangling logical node reference"
                    } else {
                        "dangling namespace reference"
                    }));
                }
                continue;
            }
            if pointer_row.is_none() || ledger_row.is_none() {
                return Err(corrupt(if kind == 0 {
                    "logical node ownership ledger count mismatch"
                } else {
                    "node ownership ledger count mismatch"
                }));
            }
            let pointer = &pointer_row.as_ref().unwrap()[9..];
            let ledger = ledger_row.as_ref().unwrap();
            if ledger.len() < 17 {
                return Err(corrupt("truncated ownership ledger audit row"));
            }
            let refs = u64::from_be_bytes(ledger[9..17].try_into().unwrap());
            let ledger_pointer = &ledger[17..];
            if refs == 0 || pointer != ledger_pointer {
                return Err(corrupt(if kind == 0 {
                    "block ownership ledger identity mismatch"
                } else {
                    "namespace ownership ledger identity mismatch"
                }));
            }
            let mut count = 0u64;
            while edges
                .peek()
                .is_some_and(|entry| entry.get(..9) == Some(key.as_slice()))
            {
                let edge = edges.take()?.unwrap();
                if edge.len() < 9 {
                    return Err(corrupt("truncated graph audit row"));
                }
                if &edge[9..] != ledger_pointer {
                    return Err(corrupt(if kind == 0 {
                        "logical node edge identity mismatch"
                    } else {
                        "namespace audit identity mismatch"
                    }));
                }
                count = count
                    .checked_add(1)
                    .ok_or_else(|| corrupt("audit reference overflow"))?;
            }
            if count != refs {
                return Err(corrupt(if kind == 0 {
                    "logical node ownership ledger mismatch"
                } else {
                    "namespace reference ledger mismatch"
                }));
            }
        }
    }

    // 3. Data blocks: validate shared descriptors, sparse SHARED_REF counts,
    // and emit their physical extents.
    let mut objects = 0usize;
    {
        let mut data = SortedCursor::new(data_sort.finish()?)?;
        let mut shared = SortedCursor::new(shared_sort.finish()?)?;
        while let Some(first) = data.peek().map(<[u8]>::to_vec) {
            if first.len() < 8 {
                return Err(corrupt("truncated inline data block audit row"));
            }
            let block_id = u64::from_be_bytes(first[0..8].try_into().unwrap());
            let mut count = 0u64;
            let mut descriptor: Option<Vec<u8>> = None;
            while let Some(entry) = data.peek() {
                if entry.len() < 8 || entry[0..8] != block_id.to_be_bytes() {
                    break;
                }
                let entry = data.take()?.unwrap();
                if let Some(descriptor) = &descriptor {
                    if descriptor.as_slice() != &entry[8..] {
                        return Err(corrupt("conflicting inline data block descriptors"));
                    }
                } else {
                    descriptor = Some(entry[8..].to_vec());
                }
                count = count
                    .checked_add(1)
                    .ok_or_else(|| corrupt("audit reference overflow"))?;
            }
            let db: DataBlock = decode_record(descriptor.as_deref().unwrap())?;
            if db.ptr.block_id != block_id {
                return Err(corrupt("data block descriptor index mismatch"));
            }
            context.verify_epoch(db.key_epoch(), db.ptr.birth_txid)?;
            objects += 1;
            let actual_shared = match shared.peek() {
                Some(entry) => {
                    if entry.len() != 16 {
                        return Err(corrupt("truncated shared reference audit row"));
                    }
                    let id = u64::from_be_bytes(entry[0..8].try_into().unwrap());
                    if id < block_id {
                        return Err(corrupt("sparse shared block ownership ledger mismatch"));
                    }
                    if id == block_id {
                        let entry = shared.take()?.unwrap();
                        Some(u64::from_be_bytes(entry[8..16].try_into().unwrap()))
                    } else {
                        None
                    }
                }
                None => None,
            };
            match (count >= 2, actual_shared) {
                (true, Some(actual)) if actual == count => {}
                (false, None) => {}
                _ => return Err(corrupt("sparse shared block ownership ledger mismatch")),
            }
            for shard in &db.ptr.shards {
                owned_extents = owned_extents
                    .checked_add(1)
                    .ok_or_else(|| corrupt("audit reference overflow"))?;
                push_extent(
                    &mut extent_sort,
                    &shard.disk_id,
                    shard.offset,
                    shard.length,
                    false,
                )?;
            }
        }
        if shared.peek().is_some() {
            return Err(corrupt("sparse shared block ownership ledger mismatch"));
        }
    }

    // 4. Cross-check each published namespace against its own Block root.
    let namespace_mode = views["live"].namespace.is_some();
    if namespace_mode != context.state.namespace_block_size.is_some()
        || context
            .state
            .namespace_block_size
            .is_some_and(|size| !managed::valid_namespace_block_size(size))
    {
        return Err(corrupt("invalid namespace block size"));
    }
    let namespace_block_size = context.state.namespace_block_size.unwrap_or(1);
    let mut tiers = BTreeMap::<crate::types::StorageTier, TierUsage>::new();
    let mut live_tiers = true;
    for view in views.values() {
        if view.namespace.is_some() != namespace_mode {
            return Err(corrupt("mixed namespace and block-only views"));
        }
        if let Some(root) = &view.namespace {
            let audit = namespace_audit::audit_view(tree, root, live_tiers)?;
            if live_tiers {
                live_tiers = false;
                tiers = audit.tiers;
            }
            let mut inode_cursor = audit.inodes.cursor();
            let mut pending = view.root.into_iter().collect::<Vec<_>>();
            let mut last_key: Option<BlockKey> = None;
            while let Some(ptr) = pending.pop() {
                let node = super::verified_node(tree, ptr)?;
                match node.body {
                    NodeBody::Branch(children) => {
                        for child in children.into_iter().rev() {
                            pending.push(child);
                        }
                    }
                    NodeBody::Leaf(entries) => {
                        for (key, db) in entries {
                            if let Some(previous) = last_key {
                                if key <= previous {
                                    return Err(corrupt("duplicate Block node within view"));
                                }
                            }
                            last_key = Some(key);
                            inode_cursor.check_mapping(
                                key.inode,
                                key.offset,
                                db.length(),
                                namespace_block_size,
                            )?;
                        }
                    }
                }
            }
        }
    }

    // 5. Verify all metadata blocks are readable and report device errors with
    // the same distinction as the old records-map audit. For managed pools,
    // combine this with the metadata-extent collection needed by the partition
    // audit below so the full metadata tree is walked once, not twice.
    let mut unavailable = None;
    if context.state.managed {
        let result = tree.block_tree().visit_owned_blocks(|ptr| {
            for shard in &ptr.shards {
                push_extent(
                    &mut extent_sort,
                    &shard.disk_id,
                    shard.offset,
                    shard.length,
                    false,
                )?;
            }
            Ok(())
        });
        match result {
            Ok(()) => {}
            Err(err @ (ArgosError::CorruptedMetadata(_) | ArgosError::Checksum(_))) => {
                return Err(corrupt(&format!(
                    "member-local physical allocator audit failed on shared-block-tree: {err}"
                )));
            }
            Err(err) => {
                unavailable.get_or_insert(err);
            }
        }
    } else {
        for (disk, result) in tree.audit_allocators() {
            match result {
                Ok(()) => {}
                Err(err @ (ArgosError::CorruptedMetadata(_) | ArgosError::Checksum(_))) => {
                    return Err(corrupt(&format!(
                        "member-local physical allocator audit failed on {disk}: {err}"
                    )));
                }
                Err(err) => {
                    unavailable.get_or_insert(err);
                }
            }
        }
    }
    if let Some(err) = unavailable {
        return Err(err);
    }

    // 6. Allocator free indexes and exact physical partition audit. Managed
    // metadata extents were already pushed during the single tree walk above.
    let (free_extents, free_bytes) = if context.state.managed {
        let allocator = managed::audit_free_indexes(tree, |disk, offset, length| {
            push_extent(&mut extent_sort, disk, offset, length, true)
        })?;
        let mut extents = SortedCursor::new(extent_sort.finish()?)?;
        managed::audit_free_partition(allocator, || {
            let Some(row) = extents.take()? else {
                return Ok(None);
            };
            parse_extent(&row).map(Some)
        })?
    } else {
        let mut extents = SortedCursor::new(extent_sort.finish()?)?;
        let mut previous: Option<(String, u64)> = None;
        while let Some(row) = extents.take()? {
            let (disk, offset, length, _) = parse_extent(&row)?;
            if let Some((prev_disk, prev_end)) = &previous {
                if *prev_disk == disk && *prev_end > offset {
                    return Err(corrupt("overlapping owned physical extents"));
                }
            }
            let end = offset
                .checked_add(length)
                .ok_or_else(|| corrupt("owned extent end overflow"))?;
            previous = Some((disk, end));
        }
        (0, 0)
    };

    Ok(AuditReport {
        views: views.len(),
        logical_nodes,
        namespace_nodes,
        objects,
        retired_edges,
        retired_placements,
        owned_extents,
        free_extents,
        free_bytes,
        tiers,
    })
}

fn valid_id(id: u64, next_id: u64) -> bool {
    id != 0 && id < next_id
}
