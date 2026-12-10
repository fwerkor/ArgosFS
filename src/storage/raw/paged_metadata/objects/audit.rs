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

fn expected_placement(
    index: &mut BTreeMap<TypedKey, PlacementOwner>,
    id: u64,
    placement: &Placement,
) -> Result<()> {
    if placement.revision == 0
        || placement.encoding.raw_offset != 0
        || placement.encoding.raw_size == 0
        || ContentDigest::parse(&placement.encoding.raw_sha256).is_err()
        || placement.encoding.shards.is_empty()
    {
        return Err(corrupt("invalid object placement descriptor"));
    }
    let mut slots = BTreeSet::new();
    for shard in &placement.encoding.shards {
        let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
            return Err(corrupt("missing raw placement"));
        };
        if !slots.insert(shard.slot)
            || ContentDigest::parse(&shard.sha256).is_err()
            || extent.disk_id != shard.disk_id
            || extent.length == 0
            || extent.length < shard.size as u64
            || extent.offset.checked_add(extent.length).is_none()
        {
            return Err(corrupt("invalid owned extent"));
        }
        if index
            .insert(
                placement_key(extent)?,
                PlacementOwner {
                    object: id,
                    revision: placement.revision,
                    slot: shard.slot,
                    extent: extent.clone(),
                },
            )
            .is_some()
        {
            return Err(corrupt("duplicate owned physical address"));
        }
    }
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
    // The first epoch's registration transaction is the boundary: a placement
    // written before it can still be plaintext, because the conversion sweep
    // (or a retained recovery root) may not have rewritten it yet. A plaintext
    // placement written at or after it is illegal - every write path encrypts
    // once an epoch is active.
    let plaintext_before = registry.as_ref().and_then(|r| r.registered_txid);
    let verify_epoch = |encoding: &FileBlock, written: u64| -> Result<()> {
        if !state.managed {
            return Ok(());
        }
        match (managed::encoding_epoch(encoding)?, &registry) {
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
    let mut objects = BTreeMap::<u64, Object>::new();
    let mut refs = BTreeMap::<u64, u64>::new();
    let mut views = BTreeMap::<String, View>::new();
    let mut queue = Vec::<RetiredNode>::new();
    let mut ns_nodes = BTreeMap::<u64, namespace::NsNode>::new();
    let mut ns_queue = Vec::<namespace::NsRetired>::new();
    let mut node_ledgers = BTreeMap::<u64, NodeLedger<NodeRef>>::new();
    let mut ns_ledgers = BTreeMap::<u64, NodeLedger<namespace::NsRef>>::new();
    let mut retired = Vec::<RetiredPlacement>::new();
    let mut placement = BTreeMap::<TypedKey, PlacementOwner>::new();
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
            OBJECT => {
                let id = number(suffix)?;
                let object: Object = decode_record(&value)?;
                if object.id != id
                    || object.length != object.placement.encoding.raw_size as u64
                    || object.digest != object.placement.encoding.raw_sha256
                {
                    return Err(corrupt("object immutable identity mismatch"));
                }
                objects.insert(id, object);
                Some(id)
            }
            OBJECT_REF => {
                let id = number(suffix)?;
                refs.insert(id, decode_record(&value)?);
                None
            }
            PLACEMENT => {
                let owner: PlacementOwner = decode_record(&value)?;
                if placement_key(&owner.extent)? != key {
                    return Err(corrupt("placement index mismatch"));
                }
                placement.insert(key, owner);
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
                    b'P' => {
                        let record: RetiredPlacement = decode_record(&value)?;
                        if !valid_id(record.object)
                            || record.retired_at == 0
                            || record.retired_at > tree.txid()
                        {
                            return Err(corrupt("invalid placement retirement"));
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
    // Count incoming edges even if their target has already been expanded.
    // Outgoing ownership is contributed once per distinct immutable node.
    let mut pending = views
        .values()
        .filter_map(|v| v.root)
        .chain(queue.iter().map(|r| r.root))
        .collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    let mut node_counts = BTreeMap::new();
    let mut object_counts = BTreeMap::new();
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
                for (_, mapping) in items {
                    let object = objects
                        .get(&mapping.object)
                        .ok_or_else(|| corrupt("dangling object mapping"))?;
                    if object.length != mapping.length {
                        return Err(corrupt("mapping length disagrees with object"));
                    }
                    inc(&mut object_counts, mapping.object)?;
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
    if refs != object_counts
        || objects.len() != refs.len()
        || refs.values().any(|&count| count == 0)
    {
        return Err(corrupt("logical object ownership ledger mismatch"));
    }
    // Cross-check each published namespace against its own Block root,
    // rather than current placement or another view's inode records.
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
            // Tier accounting describes the writable live namespace, not
            // historical snapshots that share the same inode records.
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
                        for (key, mapping) in entries {
                            let inode = inodes
                                .get(&key.inode)
                                .ok_or_else(|| corrupt("Block mapping has no namespace inode"))?;
                            if inode.kind != NamespaceKind::File
                                || key.offset % namespace_block_size != 0
                                || mapping.length > namespace_block_size
                                || key
                                    .offset
                                    .checked_add(mapping.length)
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
    let mut expected = BTreeMap::new();
    let mut versions = BTreeSet::new();
    for object in objects.values() {
        verify_epoch(&object.placement.encoding, object.placement.written_txid)?;
        versions.insert((object.id, object.placement.revision));
        expected_placement(&mut expected, object.id, &object.placement)?;
    }
    for record in &retired {
        verify_epoch(&record.placement.encoding, record.placement.written_txid)?;
        if !versions.insert((record.object, record.placement.revision)) {
            return Err(corrupt("duplicate placement revision"));
        }
        if objects.get(&record.object).is_some_and(|object| {
            object.placement.revision <= record.placement.revision
                || object.length != record.placement.encoding.raw_size as u64
                || object.digest != record.placement.encoding.raw_sha256
        }) {
            return Err(corrupt("retired placement disagrees with object identity"));
        }
        expected_placement(&mut expected, record.object, &record.placement)?;
    }
    if expected != placement {
        return Err(corrupt("placement ownership index mismatch"));
    }
    let mut previous: Option<&PhysicalExtent> = None;
    for owner in placement.values() {
        let extent = &owner.extent;
        if previous.is_some_and(|old| {
            old.disk_id == extent.disk_id && old.offset.saturating_add(old.length) > extent.offset
        }) {
            return Err(corrupt("overlapping owned physical extents"));
        }
        previous = Some(extent);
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
            // An unreadable member is not evidence of corruption. Preserve
            // the original error (including errno) for the caller, but do
            // not let it mask a verified corruption on another member.
            Err(err) => {
                unavailable.get_or_insert(err);
            }
        }
    }
    if let Some(err) = unavailable {
        return Err(err);
    }
    let (free_extents, free_bytes) = if state.managed {
        super::managed::audit_free(tree, &allocator_records, &placement)?
    } else {
        (0, 0)
    };
    Ok(AuditReport {
        views: views.len(),
        logical_nodes: nodes.len(),
        namespace_nodes: ns_nodes.len(),
        objects: objects.len(),
        retired_edges: queue.len() + ns_queue.len(),
        retired_placements: retired.len(),
        owned_extents: placement.len(),
        free_extents,
        free_bytes,
        tiers,
    })
}
