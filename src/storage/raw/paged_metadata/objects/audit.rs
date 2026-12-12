use super::*;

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

fn inc(counts: &mut BTreeMap<u64, u64>, id: u64) -> Result<()> {
    let count = counts.entry(id).or_default();
    *count = count
        .checked_add(1)
        .ok_or_else(|| corrupt("audit reference overflow"))?;
    Ok(())
}

pub(super) fn run(tree: &TypedMetadata) -> Result<AuditReport> {
    let records = tree.records()?;
    let state: Lifecycle = decode_record(
        records
            .get(&lifecycle_key())
            .ok_or_else(|| corrupt("missing lifecycle"))?,
    )?;
    let registry = records
        .get(&managed::registry_key())
        .map(|v| decode_record::<managed::KeyRegistry>(v))
        .transpose()?;
    if let Some(registry) = &registry {
        registry.validate()?;
    }
    let plaintext_before = registry.as_ref().and_then(|r| r.registered_txid);
    let verify_epoch = |key_epoch: Option<u64>, written: u64| -> Result<()> {
        if !state.managed {
            return Ok(());
        }
        match (key_epoch, &registry) {
            (None, None) => Ok(()),
            (None, Some(_)) if plaintext_before.is_some_and(|txid| written < txid) => Ok(()),
            (Some(epoch), Some(registry)) if registry.slots.contains_key(&epoch) => Ok(()),
            _ => Err(corrupt(
                "object refers to unavailable key epoch or violates encryption policy",
            )),
        }
    };
    let valid_id = |id: u64| id != 0 && id < state.next_id;
    let mut ids = BTreeSet::new();
    let mut nodes = BTreeMap::<u64, Node>::new();
    let mut shared_refs = BTreeMap::<u64, u64>::new();
    let mut views = BTreeMap::<String, View>::new();
    let mut queue = Vec::<RetiredNode>::new();
    let mut ns_nodes = BTreeMap::<u64, namespace::NsNode>::new();
    let mut ns_queue = Vec::<namespace::NsRetired>::new();
    let mut node_ledgers = BTreeMap::<u64, NodeLedger<NodeRef>>::new();
    let mut ns_ledgers = BTreeMap::<u64, NodeLedger<namespace::NsRef>>::new();
    let mut retired = Vec::<RetiredExtents>::new();
    let mut allocator_records = BTreeMap::new();
    for (key, value) in records {
        let suffix = &key.as_bytes()[2..];
        let allocated = match key.domain() {
            VIEW => {
                let name = std::str::from_utf8(suffix)
                    .map_err(|_| corrupt("invalid view name"))?
                    .to_owned();
                if view_key(&name)? != key {
                    return Err(corrupt("invalid view key"));
                }
                let view: View = decode_record(&value)?;
                let id = view.id;
                views.insert(name, view);
                Some(id)
            }
            NODE if suffix.len() == 9 => {
                let id = namespace::node_id(suffix)?;
                ns_nodes.insert(id, decode_record(&value)?);
                Some(id)
            }
            NODE => {
                let id = number(suffix)?;
                let node: Node = decode_record(&value)?;
                node.body.descriptor(id)?;
                nodes.insert(id, node);
                Some(id)
            }
            NODE_REF if suffix.len() == 9 => {
                let id = namespace::node_id(suffix)?;
                ns_ledgers.insert(id, decode_record(&value)?);
                None
            }
            NODE_REF => {
                let id = number(suffix)?;
                node_ledgers.insert(id, decode_record(&value)?);
                None
            }
            SHARED_REF => {
                let id = number(suffix)?;
                let count: u64 = decode_record(&value)?;
                if count < 2 {
                    return Err(corrupt("sparse shared refcount below 2"));
                }
                shared_refs.insert(id, count);
                None
            }
            RETIRE => {
                let (&tag, tail) = suffix
                    .split_first()
                    .ok_or_else(|| corrupt("invalid retirement key"))?;
                let id = number(tail)?;
                match tag {
                    b'N' => {
                        let record: RetiredNode = decode_record(&value)?;
                        if record.eligible_after == 0
                            || record.eligible_after > tree.txid().saturating_add(1)
                        {
                            return Err(corrupt("invalid retirement barrier"));
                        }
                        queue.push(record);
                    }
                    b'S' => {
                        let record: namespace::NsRetired = decode_record(&value)?;
                        if record.eligible_after == 0
                            || record.eligible_after > tree.txid().saturating_add(1)
                        {
                            return Err(corrupt("invalid namespace retirement barrier"));
                        }
                        ns_queue.push(record);
                    }
                    b'E' => {
                        let record: RetiredExtents = decode_record(&value)?;
                        record.validate_structure()?;
                        if record.retired_at > tree.txid() {
                            return Err(corrupt("invalid retired extents barrier"));
                        }
                        retired.push(record);
                    }
                    _ => return Err(corrupt("unknown retirement record")),
                }
                Some(id)
            }
            8 | 9 if state.managed => {
                allocator_records.insert(key, value);
                None
            }
            LIFECYCLE if key == lifecycle_key() => None,
            LIFECYCLE if state.managed && key == super::key(LIFECYCLE, b"compression-policy") => {
                let (_, level): (crate::types::Compression, i32) = decode_record(&value)?;
                if !(-7..=22).contains(&level) {
                    return Err(corrupt("invalid compression policy"));
                }
                None
            }
            LIFECYCLE if state.managed && key == managed::observations_key() => {
                let records: BTreeMap<String, managed::MemberObservation> = decode_record(&value)?;
                if records.keys().any(|id| id.is_empty()) {
                    return Err(corrupt("invalid member observations"));
                }
                for record in records.values() {
                    record.validate()?;
                }
                None
            }
            LIFECYCLE if state.managed && key == managed::registry_key() => None,
            LIFECYCLE if state.managed && key == managed::evacuation_key() => {
                decode_record::<managed::EvacuationProgress>(&value)?.validate()?;
                None
            }
            LIFECYCLE
                if state.managed && key == super::key(LIFECYCLE, b"segment-reservation/v1") =>
            {
                let (old, new): (Vec<managed::DataRegion>, Vec<managed::DataRegion>) =
                    decode_record(&value)?;
                if old.is_empty()
                    || old.len() != new.len()
                    || old.iter().zip(&new).any(|(a, b)| {
                        a.validate_geometry().is_err()
                            || b.validate_geometry().is_err()
                            || !a.contains_region(b)
                            || a.capacity().ok() <= b.capacity().ok()
                    })
                {
                    return Err(corrupt("invalid segment reservation record"));
                }
                None
            }
            LIFECYCLE if state.managed && key == super::key(LIFECYCLE, b"segment-reclaim/v1") => {
                decode_record::<managed::MetadataReclaim>(&value)?.validate()?;
                None
            }
            LIFECYCLE if state.managed && key == managed::scrub_key() => {
                decode_record::<managed::ScrubProgress>(&value)?.validate(state.next_id)?;
                None
            }
            _ => return Err(corrupt("foreign record in isolated object graph")),
        };
        if allocated.is_some_and(|id| !valid_id(id) || !ids.insert(id)) {
            return Err(corrupt("duplicate or invalid logical allocation ID"));
        }
    }
    if !views.get("live").is_some_and(|v| v.writable && v.id == 1) {
        return Err(corrupt("missing active live view"));
    }
    if nodes.len() != node_ledgers.len() || ns_nodes.len() != ns_ledgers.len() {
        return Err(corrupt("node ownership ledger count mismatch"));
    }
    for (&id, node) in &mut nodes {
        let ledger = node_ledgers
            .remove(&id)
            .ok_or_else(|| corrupt("missing block ownership ledger"))?;
        if ledger.pointer != node.body.descriptor(id)? || ledger.refs == 0 {
            return Err(corrupt("block ownership ledger identity mismatch"));
        }
        node.refs = ledger.refs;
    }
    for (&id, node) in &mut ns_nodes {
        let ledger = ns_ledgers
            .remove(&id)
            .ok_or_else(|| corrupt("missing namespace ownership ledger"))?;
        namespace::attach_ledger(id, node, ledger)?;
    }
    namespace::audit_nodes(
        &ns_nodes,
        views
            .values()
            .filter_map(|view| view.namespace.clone())
            .chain(ns_queue.iter().map(|r| r.root.clone())),
    )?;

    // Walk all reachable block nodes (views + retired roots), verify exact
    // node refcounts, sparse SHARED_REF counts, and collect unique DataBlocks.
    let mut pending = views
        .values()
        .filter_map(|v| v.root)
        .chain(queue.iter().map(|r| r.root))
        .collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    let mut node_counts = BTreeMap::new();
    let mut block_counts = BTreeMap::<u64, u64>::new();
    let mut data_blocks = BTreeMap::<u64, DataBlock>::new();
    while let Some(ptr) = pending.pop() {
        inc(&mut node_counts, ptr.id)?;
        let node = nodes
            .get(&ptr.id)
            .ok_or_else(|| corrupt("dangling logical node reference"))?;
        if node.body.descriptor(ptr.id)? != ptr {
            return Err(corrupt("logical node edge identity mismatch"));
        }
        if !seen.insert(ptr.id) {
            continue;
        }
        match &node.body {
            NodeBody::Branch(children) => pending.extend(children),
            NodeBody::Leaf(items) => {
                for (_, db) in items {
                    db.validate()?;
                    if !valid_id(db.object) || !valid_id(db.ptr.block_id) {
                        return Err(corrupt("data block ID out of lifecycle bounds"));
                    }
                    if let Some(existing) = data_blocks.get(&db.ptr.block_id) {
                        if existing != db {
                            return Err(corrupt("conflicting inline data block descriptors"));
                        }
                    } else {
                        verify_epoch(db.key_epoch(), db.ptr.birth_txid)?;
                        data_blocks.insert(db.ptr.block_id, db.clone());
                    }
                    inc(&mut block_counts, db.ptr.block_id)?;
                }
            }
        }
    }
    if nodes.len() != node_counts.len()
        || nodes
            .iter()
            .any(|(id, node)| node_counts.get(id) != Some(&node.refs) || node.refs == 0)
    {
        return Err(corrupt("logical node ownership ledger mismatch"));
    }
    // Verify sparse SHARED_REF table matches every block_id with leaf-edge count >= 2.
    let expected_shared: BTreeMap<u64, u64> = block_counts
        .into_iter()
        .filter(|&(_, count)| count >= 2)
        .collect();
    if shared_refs != expected_shared {
        return Err(corrupt("sparse shared block ownership ledger mismatch"));
    }

    // Cross-check each published namespace against its own Block root.
    let namespace_mode = views["live"].namespace.is_some();
    if namespace_mode != state.namespace_block_size.is_some()
        || state
            .namespace_block_size
            .is_some_and(|size| !managed::valid_namespace_block_size(size))
    {
        return Err(corrupt("invalid namespace block size"));
    }
    let namespace_block_size = state.namespace_block_size.unwrap_or(1);
    let mut tiers = BTreeMap::<crate::types::StorageTier, TierUsage>::new();
    let mut live_tiers = true;
    for view in views.values() {
        if view.namespace.is_some() != namespace_mode {
            return Err(corrupt("mixed namespace and block-only views"));
        }
        if let Some(root) = &view.namespace {
            let inodes = namespace::audit_view(&ns_nodes, root)?;
            if live_tiers {
                live_tiers = false;
                for inode in inodes.values() {
                    let entry = tiers.entry(inode.storage_class).or_default();
                    entry.inodes = entry.inodes.saturating_add(1);
                    entry.logical_bytes = entry.logical_bytes.saturating_add(inode.size);
                }
            }
            let mut pending = view.root.into_iter().collect::<Vec<_>>();
            let mut seen = BTreeSet::new();
            while let Some(ptr) = pending.pop() {
                if !seen.insert(ptr.id) {
                    return Err(corrupt("duplicate Block node within view"));
                }
                match &nodes
                    .get(&ptr.id)
                    .ok_or_else(|| corrupt("missing namespace Block node"))?
                    .body
                {
                    NodeBody::Branch(children) => pending.extend(children),
                    NodeBody::Leaf(entries) => {
                        for (key, db) in entries {
                            let inode = inodes
                                .get(&key.inode)
                                .ok_or_else(|| corrupt("Block mapping has no namespace inode"))?;
                            let len = db.length();
                            if inode.kind != NamespaceKind::File
                                || key.offset % namespace_block_size != 0
                                || len > namespace_block_size
                                || key
                                    .offset
                                    .checked_add(len)
                                    .is_none_or(|end| end > inode.size)
                            {
                                return Err(corrupt("Block mapping outside namespace file"));
                            }
                        }
                    }
                }
            }
        }
    }

    // Collect every physical data extent owned by live/snapshot DataBlocks and
    // pending RetiredExtents, verifying zero overlap and valid encryption epochs.
    let mut owned_extents: Vec<(String, u64, u64)> = Vec::new();
    for db in data_blocks.values() {
        for shard in &db.ptr.shards {
            owned_extents.push((shard.disk_id.clone(), shard.offset, shard.length));
        }
    }
    for record in &retired {
        for &epoch in &record.key_epochs {
            verify_epoch(Some(epoch), record.retired_at)?;
        }
        if let Some(max_pt) = record.plaintext_max_txid {
            verify_epoch(None, max_pt)?;
        }
        for (disk, offset, length) in &record.extents {
            owned_extents.push((disk.clone(), *offset, *length));
        }
    }
    owned_extents.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for pair in owned_extents.windows(2) {
        if pair[0].0 == pair[1].0 && pair[0].1.saturating_add(pair[0].2) > pair[1].1 {
            return Err(corrupt("overlapping owned physical extents"));
        }
    }

    let mut unavailable = None;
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
    if let Some(err) = unavailable {
        return Err(err);
    }
    let (free_extents, free_bytes) = if state.managed {
        super::managed::audit_free(tree, &allocator_records, &owned_extents)?
    } else {
        (0, 0)
    };
    Ok(AuditReport {
        views: views.len(),
        logical_nodes: nodes.len(),
        namespace_nodes: ns_nodes.len(),
        objects: data_blocks.len(),
        retired_edges: queue.len() + ns_queue.len(),
        retired_placements: retired.len(),
        owned_extents: owned_extents.len(),
        free_extents,
        free_bytes,
        tiers,
    })
}
