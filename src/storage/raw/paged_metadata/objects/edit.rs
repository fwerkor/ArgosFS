use super::*;
use crate::storage::raw::paged_metadata::block_tree::metaslab::{
    self, MetaslabCache, SpaceStore as MetaslabStore,
};
use crate::types::PhysicalExtent;

struct EditSpaceStore<'a> {
    tree: &'a TypedMetadata,
    changes: &'a mut TypedChanges,
}

impl MetaslabStore for EditSpaceStore<'_> {
    fn get_raw(&self, key: &TypedKey) -> Result<Option<Vec<u8>>> {
        match self.changes.get(key) {
            Some(value) => Ok(value.clone()),
            None => self.tree.get(key.clone()),
        }
    }
    fn put_raw(&mut self, key: TypedKey, value: Vec<u8>) -> Result<()> {
        self.changes.insert(key, Some(value));
        Ok(())
    }
    fn remove_raw(&mut self, key: TypedKey) {
        self.changes.insert(key, None);
    }
    fn seek_raw(
        &self,
        start: Bound<TypedKey>,
        end: Bound<TypedKey>,
        order: ScanOrder,
    ) -> Result<Option<(TypedKey, Vec<u8>)>> {
        self.tree.seek_with_overlay(
            &ScanWindow {
                start,
                end,
                max_records: 1,
                max_bytes: SCAN_BYTES,
                order,
            },
            self.changes,
        )
    }
}

/// Accumulate refcount changes as typed values. A COW rewrite often adds
/// an edge to a retained child and releases the old edge in the same edit.
/// Only the final net change needs serialization and publication.
pub(super) struct LedgerEdit<P> {
    original_refs: u64,
    ledger: NodeLedger<P>,
}

/// Accumulated retired physical data extents in one edit, coalesced per disk
/// when the edit materializes into compact `RETIRE/E` records.
#[derive(Default)]
struct RetiredDataAcc {
    extents: Vec<(String, u64, u64)>,
    key_epochs: BTreeSet<u64>,
    plaintext_max_txid: Option<u64>,
    blocks: u64,
}

impl RetiredDataAcc {
    fn push(&mut self, db: &DataBlock) {
        for shard in &db.ptr.shards {
            self.extents
                .push((shard.disk_id.clone(), shard.offset, shard.length));
        }
        if db.ptr.key_epoch > 0 {
            self.key_epochs.insert(db.ptr.key_epoch);
        } else {
            self.plaintext_max_txid = Some(
                self.plaintext_max_txid
                    .map_or(db.ptr.birth_txid, |prev| prev.max(db.ptr.birth_txid)),
            );
        }
        self.blocks = self.blocks.saturating_add(1);
    }

    fn is_empty(&self) -> bool {
        self.extents.is_empty()
    }
}

/// The single canonical edit plan is computed before any member-local
/// physical COW plan. IDs and reference deltas are therefore replica-neutral.
pub(super) struct Edit<'a> {
    pub(super) tree: &'a TypedMetadata,
    read_hints: Option<&'a parking_lot::Mutex<namespace::ReadHints>>,
    changes: TypedChanges,
    pub(super) state: Lifecycle,
    original_state: Lifecycle,
    first_id: u64,
    edit_first_id: u64,
    discarded: BTreeSet<TypedKey>,
    verified: super::super::DecodedCache<TypedKey>,
    pub(super) inode_changes: super::super::InodeChanges,
    pub(super) entry_changes: super::super::EntryChanges,
    mapping_changes: super::super::MappingChanges,
    /// Sparse `SHARED_REF` deltas keyed by `DataBlock.ptr.block_id`:
    /// `(original_count_in_tree_or_0_if_new, current_count)`.
    /// Only counts `>= 2` are persisted in `SHARED_REF`; count `1` is implicit.
    block_counts: BTreeMap<u64, (u64, u64)>,
    retired_data: RetiredDataAcc,
    block_ledgers: BTreeMap<TypedKey, LedgerEdit<NodeRef>>,
    pub(super) namespace_ledgers: BTreeMap<TypedKey, LedgerEdit<namespace::NsRef>>,
    space_metaslabs: MetaslabCache,
}

impl<'a> Edit<'a> {
    pub(super) fn new(tree: &'a TypedMetadata) -> Result<Self> {
        let state: Lifecycle = tree.cached_verified(lifecycle_key(), decode_record)?;
        let first_id = if tree.has_pending() {
            let durable: Lifecycle = decode_record(
                &tree
                    .get_durable(lifecycle_key())?
                    .ok_or_else(|| corrupt("missing durable lifecycle"))?,
            )?;
            durable.next_id
        } else {
            state.next_id
        };
        Ok(Self {
            tree,
            read_hints: None,
            changes: TypedChanges::new(),
            original_state: state,
            first_id,
            edit_first_id: state.next_id,
            discarded: BTreeSet::new(),
            verified: Default::default(),
            inode_changes: Default::default(),
            entry_changes: Default::default(),
            mapping_changes: Default::default(),
            block_counts: BTreeMap::new(),
            retired_data: RetiredDataAcc::default(),
            block_ledgers: BTreeMap::new(),
            namespace_ledgers: BTreeMap::new(),
            space_metaslabs: MetaslabCache::default(),
            state,
        })
    }
    pub(super) fn with_read_hints(
        mut self,
        hints: &'a parking_lot::Mutex<namespace::ReadHints>,
    ) -> Self {
        self.read_hints = Some(hints);
        self
    }

    pub(super) fn read_hints(&self) -> Option<&parking_lot::Mutex<namespace::ReadHints>> {
        if self.tree.runtime_cache
            && !self.tree.fenced
            && self.changes.is_empty()
            && self.namespace_ledgers.is_empty()
        {
            self.read_hints
        } else {
            None
        }
    }

