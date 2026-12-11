use super::*;

/// Accumulate refcount changes as typed values. A COW rewrite often adds
/// an edge to a retained child and releases the old edge in the same edit.
/// Only the final net change needs serialization and publication.
pub(super) struct LedgerEdit<P> {
    original_refs: u64,
    ledger: NodeLedger<P>,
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
    object_counts: BTreeMap<u64, (u64, u64)>,
    block_ledgers: BTreeMap<TypedKey, LedgerEdit<NodeRef>>,
    pub(super) namespace_ledgers: BTreeMap<TypedKey, LedgerEdit<namespace::NsRef>>,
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
            object_counts: BTreeMap::new(),
            block_ledgers: BTreeMap::new(),
            namespace_ledgers: BTreeMap::new(),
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
        // Never admit an uncommitted private edit into a shared path cache.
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
            // The identifier was reserved by this very edit. No certified
            // or earlier pending record can own it.
            if matches!(local, Some(Some(_))) && !self.tree.pending.contains_key(&key) {
                return Ok(());
            }
        } else if !matches!(local, Some(None))
            && matches!(self.tree.pending.get(&key), Some(Some(_)))
        {
            // Keep a tombstone for read-your-writes inside this edit, and
            // tell the overlay publisher that no durable tombstone is needed.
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
    // Object edges follow the same net-change rule as node edges. The
    // current count is always consulted before each checked increment or
    // decrement; last-edge retirement is still immediate in the edit.
    pub(super) fn object_ref_count(&self, id: u64) -> Result<u64> {
        if let Some((_, count)) = self.object_counts.get(&id) {
            return Ok(*count);
        }
        let key = id_key(OBJECT_REF, id);
        if let Some(count) = self.local_verified(&key)? {
            return Ok(count);
        }
        if self.has_local_change(&key) {
            return self.require(key);
        }
        self.tree.cached_verified(key, decode_record)
    }

    fn change_object_count(&mut self, id: u64, current: u64, next: u64) {
        self.object_counts
            .entry(id)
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

    fn materialize_ledgers(&mut self) -> Result<()> {
        for (id, (original, count)) in std::mem::take(&mut self.object_counts) {
            if original != count {
                self.put_cached(id_key(OBJECT_REF, id), count)?;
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
        self.materialize_ledgers()?;
        let state = self.state;
        if state != self.original_state {
            self.put_cached(lifecycle_key(), state)?;
        }
        Ok(self.changes)
    }
    pub(super) fn finish_foreground(mut self) -> Result<super::super::ForegroundChanges<TypedKey>> {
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
    // Newly validated nodes and typed ledgers carry their exact canonical
    // bytes and matching decoded values together through publication.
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
    fn add_object_ref(&mut self, mapping: Mapping) -> Result<()> {
        let object_key = id_key(OBJECT, mapping.object);
        let (id, length) = if let Some(identity) = self.local_verified(&object_key)? {
            identity
        } else if self.has_local_change(&object_key) {
            let object: Object = self.require(object_key)?;
            (object.id, object.length)
        } else {
            // A COW leaf retains edges to existing objects. It only needs
            // identity and logical length, not a decoded stripe descriptor.
            self.tree.cached_verified(object_key, |bytes| {
                let object: Object = decode_record(bytes)?;
                Ok((object.id, object.length))
            })?
        };
        if id != mapping.object || length != mapping.length {
            return Err(corrupt("logical object mapping mismatch"));
        }
        let count = self.object_ref_count(mapping.object)?;
        let next = count
            .checked_add(1)
            .ok_or_else(|| corrupt("object count overflow"))?;
        self.change_object_count(mapping.object, count, next);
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
                for (i, (_, mapping)) in entries.iter().enumerate() {
                    if !transferred.get(i).copied().unwrap_or(false) {
                        self.add_object_ref(*mapping)?;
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
    fn create_leaf_parts(&mut self, mut entries: Vec<(BlockKey, Mapping)>) -> Result<Vec<NodeRef>> {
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
        mapping: Option<Mapping>,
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
    ) -> Result<Option<(BlockKey, Mapping)>> {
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
    // Range deletion follows only the two boundary paths. Whole covered
    // subtrees are disconnected from the new root and retired by the
    // existing persistent reference queue, never enumerated here.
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

    /// Insert disjoint replacements into each affected logical block node
    /// once. Descriptors validate both within-leaf and cross-child overlap.
    fn update_mappings_batch(
        &mut self,
        root: NodeRef,
        updates: &[(BlockKey, Mapping)],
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
                let mut new = updates.iter().copied().peekable();
                let mut output = Vec::with_capacity(old.len() + new.len());
                let mut released = Vec::new();
                while let (Some((left, _)), Some((right, _))) = (old.peek(), new.peek()) {
                    match left.cmp(right) {
                        std::cmp::Ordering::Less => output.push((old.next().unwrap(), consume)),
                        std::cmp::Ordering::Greater => output.push((new.next().unwrap(), false)),
                        std::cmp::Ordering::Equal => {
                            let previous = old.next().unwrap();
                            let replacement = new.next().unwrap();
                            let same = consume && previous == replacement;
                            if consume && !same {
                                released.push(previous.1);
                            }
                            output.push((replacement, same));
                        }
                    }
                }
                output.extend(old.map(|entry| (entry, consume)));
                output.extend(new.map(|entry| (entry, false)));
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
                // Establish replacement ownership before releasing old
                // mappings. Retire extents via the normal delayed lifecycle.
                for mapping in released {
                    self.release_object_ref(mapping)?;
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

    /// Append-only mappings are disjoint from the pre-write file's
    /// logical extent. Each staged mapping owns one object reference
    /// until the canonical leaf acquires it. This is not an unowned
    /// payload or a second persistent mapping index.
    pub(super) fn stage_append_mappings(
        &mut self,
        view: &str,
        updates: BTreeMap<BlockKey, Mapping>,
    ) -> Result<()> {
        if !self.tree.deferred() {
            return self.replace_mappings_batch(view, updates);
        }
        if !self.view(view)?.writable {
            return Err(ArgosError::PermissionDenied(
                "immutable logical view".into(),
            ));
        }
        for (key, mapping) in updates {
            let staged = (view.to_owned(), key);
            if self.mapping_changes.contains_key(&staged)
                || self.tree.pending_mappings.contains_key(&staged)
            {
                return Err(corrupt("duplicate staged append mapping"));
            }
            self.add_object_ref(mapping)?;
            self.mapping_changes.insert(staged, Some(mapping));
        }
        Ok(())
    }

    pub(super) fn materialize_mappings(&mut self, view: &str) -> Result<()> {
        if self.tree.pending_mappings.is_empty() && self.mapping_changes.is_empty() {
            return Ok(());
        }
        let mut updates = BTreeMap::new();
        for ((v, key), mapping) in &self.tree.pending_mappings {
            if v == view && !self.mapping_changes.contains_key(&(v.clone(), *key)) {
                updates.insert(*key, *mapping);
            }
        }
        for ((v, key), mapping) in &self.mapping_changes {
            if v == view {
                if let Some(mapping) = mapping {
                    updates.insert(*key, *mapping);
                }
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        // The new leaves acquire their references first. Drop the
        // temporary owner only once the new canonical root is complete.
        self.replace_mappings_canonical(view, updates.clone())?;
        for (key, mapping) in updates {
            self.release_object_ref(mapping)?;
            self.mapping_changes.insert((view.to_owned(), key), None);
        }
        Ok(())
    }

    pub(super) fn replace_mappings_batch(
        &mut self,
        view: &str,
        updates: BTreeMap<BlockKey, Mapping>,
    ) -> Result<()> {
        self.materialize_mappings(view)?;
        self.replace_mappings_canonical(view, updates)
    }

    fn replace_mappings_canonical(
        &mut self,
        name: &str,
        updates: BTreeMap<BlockKey, Mapping>,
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
        mapping: Option<Mapping>,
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
        if let Some(mapping) = mapping {
            let end = key
                .offset
                .checked_add(mapping.length)
                .filter(|_| mapping.length != 0)
                .ok_or_else(|| invalid("invalid block mapping length"))?;
            if let Some(root) = view.root {
                if let Some((prior, other)) = self.neighbor(root, key, true)? {
                    if prior.inode == key.inode
                        && prior
                            .offset
                            .checked_add(other.length)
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
    pub(super) fn retire_node(&mut self, root: NodeRef) -> Result<()> {
        // An unpublished intermediate root cannot be reachable from a
        // recovery generation. Release its temporary edges immediately.
        if self.is_new_id(root.id) {
            return self.release_node(root);
        }
        // Transfer an existing incoming reference into the queue without
        // decrementing it. Retain the predecessor through one more commit.
        let id = self.id()?;
        let eligible_after = self
            .tree
            .txid()
            .checked_add(2)
            .ok_or_else(|| corrupt("retirement epoch exhausted"))?;
        self.put(
            retirement_key(b'N', id),
            &RetiredNode {
                root,
                eligible_after,
            },
        )
    }
    pub(super) fn retire_placement(&mut self, object: u64, placement: Placement) -> Result<()> {
        let id = self.id()?;
        let retired_at = self
            .tree
            .txid()
            .checked_add(1)
            .ok_or_else(|| corrupt("placement retirement epoch exhausted"))?;
        self.put(
            retirement_key(b'P', id),
            &RetiredPlacement {
                object,
                placement,
                retired_at,
            },
        )
    }
    pub(super) fn release_node(&mut self, ptr: NodeRef) -> Result<()> {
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
                        self.release_node(child)?;
                    } else {
                        self.retire_node(child)?;
                    }
                }
            }
            NodeBody::Leaf(entries) => {
                for (_, mapping) in entries {
                    self.release_object_ref(mapping)?;
                }
            }
        }
        Ok(())
    }
    fn release_object_ref(&mut self, mapping: Mapping) -> Result<()> {
        let key = id_key(OBJECT_REF, mapping.object);
        let count = self.object_ref_count(mapping.object)?;
        let next = count
            .checked_sub(1)
            .ok_or_else(|| corrupt("object refcount underflow"))?;
        if next == 0 {
            let object: Object = self.require(id_key(OBJECT, mapping.object))?;
            if object.id != mapping.object || object.length != mapping.length {
                return Err(corrupt("retired object identity mismatch"));
            }
            self.retire_placement(object.id, object.placement)?;
            self.remove(id_key(OBJECT, object.id));
            self.object_counts.remove(&mapping.object);
            self.remove(key);
        } else {
            self.change_object_count(mapping.object, count, next);
        }
        Ok(())
    }
    fn validate_neighbor(extent: &PhysicalExtent, owner: &PlacementOwner) -> Result<()> {
        let end = extent
            .offset
            .checked_add(extent.length)
            .ok_or_else(|| invalid("extent end overflow"))?;
        let other = &owner.extent;
        if other.disk_id != extent.disk_id {
            return Err(corrupt("placement index disk mismatch"));
        }
        let other_end = other
            .offset
            .checked_add(other.length)
            .ok_or_else(|| corrupt("placement index overflow"))?;
        if extent.offset < other_end && other.offset < end {
            return Err(invalid("object placement overlaps existing ownership"));
        }
        Ok(())
    }
    pub(super) fn index_placement(&mut self, id: u64, placement: &Placement) -> Result<()> {
        for shard in &placement.encoding.shards {
            let Some(ShardLocation::RawExtent(extent)) = &shard.location else {
                return Err(invalid("missing raw placement"));
            };
            let prefix = placement_prefix(&extent.disk_id)?;
            let index = placement_key(extent)?;
            let upper = prefix
                .prefix_end()
                .map_or(Bound::Unbounded, Bound::Excluded);
            for window in [
                ScanWindow {
                    start: Bound::Included(prefix.clone()),
                    end: Bound::Included(index.clone()),
                    max_records: 1,
                    max_bytes: SCAN_BYTES,
                    order: ScanOrder::Descending,
                },
                ScanWindow {
                    start: Bound::Excluded(index.clone()),
                    end: upper.clone(),
                    max_records: 1,
                    max_bytes: SCAN_BYTES,
                    order: ScanOrder::Ascending,
                },
            ] {
                if let Some((key, bytes)) = self.tree.seek_first(&window)? {
                    let owner: PlacementOwner = decode_record(&bytes)?;
                    if placement_key(&owner.extent)? != key {
                        return Err(corrupt("placement index key mismatch"));
                    }
                    Self::validate_neighbor(extent, &owner)?;
                }
            }
            // The staged index is disjoint by induction: each insertion
            // checks its two nearest staged neighbors as well as the base
            // neighbors. Scanning all staged extents was quadratic.
            let left = self
                .changes
                .range((Bound::Included(prefix), Bound::Included(index.clone())))
                .rev()
                .find_map(|(key, v)| v.as_ref().map(|v| (key, v)));
            let right = self
                .changes
                .range((Bound::Excluded(index.clone()), upper))
                .find_map(|(key, v)| v.as_ref().map(|v| (key, v)));
            for (key, bytes) in left.into_iter().chain(right) {
                let owner: PlacementOwner = decode_record(bytes)?;
                if placement_key(&owner.extent)? != *key {
                    return Err(corrupt("staged placement index key mismatch"));
                }
                Self::validate_neighbor(extent, &owner)?;
            }
            self.put(
                index,
                &PlacementOwner {
                    object: id,
                    revision: placement.revision,
                    slot: shard.slot,
                    extent: extent.clone(),
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::raw::paged_metadata::Arena;

    #[test]
    fn net_reference_edits_do_not_rewrite_unchanged_ledgers() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("ledger.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        let backend = std::sync::Arc::new(
            crate::backend::FileBlockBackend::open_loop(&[image], true).unwrap(),
        );
        let tree = TypedMetadata::format(
            backend,
            [19; 16],
            vec![Arena {
                disk_id: "disk-0000".into(),
                offset: 0,
                length: 16 * 1024 * 1024,
            }],
        )
        .unwrap();
        let graph =
            ObjectGraph::initialize_with(tree, false, TypedChanges::new(), Some(65536)).unwrap();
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
    fn net_object_counts_and_unchanged_lifecycle_do_not_materialize() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("object-count.img");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
        let backend = std::sync::Arc::new(
            crate::backend::FileBlockBackend::open_loop(&[image], true).unwrap(),
        );
        let tree = TypedMetadata::format(
            backend,
            [19; 16],
            vec![Arena {
                disk_id: "disk-0000".into(),
                offset: 0,
                length: 16 * 1024 * 1024,
            }],
        )
        .unwrap();
        let graph = ObjectGraph::initialize(tree).unwrap();
        let mut edit = Edit::new(&graph.tree).unwrap();
        // The count record is staged in this edit. Every subsequent read
        // must see the typed overlay rather than its initial encoded count.
        let id = 7;
        let key = id_key(OBJECT_REF, id);
        edit.put_cached(key.clone(), 3u64).unwrap();
        assert_eq!(edit.object_ref_count(id).unwrap(), 3);
        edit.change_object_count(id, 3, 4);
        assert_eq!(edit.object_ref_count(id).unwrap(), 4);
        edit.change_object_count(id, 4, 3);
        assert_eq!(edit.object_ref_count(id).unwrap(), 3);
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
        let body = NodeBody::Leaf(vec![(
            BlockKey {
                inode: 1,
                offset: 0,
            },
            Mapping {
                object: 7,
                length: 4096,
            },
        )]);
        let bytes = canonical_binary(&body).unwrap();
        let ptr = body.descriptor_from_canonical(3, &bytes).unwrap();
        let mut reference = blake3::Hasher::new();
        reference.update(b"ArgosFS/BlockNode/binary-v1\0");
        reference.update(&3u64.to_be_bytes());
        reference.update(&bytes);
        let expected: [u8; 32] = *reference.finalize().as_bytes();
        assert_eq!(ptr.digest, expected);
        assert_eq!(
            encode_binary_payload(bytes).unwrap(),
            encode_binary_record(&Node { body, refs: 0 }).unwrap()
        );
    }
}