    pub(super) fn get<T: DeserializeOwned>(&self, key: TypedKey) -> Result<Option<T>> {
        match self.changes.get(&key) {
            Some(value) => value.as_deref().map(decode_record).transpose(),
            None => read(self.tree, key),
        }
    }
    /// Merge a bounded point/range seek with the dirty overlay. Deleted
    /// underlying keys are skipped; at most the overlay's changed keys
    /// can force additional seeks. This avoids whole free-tree scans.
    #[allow(dead_code)]
    pub(super) fn seek(
        &self,
        start: Bound<TypedKey>,
        end: Bound<TypedKey>,
        order: ScanOrder,
    ) -> Result<Option<(TypedKey, Vec<u8>)>> {
        self.tree.seek_with_overlay(
            &ScanWindow {
                start,
                end,
                max_records: 1,
                max_bytes: SCAN_BYTES,
                order,
            },
            &self.changes,
        )
    }

    pub(super) fn has_local_change(&self, key: &TypedKey) -> bool {
        self.changes.contains_key(key)
    }
    pub(super) fn require<T: DeserializeOwned>(&self, key: TypedKey) -> Result<T> {
        self.get(key)?
            .ok_or_else(|| corrupt("missing logical edit record"))
    }
    pub(super) fn put(&mut self, key: TypedKey, value: &impl Serialize) -> Result<()> {
        let bytes = encode_edit_record(&key, value)?;
        self.verified.remove(&key);
        self.discarded.remove(&key);
        self.changes.insert(key, Some(bytes));
        Ok(())
    }
    pub(super) fn remove(&mut self, key: TypedKey) {
        self.block_ledgers.remove(&key);
        self.namespace_ledgers.remove(&key);
        self.verified.remove(&key);
        self.changes.insert(key, None);
    }
    pub(super) fn is_new_id(&self, id: u64) -> bool {
        id >= self.first_id && id < self.state.next_id
    }
    pub(super) fn discard_new(&mut self, key: TypedKey, id: u64) -> Result<()> {
        if !self.is_new_id(id) {
            return Err(corrupt("discard of a certified node"));
        }
        self.block_ledgers.remove(&key);
        self.namespace_ledgers.remove(&key);
        self.verified.remove(&key);
        let local = self.changes.remove(&key);
        if id >= self.edit_first_id {
            if matches!(local, Some(Some(_))) && !self.tree.pending.contains_key(&key) {
                return Ok(());
            }
        } else if !matches!(local, Some(None))
            && matches!(self.tree.pending.get(&key), Some(Some(_)))
        {
            self.changes.insert(key.clone(), None);
            self.discarded.insert(key);
            return Ok(());
        }
        Err(corrupt("unpublished node is absent from edit overlay"))
    }
    pub(super) fn id(&mut self) -> Result<u64> {
        let id = self.state.next_id;
        self.state.next_id = id
            .checked_add(1)
            .ok_or_else(|| corrupt("logical ID exhausted"))?;
        Ok(id)
    }

    /// Declare a newly allocated `DataBlock` (`ptr.block_id`) with 0 initial
    /// references before inserting it into a leaf or pending mapping.
    pub(super) fn register_new_data_block(&mut self, block_id: u64) {
        self.block_counts.entry(block_id).or_insert((0, 0));
    }

    /// Current leaf-edge reference count for `block_id`.
    /// Absent in `SHARED_REF` means implicit count `1` for any existing block.
    pub(super) fn data_ref_count(&self, block_id: u64) -> Result<u64> {
        if let Some(&(_, count)) = self.block_counts.get(&block_id) {
            return Ok(count);
        }
        let key = id_key(SHARED_REF, block_id);
        if let Some(count) = self.local_verified::<u64>(&key)? {
            return Ok(count);
        }
        if self.has_local_change(&key) {
            return Ok(self.get::<u64>(key)?.unwrap_or(1));
        }
        Ok(read::<u64>(self.tree, key)?.unwrap_or(1))
    }

    fn change_data_count(&mut self, block_id: u64, current: u64, next: u64) {
        self.block_counts
            .entry(block_id)
            .and_modify(|v| v.1 = next)
            .or_insert((current, next));
    }

    pub(super) fn put_cached<T: Clone + Send + Sync + Serialize + 'static>(
        &mut self,
        key: TypedKey,
        value: T,
    ) -> Result<()> {
        let bytes = encode_edit_record(&key, &value)?;
        self.put_verified(key, bytes, value);
        Ok(())
    }

    fn flush_retired_data(&mut self) -> Result<()> {
        let acc = std::mem::take(&mut self.retired_data);
        if acc.is_empty() {
            return Ok(());
        }
        let retired_at = self
            .tree
            .staging_txid()
            .checked_add(1)
            .ok_or_else(|| corrupt("extent retirement epoch exhausted"))?;
        let merged = coalesce_extents(acc.extents)?;
        let key_epochs: Vec<u64> = acc.key_epochs.into_iter().collect();
        let total_chunks = merged.len().div_ceil(RETIRED_EXTENTS_CHUNK_SPANS);
        for (idx, chunk) in merged.chunks(RETIRED_EXTENTS_CHUNK_SPANS).enumerate() {
            let id = self.id()?;
            // Preserve exact logical block count on the first chunk; additional
            // chunks carry at least 1 so validate_structure holds.
            let blocks = if idx == 0 {
                acc.blocks.saturating_sub((total_chunks - 1) as u64).max(1)
            } else {
                1
            };
            let record = RetiredExtents {
                retired_at,
                key_epochs: key_epochs.clone(),
                plaintext_max_txid: acc.plaintext_max_txid,
                extents: chunk.to_vec(),
                blocks,
            };
            record.validate_structure()?;
            self.put(retirement_key(b'E', id), &record)?;
        }
        Ok(())
    }

    fn materialize_ledgers(&mut self) -> Result<()> {
        for (block_id, (original, count)) in std::mem::take(&mut self.block_counts) {
            let key = id_key(SHARED_REF, block_id);
            if count >= 2 {
                if original != count {
                    self.put_cached(key, count)?;
                }
            } else if original >= 2 {
                // Count dropped back to 1 (implicit) or 0 (retired): remove
                // sparse entry so unshared blocks store zero refcount records.
                self.remove(key);
            }
        }
        for (key, edit) in std::mem::take(&mut self.block_ledgers) {
            if edit.original_refs != edit.ledger.refs {
                self.put_ledger(key, edit.ledger)?;
            }
        }
        for (key, edit) in std::mem::take(&mut self.namespace_ledgers) {
            if edit.original_refs != edit.ledger.refs {
                self.put_ledger(key, edit.ledger)?;
            }
        }
        self.flush_retired_data()?;
        Ok(())
    }

    pub(super) fn load_ledger<P: Clone + Send + Sync + DeserializeOwned + 'static>(
        &self,
        key: TypedKey,
        staged: &BTreeMap<TypedKey, LedgerEdit<P>>,
    ) -> Result<NodeLedger<P>> {
        if let Some(edit) = staged.get(&key) {
            return Ok(edit.ledger.clone());
        }
        if let Some(ledger) = self.local_verified(&key)? {
            return Ok(ledger);
        }
        if self.has_local_change(&key) {
            return self.require(key);
        }
        self.tree.cached_verified(key, decode_record)
    }

    pub(super) fn change_ledger<P>(
        staged: &mut BTreeMap<TypedKey, LedgerEdit<P>>,
        key: TypedKey,
        mut ledger: NodeLedger<P>,
        refs: u64,
    ) {
        let original_refs = staged
            .get(&key)
            .map_or(ledger.refs, |edit| edit.original_refs);
        ledger.refs = refs;
        staged.insert(
            key,
            LedgerEdit {
                original_refs,
                ledger,
            },
        );
    }

    pub(super) fn put_ledger<P: Clone + Send + Sync + Serialize + 'static>(
        &mut self,
        key: TypedKey,
        ledger: NodeLedger<P>,
    ) -> Result<()> {
        let bytes = encode_binary_record(&ledger)?;
        self.put_verified(key, bytes, ledger);
        Ok(())
    }

    pub(super) fn space_allocate(
        &mut self,
        region: &DataRegion,
        requested: u64,
        generation: u64,
    ) -> Result<PhysicalExtent> {
        let tree = self.tree;
        let changes = &mut self.changes;
        let cache = &mut self.space_metaslabs;
        let mut store = EditSpaceStore { tree, changes };
        metaslab::allocate_extent(
            &mut store, cache, region, requested, generation, false, true,
        )
    }

    pub(super) fn space_release_span(
        &mut self,
        region: &DataRegion,
        offset: u64,
        length: u64,
    ) -> Result<()> {
        let tree = self.tree;
        let changes = &mut self.changes;
        let cache = &mut self.space_metaslabs;
        let mut store = EditSpaceStore { tree, changes };
        metaslab::release_span(&mut store, cache, region, offset, length)
    }

    fn flush_space_metaslabs(&mut self) -> Result<()> {
        let tree = self.tree;
        let changes = &mut self.changes;
        let cache = &mut self.space_metaslabs;
        let mut store = EditSpaceStore { tree, changes };
        cache.flush(&mut store)
    }

    pub(super) fn finish(mut self) -> Result<TypedChanges> {
        if !self.inode_changes.is_empty()
            || !self.tree.pending_inodes.is_empty()
            || !self.entry_changes.is_empty()
            || !self.tree.pending_entries.is_empty()
            || !self.mapping_changes.is_empty()
            || !self.tree.pending_mappings.is_empty()
        {
            return Err(corrupt("direct commit with unmaterialized inode workset"));
        }
        self.flush_space_metaslabs()?;
        self.materialize_ledgers()?;
        let state = self.state;
        if state != self.original_state {
            self.put_cached(lifecycle_key(), state)?;
        }
        Ok(self.changes)
    }
    pub(super) fn finish_foreground(mut self) -> Result<super::super::ForegroundChanges<TypedKey>> {
        self.flush_space_metaslabs()?;
        self.materialize_ledgers()?;
        let state = self.state;
        if state != self.original_state {
            self.put_cached(lifecycle_key(), state)?;
        }
        Ok(super::super::ForegroundChanges {
            reclaim: false,
            changes: self.changes,
            discarded: self.discarded,
            verified: self.verified,
            inodes: self.inode_changes,
            entries: self.entry_changes,
            mappings: self.mapping_changes,
            materialize_inodes: Some(super::materialize_inodes),
        })
    }

    pub(super) fn put_verified<T: Clone + Send + Sync + 'static>(
        &mut self,
        key: TypedKey,
        bytes: Vec<u8>,
        value: T,
    ) {
        self.discarded.remove(&key);
        self.verified.remember(key.clone(), &bytes, value);
        self.changes.insert(key, Some(bytes));
    }

    pub(super) fn local_verified<T: Clone + Send + Sync + 'static>(
        &self,
        key: &TypedKey,
    ) -> Result<Option<T>> {
        self.verified.get(key)
    }

    pub(super) fn view(&self, name: &str) -> Result<View> {
        let key = view_key(name)?;
        if let Some(view) = self.local_verified(&key)? {
            return Ok(view);
        }
        let value = if self.has_local_change(&key) {
            self.get(key)?
        } else {
            self.tree.cached_record(key, decode_record)?
        };
        value.ok_or_else(|| ArgosError::NotFound(name.into()))
    }
    fn node_ledger(&self, ptr: NodeRef) -> Result<NodeLedger<NodeRef>> {
        let ledger = self.load_ledger(id_key(NODE_REF, ptr.id), &self.block_ledgers)?;
        if ledger.pointer != ptr {
            return Err(corrupt("logical node ledger identity mismatch"));
        }
        Ok(ledger)
    }
    fn node_body(&self, ptr: NodeRef) -> Result<Node> {
        let key = id_key(NODE, ptr.id);
        let (actual, node) = if let Some(verified) = self.local_verified(&key)? {
            verified
        } else if self.changes.contains_key(&key) {
            let node: Node = self.require(key)?;
            (node.body.descriptor(ptr.id)?, node)
        } else {
            cached_block_body(self.tree, ptr.id)?
        };
        if actual != ptr {
            return Err(corrupt("logical node descriptor mismatch"));
        }
        Ok(node)
    }

    fn node(&self, ptr: NodeRef) -> Result<Node> {
        let ledger = self.node_ledger(ptr)?;
        let mut node = self.node_body(ptr)?;
        node.refs = ledger.refs;
        Ok(node)
    }
    pub(super) fn add_node_ref(&mut self, ptr: NodeRef) -> Result<()> {
        let ledger = self.node_ledger(ptr)?;
        let refs = ledger
            .refs
            .checked_add(1)
            .ok_or_else(|| corrupt("logical node count overflow"))?;
        Self::change_ledger(
            &mut self.block_ledgers,
            id_key(NODE_REF, ptr.id),
            ledger,
            refs,
        );
        Ok(())
    }
    fn add_data_ref(&mut self, db: &DataBlock) -> Result<()> {
        db.validate()?;
        let count = self.data_ref_count(db.ptr.block_id)?;
        let next = count
            .checked_add(1)
            .ok_or_else(|| corrupt("data block refcount overflow"))?;
        self.change_data_count(db.ptr.block_id, count, next);
        Ok(())
    }
    fn release_data_ref(&mut self, db: &DataBlock) -> Result<()> {
        let count = self.data_ref_count(db.ptr.block_id)?;
        let next = count
            .checked_sub(1)
            .ok_or_else(|| corrupt("data block refcount underflow"))?;
        self.change_data_count(db.ptr.block_id, count, next);
        if next == 0 {
            self.retired_data.push(db);
        }
        Ok(())
    }
    fn create_node(&mut self, body: NodeBody) -> Result<NodeRef> {
        self.create_node_transferring(body, &[], None)
    }

    /// Reuse edges and, optionally, the ID of an exclusive unpublished
    /// node. Only update_mappings_batch may transfer an existing edge.
    fn create_node_transferring(
        &mut self,
        body: NodeBody,
        transferred: &[bool],
        reuse: Option<u64>,
    ) -> Result<NodeRef> {
        let id = if let Some(id) = reuse {
            if !self.is_new_id(id) {
                return Err(corrupt("cannot replace certified block node"));
            }
            self.block_ledgers.remove(&id_key(NODE_REF, id));
            id
        } else {
            self.id()?
        };
        let bytes = canonical_binary(&body)?;
        let ptr = body.descriptor_from_canonical(id, &bytes)?;
        let len = match &body {
            NodeBody::Leaf(entries) => entries.len(),
            NodeBody::Branch(children) => children.len(),
        };
        if !transferred.is_empty() && transferred.len() != len {
            return Err(corrupt("block transfer mask mismatch"));
        }
        match &body {
            NodeBody::Leaf(entries) => {
                for (i, (_, db)) in entries.iter().enumerate() {
                    if !transferred.get(i).copied().unwrap_or(false) {
                        self.add_data_ref(db)?;
                    }
                }
            }
            NodeBody::Branch(children) => {
                for (i, child) in children.iter().enumerate() {
                    if !transferred.get(i).copied().unwrap_or(false) {
                        self.add_node_ref(*child)?;
                    }
                }
            }
        }
        let record = encode_binary_payload(bytes)?;
        let node = Node { body, refs: 0 };
        self.put_verified(id_key(NODE, id), record, (ptr, node));
        self.put_ledger(
            id_key(NODE_REF, id),
            NodeLedger {
                pointer: ptr,
                refs: 0,
            },
        )?;
        Ok(ptr)
    }
    fn create_leaf_parts(
        &mut self,
        mut entries: Vec<(BlockKey, DataBlock)>,
    ) -> Result<Vec<NodeRef>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let right = if entries.len() > FANOUT {
            Some(entries.split_off(entries.len() / 2))
        } else {
            None
        };
        let mut nodes = vec![self.create_node(NodeBody::Leaf(entries))?];
        if let Some(right) = right {
            nodes.push(self.create_node(NodeBody::Leaf(right))?);
        }
        Ok(nodes)
    }
    fn create_branch_parts(&mut self, mut children: Vec<NodeRef>) -> Result<Vec<NodeRef>> {
        if children.is_empty() {
            return Ok(Vec::new());
        }
        let right = if children.len() > FANOUT {
            Some(children.split_off(children.len() / 2))
        } else {
            None
        };
        let mut nodes = vec![self.create_node(NodeBody::Branch(children))?];
        if let Some(right) = right {
            nodes.push(self.create_node(NodeBody::Branch(right))?);
        }
        Ok(nodes)
    }
    fn update(
        &mut self,
        root: NodeRef,
        key: BlockKey,
        mapping: Option<DataBlock>,
    ) -> Result<Vec<NodeRef>> {
        let node = self.node(root)?;
        if node.refs == 0 {
            return Err(corrupt("unowned logical block root"));
        }
        match node.body {
            NodeBody::Leaf(mut entries) => {
                match (entries.binary_search_by_key(&key, |(k, _)| *k), mapping) {
                    (Ok(i), Some(value)) if entries[i].1 == value => return Ok(vec![root]),
                    (Ok(i), Some(value)) => entries[i].1 = value,
                    (Ok(i), None) => {
                        entries.remove(i);
                    }
                    (Err(i), Some(value)) => entries.insert(i, (key, value)),
                    (Err(_), None) => return Ok(vec![root]),
                }
                self.create_leaf_parts(entries)
            }
            NodeBody::Branch(mut children) => {
                let index = children
                    .partition_point(|child| child.max < key)
                    .min(children.len() - 1);
                let child = children[index];
                if mapping.is_none() && (key < child.min || key > child.max) {
                    return Ok(vec![root]);
                }
                let changed = self.update(child, key, mapping)?;
                if changed.as_slice() == [child] {
                    return Ok(vec![root]);
                }
                children.splice(index..index + 1, changed);
                self.create_branch_parts(children)
            }
        }
    }
    /// Strict predecessor/successor, skipping the mapping being replaced.
    fn neighbor(
        &self,
        root: NodeRef,
        key: BlockKey,
        before: bool,
    ) -> Result<Option<(BlockKey, DataBlock)>> {
        let node = self.node(root)?;
        match node.body {
            NodeBody::Leaf(items) => Ok(if before {
                items.into_iter().rev().find(|(k, _)| *k < key)
            } else {
                items.into_iter().find(|(k, _)| *k > key)
            }),
            NodeBody::Branch(children) => {
                if before {
                    for child in children.into_iter().rev().filter(|child| child.min < key) {
                        if let Some(found) = self.neighbor(child, key, before)? {
                            return Ok(Some(found));
                        }
                    }
                } else {
                    for child in children.into_iter().filter(|child| child.max > key) {
                        if let Some(found) = self.neighbor(child, key, before)? {
                            return Ok(Some(found));
                        }
                    }
                }
                Ok(None)
            }
        }
    }
    fn remove_range(
        &mut self,
        root: NodeRef,
        lower: BlockKey,
        upper: BlockKey,
    ) -> Result<Vec<NodeRef>> {
        if root.max < lower || root.min > upper {
            return Ok(vec![root]);
        }
        if root.min >= lower && root.max <= upper {
            return Ok(Vec::new());
        }
        let node = self.node(root)?;
        if node.refs == 0 {
            return Err(corrupt("unowned range root"));
        }
        match node.body {
            NodeBody::Leaf(mut entries) => {
                let before = entries.len();
                entries.retain(|(key, _)| *key < lower || *key > upper);
                if before == entries.len() {
                    return Ok(vec![root]);
                }
                self.create_leaf_parts(entries)
            }
            NodeBody::Branch(children) => {
                let mut next = Vec::new();
                for child in &children {
                    next.extend(self.remove_range(*child, lower, upper)?);
                }
                if children == next {
                    return Ok(vec![root]);
                }
                self.create_branch_parts(next)
            }
        }
    }

    pub(super) fn remove_inode_blocks(
        &mut self,
        name: &str,
        inode: u64,
        offset: u64,
    ) -> Result<()> {
        self.remove_inode_block_range(name, inode, offset, u64::MAX)
    }
    pub(super) fn remove_inode_block_range(
        &mut self,
        name: &str,
        inode: u64,
        lower: u64,
        upper: u64,
    ) -> Result<()> {
        if lower > upper {
            return Ok(());
        }
        self.materialize_mappings(name)?;
        let mut view = self.view(name)?;
        if !view.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        let Some(old) = view.root else {
            return Ok(());
        };
        let roots = self.remove_range(
            old,
            BlockKey {
                inode,
                offset: lower,
            },
            BlockKey {
                inode,
                offset: upper,
            },
        )?;
        let next = match roots.as_slice() {
            [] => None,
            [root] => Some(*root),
            _ => Some(self.create_node(NodeBody::Branch(roots))?),
        };
        if next == view.root {
            return Ok(());
        }
        if let Some(root) = next {
            self.add_node_ref(root)?;
        }
        self.retire_node(old)?;
        view.root = next;
        self.put_cached(view_key(name)?, view)
    }

    /// Insert disjoint replacements into each affected logical block node once.
    fn update_mappings_batch(
        &mut self,
        root: NodeRef,
        updates: &[(BlockKey, DataBlock)],
        may_consume: bool,
    ) -> Result<(Vec<NodeRef>, bool)> {
        if updates.is_empty() {
            return Ok((vec![root], false));
        }
        let node = self.node(root)?;
        if node.refs == 0 {
            return Err(corrupt("unowned logical block root"));
        }
        let consume = may_consume && self.is_new_id(root.id) && node.refs == 1;
        let roots = match node.body {
            NodeBody::Leaf(entries) => {
                let mut old = entries.into_iter().peekable();
                let mut new = updates.iter().peekable();
                let mut output = Vec::with_capacity(old.len() + new.len());
                let mut released = Vec::new();
                while let (Some((left, _)), Some((right, _))) = (old.peek(), new.peek()) {
                    match left.cmp(right) {
                        std::cmp::Ordering::Less => output.push((old.next().unwrap(), consume)),
                        std::cmp::Ordering::Greater => {
                            output.push((new.next().unwrap().clone(), false))
                        }
                        std::cmp::Ordering::Equal => {
                            let previous = old.next().unwrap();
                            let replacement = new.next().unwrap().clone();
                            let same = consume && previous == replacement;
                            if consume && !same {
                                released.push(previous.1);
                            }
                            output.push((replacement, same));
                        }
                    }
                }
                output.extend(old.map(|entry| (entry, consume)));
                output.extend(new.map(|entry| (entry.clone(), false)));
                let mut roots = Vec::new();
                let mut output = output.into_iter();
                while output.len() != 0 {
                    let (entries, mask): (Vec<_>, Vec<_>) = output.by_ref().take(FANOUT).unzip();
                    let reuse = (consume && roots.is_empty()).then_some(root.id);
                    roots.push(self.create_node_transferring(
                        NodeBody::Leaf(entries),
                        &mask,
                        reuse,
                    )?);
                }
                for db in released {
                    self.release_data_ref(&db)?;
                }
                roots
            }
            NodeBody::Branch(children) => {
                let mut output = Vec::new();
                let mut released = Vec::new();
                let mut remaining = updates;
                let count = children.len();
                for (i, child) in children.into_iter().enumerate() {
                    let n = if i + 1 == count {
                        remaining.len()
                    } else {
                        remaining.partition_point(|(key, _)| *key <= child.max)
                    };
                    if n == 0 {
                        output.push((child, consume));
                    } else {
                        let (next, consumed) =
                            self.update_mappings_batch(child, &remaining[..n], consume)?;
                        if consume && !consumed {
                            released.push(child);
                        }
                        output.extend(next.into_iter().map(|ptr| (ptr, false)));
                    }
                    remaining = &remaining[n..];
                }
                let mut roots = Vec::new();
                let mut output = output.into_iter();
                while output.len() != 0 {
                    let (children, mask): (Vec<_>, Vec<_>) = output.by_ref().take(FANOUT).unzip();
                    let reuse = (consume && roots.is_empty()).then_some(root.id);
                    roots.push(self.create_node_transferring(
                        NodeBody::Branch(children),
                        &mask,
                        reuse,
                    )?);
                }
                for child in released {
                    self.release_node(child)?;
                }
                roots
            }
        };
        Ok((roots, consume))
    }

    pub(super) fn stage_append_mappings(
        &mut self,
        view: &str,
        updates: BTreeMap<BlockKey, DataBlock>,
    ) -> Result<()> {
        if !self.tree.deferred() {
            return self.replace_mappings_batch(view, updates);
        }
        if !self.view(view)?.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        for (key, db) in updates {
            let staged = (view.to_owned(), key);
            if self.mapping_changes.contains_key(&staged)
                || self.tree.pending_mappings.contains_key(&staged)
            {
                return Err(corrupt("duplicate staged append mapping"));
            }
            self.add_data_ref(&db)?;
            self.mapping_changes.insert(staged, Some(db));
        }
        Ok(())
    }

    pub(super) fn materialize_mappings(&mut self, view: &str) -> Result<()> {
        if self.tree.pending_mappings.is_empty() && self.mapping_changes.is_empty() {
            return Ok(());
        }
        let mut updates = BTreeMap::new();
        for ((v, key), db) in &self.tree.pending_mappings {
            if v == view && !self.mapping_changes.contains_key(&(v.clone(), *key)) {
                updates.insert(*key, db.clone());
            }
        }
        for ((v, key), db) in &self.mapping_changes {
            if v == view {
                if let Some(db) = db {
                    updates.insert(*key, db.clone());
                }
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        self.replace_mappings_canonical(view, updates.clone())?;
        for (key, db) in updates {
            self.release_data_ref(&db)?;
            self.mapping_changes.insert((view.to_owned(), key), None);
        }
        Ok(())
    }

    pub(super) fn replace_mappings_batch(
        &mut self,
        view: &str,
        updates: BTreeMap<BlockKey, DataBlock>,
    ) -> Result<()> {
        self.materialize_mappings(view)?;
        self.replace_mappings_canonical(view, updates)
    }

    fn replace_mappings_canonical(
        &mut self,
        name: &str,
        updates: BTreeMap<BlockKey, DataBlock>,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut view = self.view(name)?;
        if !view.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        let updates = updates.into_iter().collect::<Vec<_>>();
        let (mut roots, consumed) = match view.root {
            Some(root) => self.update_mappings_batch(root, &updates, true)?,
            None => (
                updates
                    .chunks(FANOUT)
                    .map(|part| self.create_node(NodeBody::Leaf(part.to_vec())))
                    .collect::<Result<Vec<_>>>()?,
                false,
            ),
        };
        while roots.len() > 1 {
            roots = roots
                .chunks(FANOUT)
                .map(|part| self.create_node(NodeBody::Branch(part.to_vec())))
                .collect::<Result<Vec<_>>>()?;
        }
        let root = roots
            .pop()
            .ok_or_else(|| corrupt("missing batch block root"))?;
        self.add_node_ref(root)?;
        if !consumed {
            if let Some(old) = view.root {
                self.retire_node(old)?;
            }
        }
        view.root = Some(root);
        self.put_cached(view_key(name)?, view)
    }

    pub(super) fn replace_mapping(
        &mut self,
        name: &str,
        key: BlockKey,
        mapping: Option<DataBlock>,
    ) -> Result<()> {
        self.materialize_mappings(name)?;
        let mut view = self.view(name)?;
        if !view.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        if key.inode == 0 {
            return Err(invalid("zero inode ID"));
        }
        if let Some(ref db) = mapping {
            db.validate()?;
            let len = db.length();
            let end = key
                .offset
                .checked_add(len)
                .filter(|_| len != 0)
                .ok_or_else(|| invalid("invalid block mapping length"))?;
            if let Some(root) = view.root {
                if let Some((prior, other)) = self.neighbor(root, key, true)? {
                    if prior.inode == key.inode
                        && prior
                            .offset
                            .checked_add(other.length())
                            .is_none_or(|end| end > key.offset)
                    {
                        return Err(invalid("overlapping logical block mapping"));
                    }
                }
                if let Some((next, _)) = self.neighbor(root, key, false)? {
                    if next.inode == key.inode && next.offset < end {
                        return Err(invalid("overlapping logical block mapping"));
                    }
                }
            }
        }
        let roots = match (view.root, mapping) {
            (Some(root), mapping) => self.update(root, key, mapping)?,
            (None, Some(mapping)) => self.create_leaf_parts(vec![(key, mapping)])?,
            (None, None) => return Ok(()),
        };
        let next = match roots.as_slice() {
            [] => None,
            [root] => Some(*root),
            _ => Some(self.create_node(NodeBody::Branch(roots))?),
        };
        if next == view.root {
            return Ok(());
        }
        if let Some(root) = next {
            self.add_node_ref(root)?;
        }
        if let Some(old) = view.root {
            self.retire_node(old)?;
        }
        view.root = next;
        self.put_cached(view_key(name)?, view)
    }

    /// COW-rewrite every `NodeBody::Leaf` across all views (and any pending
    /// `RETIRE/N` roots) that contains any `old_block_id` in `replacements`,
    /// replacing it with the new `DataBlock` (`BlockPtr`). Shared subtrees
    /// across views remain shared via memoization, `view_digest` is preserved
    /// bit-for-bit, and replaced old extents enter `retired_data` immediately.
    pub(super) fn rewrite_data_blocks(
        &mut self,
        replacements: &BTreeMap<u64, DataBlock>,
    ) -> Result<usize> {
        if replacements.is_empty() {
            return Ok(0);
        }
        let mut min_obj = u64::MAX;
        let mut max_obj = 0u64;
        for new_db in replacements.values() {
            new_db.validate()?;
            self.register_new_data_block(new_db.ptr.block_id);
            min_obj = min_obj.min(new_db.object);
            max_obj = max_obj.max(new_db.object);
        }

        let mut memo = BTreeMap::<u64, NodeRef>::new();
        let mut replaced_count = 0usize;
        let mut old_roots = Vec::<NodeRef>::new();

        // Collect all view keys from tree.
        let mut view_records = Vec::new();
        let mut after: Option<TypedKey> = None;
        loop {
            let mut window = prefix_window(key(VIEW, b""), 256);
            if let Some(after) = after {
                window.start = Bound::Excluded(after);
            }
            let page = self.tree.scan(&window)?;
            for (k, _) in &page.records {
                if k.as_bytes().len() <= 2 {
                    continue;
                }
                let name = std::str::from_utf8(&k.as_bytes()[2..])
                    .map_err(|_| corrupt("invalid view name"))?
                    .to_string();
                let view = self.view(&name)?;
                view_records.push((name, view));
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after = Some(last);
            if !page.more {
                break;
            }
        }

        for (name, mut view) in view_records {
            let Some(old_root) = view.root else {
                continue;
            };
            if old_root.max_object < min_obj || old_root.min_object > max_obj {
                continue;
            }
            let new_root = self.rewrite_node_for_blocks(
                old_root,
                replacements,
                min_obj,
                max_obj,
                &mut memo,
                &mut replaced_count,
            )?;
            if new_root != old_root {
                self.add_node_ref(new_root)?;
                old_roots.push(old_root);
                view.root = Some(new_root);
                self.put_cached(view_key(&name)?, view)?;
            }
        }

        // Also update any pending `RETIRE/N` roots that reference the replaced
        // `old_block_id`s so `old_block_id` drops to 0 refs in this commit.
        let mut after_ret: Option<TypedKey> = None;
        loop {
            let mut window = prefix_window(key(RETIRE, b"N"), 256);
            if let Some(after) = after_ret {
                window.start = Bound::Excluded(after);
            }
            let page = self.tree.scan(&window)?;
            for (k, v) in &page.records {
                if self.has_local_change(k) {
                    continue;
                }
                let mut rec: RetiredNode = decode_record(v)?;
                if rec.root.max_object < min_obj || rec.root.min_object > max_obj {
                    continue;
                }
                let new_root = self.rewrite_node_for_blocks(
                    rec.root,
                    replacements,
                    min_obj,
                    max_obj,
                    &mut memo,
                    &mut replaced_count,
                )?;
                if new_root != rec.root {
                    self.add_node_ref(new_root)?;
                    old_roots.push(rec.root);
                    rec.root = new_root;
                    self.put(k.clone(), &rec)?;
                }
            }
            let Some(last) = page.records.last().map(|(k, _)| k.clone()) else {
                break;
            };
            after_ret = Some(last);
            if !page.more {
                break;
            }
        }

        // Immediately release replaced root paths (the underlying KV store is
        // COW so recovery root T remains intact, and replaced physical extents
        // enter `RetiredExtents` with `retired_at = txid + 1`).
        for old_root in old_roots {
            let mut unlimited = usize::MAX;
            self.release_node_bounded(old_root, &mut unlimited)?;
        }

        Ok(replaced_count)
    }

    fn rewrite_node_for_blocks(
        &mut self,
        ptr: NodeRef,
        replacements: &BTreeMap<u64, DataBlock>,
        min_obj: u64,
        max_obj: u64,
        memo: &mut BTreeMap<u64, NodeRef>,
        replaced_count: &mut usize,
    ) -> Result<NodeRef> {
        if let Some(&mapped) = memo.get(&ptr.id) {
            return Ok(mapped);
        }
        if ptr.max_object < min_obj || ptr.min_object > max_obj {
            return Ok(ptr);
        }
        let node = self.node(ptr)?;
        if node.refs == 0 {
            return Err(corrupt("unowned logical block node during rewrite"));
        }
        let next = match node.body {
            NodeBody::Leaf(mut items) => {
                let mut changed = false;
                for (_, db) in &mut items {
                    if let Some(new_db) = replacements.get(&db.ptr.block_id) {
                        if db.object != new_db.object
                            || db.length() != new_db.length()
                            || db.ptr.digest_alg != new_db.ptr.digest_alg
                            || db.ptr.logical_digest != new_db.ptr.logical_digest
                        {
                            return Err(invalid("relocation changes immutable block content"));
                        }
                        *db = new_db.clone();
                        changed = true;
                        *replaced_count += 1;
                    }
                }
                if !changed {
                    ptr
                } else {
                    self.create_node(NodeBody::Leaf(items))?
                }
            }
            NodeBody::Branch(mut children) => {
                let mut changed = false;
                for child in &mut children {
                    let updated = self.rewrite_node_for_blocks(
                        *child,
                        replacements,
                        min_obj,
                        max_obj,
                        memo,
                        replaced_count,
                    )?;
                    if updated != *child {
                        *child = updated;
                        changed = true;
                    }
                }
                if !changed {
                    ptr
                } else {
                    self.create_node(NodeBody::Branch(children))?
                }
            }
        };
        memo.insert(ptr.id, next);
        Ok(next)
    }

    pub(super) fn retire_node(&mut self, root: NodeRef) -> Result<()> {
        self.retire_node_at(root, 2)
    }

    fn retire_node_at(&mut self, root: NodeRef, delay: u64) -> Result<()> {
        if self.is_new_id(root.id) {
            return self.release_node(root);
        }
        let id = self.id()?;
        let eligible_after = self
            .tree
            .staging_txid()
            .checked_add(delay)
            .ok_or_else(|| corrupt("retirement epoch exhausted"))?;
        self.put(
            retirement_key(b'N', id),
            &RetiredNode {
                root,
                eligible_after,
            },
        )
    }

    pub(super) fn release_node(&mut self, ptr: NodeRef) -> Result<()> {
        self.release_node_inner(ptr, &mut 0, false)
    }

    pub(super) fn release_node_bounded(&mut self, ptr: NodeRef, budget: &mut usize) -> Result<()> {
        self.release_node_inner(ptr, budget, false)
    }

    /// Release a node whose parent already passed the `eligible_after` barrier
    /// (unreachable from both recovery roots). Any children deferred past
    /// `budget` can be collected on the very next commit (`delay = 1`) without
    /// waiting for an extra rotation.
    pub(super) fn release_mature_node_bounded(
        &mut self,
        ptr: NodeRef,
        budget: &mut usize,
    ) -> Result<()> {
        self.release_node_inner(ptr, budget, true)
    }

    fn release_node_inner(&mut self, ptr: NodeRef, budget: &mut usize, mature: bool) -> Result<()> {
        let ledger = self.node_ledger(ptr)?;
        let refs = ledger
            .refs
            .checked_sub(1)
            .ok_or_else(|| corrupt("logical node refcount underflow"))?;
        if refs != 0 {
            Self::change_ledger(
                &mut self.block_ledgers,
                id_key(NODE_REF, ptr.id),
                ledger,
                refs,
            );
            return Ok(());
        }
        let node = self.node_body(ptr)?;
        let transient = self.is_new_id(ptr.id);
        if transient {
            self.discard_new(id_key(NODE, ptr.id), ptr.id)?;
            self.discard_new(id_key(NODE_REF, ptr.id), ptr.id)?;
        } else {
            self.remove(id_key(NODE, ptr.id));
            self.remove(id_key(NODE_REF, ptr.id));
        }
        match node.body {
            NodeBody::Branch(children) => {
                for child in children {
                    if transient {
                        self.release_node_inner(child, &mut 0, false)?;
                    } else if *budget > 0 {
                        *budget -= 1;
                        self.release_node_inner(child, budget, mature)?;
                    } else {
                        self.retire_node_at(child, if mature { 1 } else { 2 })?;
                    }
                }
            }
            NodeBody::Leaf(entries) => {
                for (_, db) in entries {
                    self.release_data_ref(&db)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Compression;

    #[test]
    fn net_reference_edits_do_not_rewrite_unchanged_ledgers() {
        let (_dir, backend, arenas) = crate::storage::raw::paged_metadata::tests::fixture(1, 512);
        let seed =
            crate::storage::raw::paged_metadata::tests::seed_region_changes(&*backend, &arenas);
        let tree =
            crate::storage::raw::paged_metadata::tests::format_tree(backend, [19; 16], arenas)
                .unwrap();
        let graph = ObjectGraph::initialize_with(tree, false, seed, Some(65536)).unwrap();
        let mut edit = Edit::new(&graph.tree).unwrap();
        let root = edit.view("live").unwrap().namespace.unwrap();
        let ledger_key = namespace::node_ref_key(2);
        edit.ns_add_ref(&root).unwrap();
        edit.ns_release(&root).unwrap();
        let changes = edit.finish_foreground().unwrap();
        assert!(
            !changes.changes.contains_key(&ledger_key),
            "net-zero reference update must not rewrite ledger"
        );
    }

    #[test]
    fn sparse_shared_refs_and_unchanged_lifecycle_do_not_materialize() {
        let (_dir, backend, arenas) = crate::storage::raw::paged_metadata::tests::fixture(1, 512);
        let tree =
            crate::storage::raw::paged_metadata::tests::format_tree(backend, [19; 16], arenas)
                .unwrap();
        let graph = ObjectGraph::initialize(tree).unwrap();
        let mut edit = Edit::new(&graph.tree).unwrap();
        // Unshared block (0 -> 1) writes zero SHARED_REF records.
        edit.register_new_data_block(7);
        edit.change_data_count(7, 0, 1);
        assert_eq!(edit.data_ref_count(7).unwrap(), 1);
        let changes = edit.finish_foreground().unwrap();
        assert!(changes.changes.is_empty());

        // Shared block (0 -> 2) writes one SHARED_REF record.
        let mut edit = Edit::new(&graph.tree).unwrap();
        let key = id_key(SHARED_REF, 8);
        edit.register_new_data_block(8);
        edit.change_data_count(8, 0, 3);
        assert_eq!(edit.data_ref_count(8).unwrap(), 3);
        let changes = edit.finish_foreground().unwrap();
        assert_eq!(
            decode_record::<u64>(changes.changes.get(&key).unwrap().as_ref().unwrap()).unwrap(),
            3
        );
        assert!(!changes.changes.contains_key(&lifecycle_key()));
        assert_eq!(changes.changes.len(), 1);
    }

    #[test]
    fn block_node_canonical_payload_matches_record_and_reference_digest() {
        let digest = crate::util::digest(b"hello");
        let db = DataBlock {
            object: 9,
            revision: 1,
            storage_class: StorageTier::Warm,
            ptr: BlockPtr {
                block_id: 9,
                birth_txid: 1,
                k: 1,
                m: 0,
                logical_size: 4096,
                physical_size: 4096,
                shard_size: 4096,
                compression: Compression::None,
                digest_alg: BlockDigestAlg::Blake3,
                key_epoch: 0,
                nonce: Vec::new(),
                payload_digest: digest,
                logical_digest: digest,
                shards: vec![ShardPtr {
                    slot: 0,
                    disk_id: "disk-0000".into(),
                    offset: 4096,
                    length: 4096,
                    digest,
                }],
            },
            external_layout: None,
        };
        let body = NodeBody::Leaf(vec![(
            BlockKey {
                inode: 1,
                offset: 0,
            },
            db,
        )]);
        let bytes = canonical_binary(&body).unwrap();
        let record = encode_binary_payload(bytes.clone()).unwrap();
        let decoded: Node = decode_record(&record).unwrap();
        assert_eq!(decoded.body, body);
        assert_eq!(
            body.descriptor_from_canonical(7, &bytes).unwrap(),
            decoded.body.descriptor(7).unwrap()
        );
    }
}
