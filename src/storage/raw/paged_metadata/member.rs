use super::physical::{AllocationMap, AllocatorRoot, PreparedAllocation};
use super::wire::*;
use super::{Arena, CommitIo, TreeChanges};
use crate::backend::StorageBackend;
use crate::error::{ArgosError, Result};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;
use std::sync::Arc;

#[derive(Debug)]
struct GraphPage {
    ptr: Ptr,
    children: Vec<Ptr>,
    refs: usize,
}

type Graph = BTreeMap<u64, GraphPage>;

/// Keep a small slice of a nearly full arena available for reclamation.
/// A transaction that deletes records must still be able to publish its COW
/// path; without this reserve a totally full arena can never be made smaller.
fn reclaim_reserve_pages(pages: u64) -> u64 {
    (pages / 64).clamp(16, 8192)
}

/// Bytes of the reclamation reserve for an arena with `backed_bytes` of
/// backed metadata. Configuration staging must leave this much free space in
/// the new bank so the subsequent committed edit can publish its root.
pub(in crate::storage::raw) fn reclaim_reserve_bytes(backed_bytes: u64) -> u64 {
    reclaim_reserve_pages(backed_bytes / PAGE_SIZE as u64) * PAGE_SIZE as u64
}

/// Leave enough pages for at least a header-only follow-up commit. A
/// reclamation commit may consume the rest of the reserve, but never the
/// pages needed to publish the root that actually releases its records.
const RECLAIM_FLOOR_PAGES: u64 = 4;

impl Arena {
    pub(super) fn pages(&self) -> u64 {
        self.length / PAGE_SIZE as u64
    }

    pub(super) fn validate(&self, backend: &dyn StorageBackend) -> Result<()> {
        let capacity = backend.capacity(&self.disk_id)?;
        if !self.offset.is_multiple_of(PAGE_SIZE as u64)
            || !self.length.is_multiple_of(PAGE_SIZE as u64)
            || self.pages() < RESERVED_PAGES + 2
            || self
                .offset
                .checked_add(self.length)
                .is_none_or(|end| end > capacity)
        {
            return Err(ArgosError::Invalid(format!(
                "invalid paged metadata arena on {}",
                self.disk_id
            )));
        }
        Ok(())
    }

    /// certified reserves a deterministic tail for its self-contained physical
    /// allocation map. Existing numeric-key arenas retain their exact layout.
    pub(super) fn views<K: TreeKey>(
        &self,
        backend: &dyn StorageBackend,
    ) -> Result<(Arena, Option<AllocationMap>)> {
        self.validate(backend)?;
        if !K::PERSISTENT_ALLOCATOR {
            return Ok((self.clone(), None));
        }
        let total = self.pages();
        let mut low = 1u64;
        let mut high = total;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let needed = AllocationMap::required_bytes(mid)? / PAGE_SIZE as u64;
            if mid <= total.saturating_sub(needed) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        if low < RESERVED_PAGES + 2 {
            return Err(ArgosError::Invalid(
                "certified arena too small for physical allocator".into(),
            ));
        }
        let mut data = self.clone();
        data.length = low * PAGE_SIZE as u64;
        let allocator = Arena {
            disk_id: self.disk_id.clone(),
            offset: self.offset + data.length,
            length: self.length - data.length,
        };
        Ok((data, Some(AllocationMap::new(backend, allocator, low)?)))
    }

    fn offset_of(&self, page: u64) -> Result<u64> {
        if page >= self.pages() {
            return Err(corrupt("metadata page outside arena"));
        }
        Ok(self.offset + page * PAGE_SIZE as u64)
    }

    pub(super) fn read(&self, backend: &dyn StorageBackend, page: u64) -> Result<Bytes> {
        let mut bytes = [0; PAGE_SIZE];
        backend.read_at(&self.disk_id, self.offset_of(page)?, &mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn write(
        &self,
        backend: &dyn StorageBackend,
        page: u64,
        bytes: &Bytes,
    ) -> Result<()> {
        backend.write_at(&self.disk_id, self.offset_of(page)?, bytes)
    }

    fn read_node<K: TreeKey>(&self, backend: &dyn StorageBackend, ptr: Ptr) -> Result<Node<K>> {
        Node::decode(&self.read(backend, ptr.page)?, ptr.hash)
    }
    fn read_value<K: TreeKey>(
        &self,
        backend: &dyn StorageBackend,
        value: Value,
    ) -> Result<Vec<u8>> {
        self.read_value_with(value, |ptr| self.read_node::<K>(backend, ptr))
    }
    fn read_value_with<K: TreeKey>(
        &self,
        value: Value,
        mut read_node: impl FnMut(Ptr) -> Result<Node<K>>,
    ) -> Result<Vec<u8>> {
        match value {
            Value::Inline(bytes) => Ok(bytes),
            Value::Snapshot { txid, root } => {
                let mut out = txid.to_le_bytes().to_vec();
                out.extend_from_slice(&root.hash);
                Ok(out)
            }
            Value::Blob { len, first } => {
                // Never allocate more than the arena could physically hold.
                if len as u64 > self.length {
                    return Err(corrupt("metadata blob exceeds arena size"));
                }
                let mut out = Vec::new();
                let mut next = Some(first);
                while let Some(ptr) = next {
                    let Node::Blob {
                        next: following,
                        data,
                    } = read_node(ptr)?
                    else {
                        return Err(corrupt("metadata overflow points to tree page"));
                    };
                    if out.len() + data.len() > len {
                        return Err(corrupt("metadata overflow length mismatch"));
                    }
                    out.extend_from_slice(&data);
                    next = following;
                }
                if out.len() != len {
                    return Err(corrupt("metadata overflow length mismatch"));
                }
                Ok(out)
            }
        }
    }

    pub(super) fn validate_tree_head<K: TreeKey>(
        &self,
        backend: &dyn StorageBackend,
        root: Root,
    ) -> Result<()> {
        if let Some(ptr) = root.tree {
            let node = self.read_node::<K>(backend, ptr)?;
            if if K::PERSISTENT_ALLOCATOR {
                !matches!(node, Node::Catalog(_))
            } else {
                node.level().is_none()
            } {
                return Err(corrupt("metadata root points to an overflow page"));
            }
        }
        Ok(())
    }

    pub(super) fn scan_window<K: TreeKey>(
        &self,
        backend: &dyn StorageBackend,
        root: Root,
        window: &super::ScanWindow<K>,
    ) -> Result<super::ScanPage<K>> {
        self.scan_window_with(root, window, false, |ptr| self.read_node::<K>(backend, ptr))
    }

    fn scan_window_with<K: TreeKey>(
        &self,
        root: Root,
        window: &super::ScanWindow<K>,
        first_only: bool,
        mut read_node: impl FnMut(Ptr) -> Result<Node<K>>,
    ) -> Result<super::ScanPage<K>> {
        struct Task<K> {
            ptr: Ptr,
            level: Option<u8>,
            lower: Option<K>,
            upper: Option<K>,
            domain: Option<u16>,
            catalog: bool,
        }
        let below_start = |key: &K| match &window.start {
            Bound::Included(start) => key < start,
            Bound::Excluded(start) => key <= start,
            Bound::Unbounded => false,
        };
        let past_end = |key: &K| match &window.end {
            Bound::Included(end) => key > end,
            Bound::Excluded(end) => key >= end,
            Bound::Unbounded => false,
        };
        let descending = window.order == super::ScanOrder::Descending;
        let mut result = super::ScanPage {
            records: Vec::new(),
            more: false,
        };
        let mut bytes = 0usize;
        let mut pending = root
            .tree
            .into_iter()
            .map(|ptr| Task {
                ptr,
                level: None,
                lower: None,
                upper: None,
                domain: None,
                catalog: K::PERSISTENT_ALLOCATOR,
            })
            .collect::<Vec<_>>();
        while let Some(task) = pending.pop() {
            let node = read_node(task.ptr)?;
            if task.catalog != matches!(node, Node::Catalog(_))
                || (!task.catalog
                    && (node.level().is_none()
                        || task.level.is_some_and(|level| node.level() != Some(level))
                        || task
                            .upper
                            .as_ref()
                            .is_some_and(|upper| node.max_key().as_ref() != Some(upper))))
            {
                return Err(corrupt("metadata scan path height or upper key mismatch"));
            }
            match node {
                Node::Catalog(roots) => {
                    let domain_start = match &window.start {
                        Bound::Included(key) | Bound::Excluded(key) => key.domain_id(),
                        Bound::Unbounded => None,
                    };
                    let domain_end = match &window.end {
                        Bound::Included(key) | Bound::Excluded(key) => key.domain_id(),
                        Bound::Unbounded => None,
                    };
                    let next = roots
                        .into_iter()
                        .filter(|(domain, _)| {
                            domain_start.is_none_or(|min| *domain >= min)
                                && domain_end.is_none_or(|max| *domain <= max)
                        })
                        .map(|(domain, ptr)| Task {
                            ptr,
                            level: None,
                            lower: None,
                            upper: None,
                            domain: Some(domain),
                            catalog: false,
                        })
                        .collect::<Vec<_>>();
                    if descending {
                        pending.extend(next);
                    } else {
                        pending.extend(next.into_iter().rev());
                    }
                }
                Node::Branch { level, children } => {
                    let mut lower = task.lower;
                    let mut next = Vec::new();
                    for (max, ptr) in children {
                        if task.domain.is_some() && max.domain_id() != task.domain {
                            return Err(corrupt("metadata branch outside catalog domain"));
                        }
                        if lower.as_ref().is_some_and(|key| key >= &max) {
                            return Err(corrupt("metadata scan overlapping branch range"));
                        }
                        if !below_start(&max) && !lower.as_ref().is_some_and(past_end) {
                            next.push(Task {
                                ptr,
                                level: Some(level - 1),
                                lower: lower.clone(),
                                upper: Some(max.clone()),
                                domain: task.domain,
                                catalog: false,
                            });
                        }
                        lower = Some(max);
                    }
                    if descending {
                        pending.extend(next);
                    } else {
                        pending.extend(next.into_iter().rev());
                    }
                }
                Node::Leaf(mut entries) => {
                    if task.domain.is_some()
                        && entries
                            .iter()
                            .any(|(key, _)| key.domain_id() != task.domain)
                    {
                        return Err(corrupt("metadata leaf outside catalog domain"));
                    }
                    if task
                        .lower
                        .as_ref()
                        .is_some_and(|lower| &entries[0].0 <= lower)
                    {
                        return Err(corrupt("metadata scan overlapping leaf range"));
                    }
                    if descending {
                        entries.reverse();
                    }
                    for (key, value) in entries {
                        if below_start(&key) {
                            if descending {
                                return Ok(result);
                            }
                            continue;
                        }
                        if past_end(&key) {
                            if descending {
                                continue;
                            }
                            return Ok(result);
                        }
                        let len = match &value {
                            Value::Inline(value) => value.len(),
                            Value::Blob { len, .. } => *len,
                            Value::Snapshot { .. } => 40,
                        };
                        let cost = key
                            .encoded_len()
                            .checked_add(len)
                            .ok_or_else(|| corrupt("metadata scan record size overflow"))?;
                        if result.records.len() == window.max_records
                            || cost > window.max_bytes.saturating_sub(bytes)
                        {
                            if result.records.is_empty() {
                                return Err(ArgosError::Invalid(
                                    "metadata scan byte budget smaller than next record".into(),
                                ));
                            }
                            result.more = true;
                            return Ok(result);
                        }
                        let value = self.read_value_with(value, &mut read_node)?;
                        bytes += cost;
                        result.records.push((key, value));
                        if first_only {
                            return Ok(result);
                        }
                    }
                }
                Node::Blob { .. } => unreachable!("validated tree node"),
            }
        }
        Ok(result)
    }
}

// Cache only authenticated structural information, not record payloads.
// Consecutive COW roots share most physical pages. Reusing their verified
// descriptors avoids a second device read and hash without treating an
// unverified pointer as evidence or retaining full metadata images in RAM.
enum ScanNode<K: TreeKey> {
    Catalog(Vec<(u16, Ptr)>),
    Leaf {
        range: (K, K),
        blobs: Vec<(Ptr, usize)>,
        snapshots: Vec<Ptr>,
    },
    Branch {
        level: u8,
        children: Vec<(K, Ptr)>,
    },
    Blob {
        next: Option<Ptr>,
        len: usize,
    },
}

impl<K: TreeKey> ScanNode<K> {
    fn from_node(node: Node<K>) -> Self {
        match node {
            Node::Leaf(entries) => {
                let range = (
                    entries.first().unwrap().0.clone(),
                    entries.last().unwrap().0.clone(),
                );
                let mut blobs = Vec::new();
                let mut snapshots = Vec::new();
                for (_, value) in entries {
                    match value {
                        Value::Blob { first, len } => blobs.push((first, len)),
                        Value::Snapshot { root, .. } => snapshots.push(root),
                        Value::Inline(_) => {}
                    }
                }
                Self::Leaf {
                    range,
                    blobs,
                    snapshots,
                }
            }
            Node::Branch { level, children } => Self::Branch { level, children },
            Node::Catalog(roots) => Self::Catalog(roots),
            Node::Blob { next, data } => Self::Blob {
                next,
                len: data.len(),
            },
        }
    }

    fn children(&self) -> Vec<Ptr> {
        match self {
            Self::Leaf {
                blobs, snapshots, ..
            } => blobs
                .iter()
                .map(|(ptr, _)| *ptr)
                .chain(snapshots.iter().copied())
                .collect(),
            Self::Branch { children, .. } => children.iter().map(|(_, ptr)| *ptr).collect(),
            Self::Catalog(roots) => roots.iter().map(|(_, ptr)| *ptr).collect(),
            Self::Blob { next, .. } => next.iter().copied().collect(),
        }
    }

    fn level(&self) -> Option<u8> {
        match self {
            Self::Leaf { .. } => Some(0),
            Self::Branch { level, .. } => Some(*level),
            Self::Blob { .. } | Self::Catalog(_) => None,
        }
    }
}

type VerifiedPages<K> = BTreeMap<u64, (Ptr, Arc<ScanNode<K>>)>;

struct Scanner<'a, K: TreeKey> {
    arena: &'a Arena,
    backend: &'a dyn StorageBackend,
    verified: &'a mut VerifiedPages<K>,
    graph: Graph,
}

impl<K: TreeKey> Scanner<'_, K> {
    fn visit(&mut self, ptr: Ptr) -> Result<Arc<ScanNode<K>>> {
        if self.graph.contains_key(&ptr.page) {
            return Err(corrupt("metadata root contains a cycle or duplicate page"));
        }
        let node = if let Some((authenticated, node)) = self.verified.get(&ptr.page) {
            if *authenticated != ptr {
                return Err(corrupt(
                    "metadata page reference disagrees with authenticated identity",
                ));
            }
            Arc::clone(node)
        } else {
            let node = Arc::new(ScanNode::from_node(
                self.arena.read_node(self.backend, ptr)?,
            ));
            self.verified.insert(ptr.page, (ptr, Arc::clone(&node)));
            node
        };
        self.graph.insert(
            ptr.page,
            GraphPage {
                ptr,
                children: node.children(),
                refs: 0,
            },
        );
        Ok(node)
    }

    /// The page tree's physical order need not match key order. Group
    /// adjacent authenticated child pointers into bounded device reads.
    /// No speculative free pages are read. If a bulk read fails, let normal
    /// per-page traversal report the error for the actual referenced page.
    fn prefetch(&mut self, pointers: impl Iterator<Item = Ptr>) {
        const MAX_PAGES: usize = 64;
        let mut pending = pointers
            .filter(|ptr| {
                ptr.page >= RESERVED_PAGES
                    && ptr.page < self.arena.pages()
                    && !self.verified.contains_key(&ptr.page)
            })
            .collect::<Vec<_>>();
        pending.sort_unstable_by_key(|ptr| ptr.page);
        pending.dedup_by_key(|ptr| ptr.page);
        let mut start = 0;
        while start < pending.len() {
            let mut end = start + 1;
            while end < pending.len()
                && end - start < MAX_PAGES
                && pending[end].page == pending[end - 1].page + 1
            {
                end += 1;
            }
            let batch = &pending[start..end];
            start = end;
            if batch.len() < 2 {
                continue;
            }
            let Ok(offset) = self.arena.offset_of(batch[0].page) else {
                continue;
            };
            let mut data = vec![0; batch.len() * PAGE_SIZE];
            if self
                .backend
                .read_at(&self.arena.disk_id, offset, &mut data)
                .is_err()
            {
                continue;
            }
            let (pages, remainder) = data.as_chunks::<PAGE_SIZE>();
            debug_assert!(remainder.is_empty());
            for (&ptr, bytes) in batch.iter().zip(pages) {
                if let Ok(node) = Node::decode(bytes, ptr.hash) {
                    self.verified
                        .insert(ptr.page, (ptr, Arc::new(ScanNode::from_node(node))));
                }
            }
        }
    }

    fn blob(&mut self, mut ptr: Ptr, mut remaining: usize) -> Result<()> {
        loop {
            let node = self.visit(ptr)?;
            let ScanNode::Blob { next, len } = &*node else {
                return Err(corrupt("metadata overflow points to a tree page"));
            };
            remaining = remaining
                .checked_sub(*len)
                .ok_or_else(|| corrupt("metadata overflow exceeds declared length"))?;
            match (*next, remaining) {
                (None, 0) => return Ok(()),
                (Some(p), n) if n > 0 => ptr = p,
                _ => return Err(corrupt("metadata overflow length mismatch")),
            }
        }
    }

    fn root(&mut self, ptr: Ptr) -> Result<()> {
        if !K::PERSISTENT_ALLOCATOR {
            self.tree(ptr, None)?;
            return Ok(());
        }
        self.catalog(ptr, true)?;
        // Each historical catalog is independently validated as a tree.
        // Shared pages across different catalogs form a DAG, not cycles.
        // Historical catalogs may never contain a snapshot index.
        let snapshots = self
            .graph
            .keys()
            .filter_map(|id| self.verified.get(id))
            .flat_map(|(_, node)| match &**node {
                ScanNode::Leaf { snapshots, .. } => snapshots.clone(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        for ptr in snapshots {
            let mut scan = Scanner {
                arena: self.arena,
                backend: self.backend,
                verified: self.verified,
                graph: Graph::new(),
            };
            scan.catalog(ptr, false)?;
            for (id, entry) in scan.graph {
                if let Some(old) = self.graph.get(&id) {
                    if old.ptr != entry.ptr {
                        return Err(corrupt("snapshot page identity mismatch"));
                    }
                } else {
                    self.graph.insert(id, entry);
                }
            }
        }
        Ok(())
    }

    fn catalog(&mut self, ptr: Ptr, allow_snapshots: bool) -> Result<()> {
        let node = self.visit(ptr)?;
        let ScanNode::Catalog(roots) = &*node else {
            return Err(corrupt("certified root is not a catalog"));
        };
        self.prefetch(roots.iter().map(|(_, ptr)| *ptr));
        for (domain, ptr) in roots {
            if !allow_snapshots
                && matches!(*domain, super::SNAPSHOT_DOMAIN | super::SNAPSHOT_PIN_DOMAIN)
            {
                return Err(corrupt("historical catalog contains snapshot index"));
            }
            let (min, max) = self.tree(*ptr, None)?;
            if min.domain_id() != Some(*domain) || max.domain_id() != Some(*domain) {
                return Err(corrupt("metadata tree outside catalog domain"));
            }
        }
        Ok(())
    }

    // Every root still has independent cycle, key-range and overflow checks.
    fn tree(&mut self, ptr: Ptr, expected_level: Option<u8>) -> Result<(K, K)> {
        let node = self.visit(ptr)?;
        if expected_level.is_some() && node.level() != expected_level {
            return Err(corrupt("metadata tree height mismatch"));
        }
        match &*node {
            ScanNode::Leaf { range, blobs, .. } => {
                self.prefetch(blobs.iter().map(|(ptr, _)| *ptr));
                for &(first, len) in blobs {
                    self.blob(first, len)?;
                }
                Ok(range.clone())
            }
            ScanNode::Branch { level, children } => {
                self.prefetch(children.iter().map(|(_, ptr)| *ptr));
                let mut first = None;
                let mut last = None;
                for (key, child) in children {
                    let (min, max) = self.tree(*child, Some(level - 1))?;
                    if &max != key || last.as_ref().is_some_and(|previous| previous >= &min) {
                        return Err(corrupt("metadata branch key range mismatch"));
                    }
                    first.get_or_insert(min);
                    last = Some(max);
                }
                Ok((first.unwrap(), last.unwrap()))
            }
            ScanNode::Blob { .. } | ScanNode::Catalog(_) => Err(corrupt("invalid child tree node")),
        }
    }
}

/// Sorted, disjoint free page ranges, with exclusive end offsets. A large
/// mostly empty arena must not allocate one B-tree entry per unused page.
#[derive(Default)]
struct FreePages(BTreeMap<u64, u64>);

impl FreePages {
    fn from_graph(pages: u64, graph: &Graph) -> Self {
        let mut free = Self::default();
        let mut start = RESERVED_PAGES;
        for &page in graph.keys() {
            if start < page {
                free.0.insert(start, page);
            }
            start = page + 1;
        }
        if start < pages {
            free.0.insert(start, pages);
        }
        free
    }

    fn contains(&self, page: &u64) -> bool {
        self.0
            .range(..=page)
            .next_back()
            .is_some_and(|(_, end)| page < end)
    }

    fn remove(&mut self, page: &u64) {
        let Some((&start, &end)) = self.0.range(..=page).next_back() else {
            return;
        };
        if *page >= end {
            return;
        }
        self.0.remove(&start);
        if start < *page {
            self.0.insert(start, *page);
        }
        if page + 1 < end {
            self.0.insert(page + 1, end);
        }
    }

    fn insert(&mut self, page: u64) {
        if self.contains(&page) {
            return;
        }
        let mut start = page;
        let mut end = page + 1;
        if let Some((&left, &left_end)) = self.0.range(..page).next_back() {
            if left_end == page {
                start = left;
                self.0.remove(&left);
            }
        }
        if let Some(right_end) = self.0.remove(&end) {
            end = right_end;
        }
        self.0.insert(start, end);
    }

    fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().flat_map(|(&start, &end)| start..end)
    }
}

type PlanCache<K> = BTreeMap<u64, (Ptr, Node<K>)>;

pub(super) struct Member<K: TreeKey> {
    pub(super) arena: Arena,
    data: Arena,
    allocation: Option<AllocationMap>,
    allocator_heads_valid: [bool; 2],
    pub(super) headers_complete: bool,
    headers: [Option<Root>; 2],
    pub(super) roots: [Option<Root>; 2],
    pub(super) certificates: [Option<Root>; 2],
    graph: Graph,
    free: FreePages,
    key: std::marker::PhantomData<K>,
    plan_cache: parking_lot::Mutex<Option<PlanCache<K>>>,
    /// Highest page this handle has staged. Every plan restarts its next-fit
    /// cursor at `RESERVED_PAGES`, so without a floor each transaction walks
    /// the whole packed prefix of the allocator before reaching fresh space.
    /// The value is only a search hint: `free_window` still verifies each
    /// candidate against the authenticated allocator, so a stale or reused
    /// floor can never hand out an allocated page. It is reset whenever the
    /// certified base changes identity underneath it.
    alloc_hint: std::sync::atomic::AtomicU64,
    alloc_hint_base: parking_lot::Mutex<Option<(u64, u64, u64)>>,
}

impl<K: TreeKey> Member<K> {
    pub(super) fn set_plan_cache(&mut self, enabled: bool) {
        *self.plan_cache.get_mut() = enabled.then(BTreeMap::new);
        if let Some(map) = self.allocation.as_mut() {
            map.set_plan_cache(enabled);
        }
    }

    // The cache is only used by COW planning. Recovery, audit and post-write
    // verification always read the actual device. A logical digest is not a
    // physical address identity; evict every page before it can be overwritten.
    fn read_plan_node(&self, backend: &dyn StorageBackend, ptr: Ptr) -> Result<(Node<K>, usize)> {
        {
            let cache = self.plan_cache.lock();
            if let Some((identity, node)) = cache.as_ref().and_then(|c| c.get(&ptr.page)) {
                if *identity == ptr {
                    return Ok((node.clone(), 0));
                }
            }
        }
        let node = self.data.read_node(backend, ptr)?;
        if let Some(cache) = self.plan_cache.lock().as_mut() {
            if cache.len() >= 1024 {
                cache.clear();
            }
            cache.insert(ptr.page, (ptr, node.clone()));
        }
        Ok((node, 1))
    }

    pub(super) fn open(
        backend: &dyn StorageBackend,
        arena: Arena,
        namespace: Hash,
        full: bool,
    ) -> Result<Self> {
        let (data, allocation) = arena.views::<K>(backend)?;
        let mut headers = [None; 2];
        let mut certificates = [None; 2];
        let mut headers_complete = true;
        let identity = super::member_identity(namespace, &arena.disk_id);
        let decode = |bytes: &Bytes, certificate| -> Result<Option<Root>> {
            match Root::decode::<K>(bytes, identity, arena.pages(), certificate) {
                Ok(root) => Ok(Some(root)),
                Err(err @ ArgosError::IncompatibleFormat(_)) => Err(err),
                Err(_) => Ok(None),
            }
        };
        for slot in 0..2 {
            match arena.read(backend, slot as u64 + 2) {
                Ok(bytes) => certificates[slot] = decode(&bytes, true)?,
                Err(_) => headers_complete = false,
            }
            match arena.read(backend, slot as u64) {
                Ok(bytes) => headers[slot] = decode(&bytes, false)?,
                Err(_) => headers_complete = false,
            }
        }
        let mut allocator_heads_valid = [true; 2];
        if let Some(map) = &allocation {
            for (slot, root) in headers.iter().enumerate() {
                if let Some(root) = root {
                    allocator_heads_valid[slot] = root
                        .physical
                        .is_some_and(|state| map.open_root(backend, state.allocator).is_ok());
                }
            }
        }
        let mut member = Self {
            arena,
            data,
            allocation,
            allocator_heads_valid,
            headers_complete,
            headers,
            roots: [None; 2],
            certificates,
            graph: Graph::new(),
            free: FreePages::default(),
            key: std::marker::PhantomData,
            plan_cache: parking_lot::Mutex::new(None),
            alloc_hint: std::sync::atomic::AtomicU64::new(RESERVED_PAGES),
            alloc_hint_base: parking_lot::Mutex::new(None),
        };
        if full {
            match member.scan_graph(backend) {
                Ok((roots, graph)) => {
                    member.roots = roots;
                    member.free = FreePages::from_graph(member.data.pages(), &graph);
                    member.graph = graph;
                }
                Err(_) => {
                    // Keep certificate evidence even when the body is
                    // unreadable, but never recycle a partially read graph.
                    member.headers_complete = false;
                }
            }
        } else {
            for (slot, root) in member.headers.iter().enumerate() {
                if let Some(root) = root {
                    if member.data.validate_tree_head::<K>(backend, *root).is_ok() {
                        member.roots[slot] = Some(*root);
                    }
                }
            }
        }
        Ok(member)
    }

    fn scan_graph(&self, backend: &dyn StorageBackend) -> Result<([Option<Root>; 2], Graph)> {
        let mut roots = [None; 2];
        let mut graph = Graph::new();
        let mut verified = VerifiedPages::<K>::new();
        for (slot, candidate) in self.headers.iter().copied().enumerate() {
            let Some(candidate) = candidate else {
                continue;
            };
            let mut scanner = Scanner {
                arena: &self.data,
                backend,
                verified: &mut verified,
                graph: Graph::new(),
            };
            if let Some(ptr) = candidate.tree {
                match scanner.root(ptr) {
                    Ok(_) => {}
                    Err(ArgosError::Checksum(_) | ArgosError::CorruptedMetadata(_)) => continue,
                    Err(err) => return Err(err),
                }
            }
            for (id, entry) in scanner.graph {
                if let Some(previous) = graph.get(&id) {
                    if previous.ptr != entry.ptr {
                        return Err(corrupt("retained metadata roots disagree on page identity"));
                    }
                } else {
                    graph.insert(id, entry);
                }
            }
            roots[slot] = Some(candidate);
        }
        let edges = graph
            .values()
            .flat_map(|entry| entry.children.iter().copied())
            .chain(roots.iter().flatten().filter_map(|root| root.tree))
            .collect::<Vec<_>>();
        for ptr in edges {
            let page = graph
                .get_mut(&ptr.page)
                .ok_or_else(|| corrupt("metadata graph has missing reference"))?;
            if page.ptr != ptr {
                return Err(corrupt("metadata graph reference hash mismatch"));
            }
            page.refs += 1;
        }
        Ok((roots, graph))
    }

    // Fast open validates tree heads only. Before replica repair, distinguish
    // fully readable roots from headers whose descendants are damaged.
    pub(super) fn has_member_evidence(&self) -> bool {
        self.headers_complete
            && (self.headers.iter().any(Option::is_some)
                || self.certificates.iter().any(Option::is_some))
    }

    pub(super) fn refresh_recovery_roots(&mut self, backend: &dyn StorageBackend) -> Result<()> {
        // Do not leave unchecked shallow roots eligible after a failed scan.
        self.roots = [None; 2];
        let (roots, graph) = self.scan_graph(backend)?;
        self.roots = roots;
        if let Some(map) = &self.allocation {
            let expected = graph
                .iter()
                .map(|(&page, entry)| {
                    Ok((
                        page,
                        u32::try_from(entry.refs)
                            .map_err(|_| corrupt("physical reference count overflow"))?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            for slot in 0..2 {
                // A shallow allocator root can be intact while a descendant
                // is damaged. Verify the whole map during recovery only.
                self.allocator_heads_valid[slot] = match self.headers[slot] {
                    None => true,
                    Some(root) => root.physical.is_some_and(|state| {
                        map.allocated_entries(backend, state.allocator)
                            .is_ok_and(|entries| !self.paired(slot) || entries == expected)
                    }),
                };
            }
        }
        Ok(())
    }

    /// Invalidate the retained logical root slots of a replica whose physical
    /// allocator is unusable. Certificates are deliberately preserved as
    /// member evidence so a crashed rebuild can still be elected and retried.
    /// The caller must immediately rebuild both the body and allocator from a
    /// verified peer; no data is acknowledged from this replica until then.
    pub(super) fn reset_recovery_roots(&mut self, backend: &dyn StorageBackend) -> Result<()> {
        self.roots = [None; 2];
        self.allocator_heads_valid = [false; 2];
        let zero = [0; PAGE_SIZE];
        for slot in 0..2 {
            self.arena.write(backend, slot as u64, &zero)?;
        }
        backend.flush_device(&self.arena.disk_id)?;
        self.headers = [None; 2];
        self.allocator_heads_valid = [true; 2];
        self.alloc_hint
            .store(RESERVED_PAGES, std::sync::atomic::Ordering::Relaxed);
        *self.alloc_hint_base.get_mut() = None;
        let cache_enabled = self.plan_cache.get_mut().is_some();
        self.set_plan_cache(cache_enabled);
        self.graph.clear();
        let backed = backend
            .metadata_page_limit(&self.data.disk_id, self.data.offset + self.data.length)
            .unwrap_or(self.data.pages())
            .min(self.data.pages());
        self.free = FreePages::from_graph(backed, &Graph::new());
        Ok(())
    }

    fn allocator_root(&self, slot: usize) -> AllocatorRoot {
        self.headers[slot]
            .and_then(|root| root.physical)
            .map_or_else(AllocatorRoot::default, |state| state.allocator)
    }

    pub(super) fn backed_free(
        &self,
        backend: &dyn StorageBackend,
        identity: (u64, Hash),
    ) -> Result<Option<u64>> {
        let Some(map) = &self.allocation else {
            return Ok(None);
        };
        let Some(slot) = self.root_slot(identity) else {
            return Ok(None);
        };
        if !self.paired(slot) {
            return Ok(None);
        }
        Ok(Some(map.backed_free(backend, self.allocator_root(slot))?))
    }

    pub(super) fn highest_referenced(
        &self,
        backend: &dyn StorageBackend,
        identity: (u64, Hash),
    ) -> Result<u64> {
        let map = self
            .allocation
            .as_ref()
            .ok_or_else(|| corrupt("missing persistent allocator"))?;
        let slot = self
            .root_slot(identity)
            .ok_or_else(|| corrupt("member lacks selected root"))?;
        if !self.paired(slot) {
            return Err(corrupt("allocator must be paired before metadata reclaim"));
        }
        // The selected allocation map covers both retained logical roots.
        Ok(map
            .highest_referenced(backend, self.allocator_root(slot))?
            .unwrap_or(3)
            .max(3))
    }

    pub(super) fn paired(&self, keep: usize) -> bool {
        if !self.headers_complete || self.roots != self.headers {
            return false;
        }
        let Some(base) = self.roots[keep] else {
            return false;
        };
        let Some(physical) = base.physical else {
            return false;
        };
        let other = self.roots[1 - keep];
        if base.txid == 0 && base.tree.is_none() && other == Some(base) {
            return physical == PhysicalState::default();
        }
        // An old selected root may have lost its expected alternate during
        // an interrupted newer publication. Never allocate from that stale
        // union; reconstruct the exact live graph before attempting writes.
        physical.retained == other.map_or([0; 32], Root::local_identity)
    }

    /// Exhaustive offline invariant check, intentionally separate from the
    /// mount path. Confirms physical counts exactly match both retained roots.
    pub(super) fn audit_allocator(
        &self,
        backend: &dyn StorageBackend,
        current: (u64, Hash),
    ) -> Result<()> {
        let map = self
            .allocation
            .as_ref()
            .ok_or_else(|| corrupt("missing certified allocator"))?;
        let slot = self
            .root_slot(current)
            .ok_or_else(|| corrupt("member has no current certified root"))?;
        if !self.paired(slot) {
            return Err(corrupt(
                "certified allocator/alternate root pairing needs recovery",
            ));
        }
        let (roots, graph) = self.scan_graph(backend)?;
        if roots != self.headers {
            return Err(corrupt("certified retained logical root is damaged"));
        }
        let mut expected = BTreeMap::new();
        for (page, entry) in graph {
            expected.insert(
                page,
                u32::try_from(entry.refs)
                    .map_err(|_| corrupt("physical reference count overflow"))?,
            );
        }
        if map.allocated_entries(backend, self.allocator_root(slot))? != expected {
            return Err(corrupt(
                "certified physical allocator differs from reachable root graph",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn diag(&self) -> (usize, u64) {
        (self.graph.len(), self.free_pages())
    }

    #[cfg(test)]
    pub(super) fn free_pages(&self) -> u64 {
        self.free.0.values().copied().sum::<u64>() - self.free.0.keys().sum::<u64>()
    }

    pub(super) fn has_verified_certificate(&self, slot: usize) -> bool {
        self.is_certified(slot)
            && self.paired(slot)
            && self.allocator_heads_valid.iter().all(|valid| *valid)
    }

    pub(super) fn allocator_healthy(&self) -> bool {
        self.allocator_heads_valid.iter().all(|valid| *valid)
    }

    pub(super) fn is_certified(&self, slot: usize) -> bool {
        self.roots[slot].is_some() && self.roots[slot] == self.certificates[slot]
    }

    pub(super) fn root_slot(&self, identity: (u64, Hash)) -> Option<usize> {
        let matches = |slot: usize| self.roots[slot].is_some_and(|r| r.identity() == identity);
        // A local recovery may publish the same logical identity in both
        // slots. The new paired allocator is authoritative for allocation;
        // prefer it even if its certificate still needs to be restored.
        (0..2).filter(|&slot| matches(slot)).max_by_key(|&slot| {
            (
                K::PERSISTENT_ALLOCATOR && self.paired(slot) && self.allocator_heads_valid[slot],
                self.is_certified(slot),
            )
        })
    }

    pub(super) fn prepare_repair(
        &self,
        backend: &dyn StorageBackend,
        source: &Member<K>,
        source_slot: usize,
    ) -> Result<Prepared> {
        self.prepare_repair_from(backend, backend, source, source_slot)
    }

    /// Repair a replica whose source lives on a different backend. This is
    /// required for a present-member replacement: the old and new device
    /// share a logical slot ID, so the source and destination cannot be
    /// addressed through one backend map.
    pub(super) fn prepare_repair_from(
        &self,
        backend: &dyn StorageBackend,
        source_backend: &dyn StorageBackend,
        source: &Member<K>,
        source_slot: usize,
    ) -> Result<Prepared> {
        let root = source.roots[source_slot].ok_or_else(|| corrupt("missing repair source"))?;
        // Verify the source graph before copying. Recovery is allowed to
        // perform full scans; the ordinary commit path is not.
        let source_full = if source.allocation.is_some() {
            let (roots, graph) = source.scan_graph(source_backend)?;
            if roots[source_slot] != Some(root) {
                return Err(corrupt("repair source root is not fully readable"));
            }
            Some(graph)
        } else {
            None
        };
        let graph = source_full.as_ref().unwrap_or(&source.graph);
        // A stale replica normally shares most of its authenticated graph
        // with the selected root. Reuse verified local subtrees by logical
        // digest instead of allocating a second copy of the entire tree.
        // Both retained roots remain protected until publication.
        let (_, target_graph) = self.scan_graph(backend)?;
        let mut local = BTreeMap::<Hash, Vec<&GraphPage>>::new();
        for entry in target_graph.values() {
            local.entry(entry.ptr.hash).or_default().push(entry);
        }
        let keep = (0..2)
            .filter(|&slot| self.roots[slot].is_some())
            .max_by_key(|&slot| (self.is_certified(slot), self.roots[slot].unwrap().txid))
            .unwrap_or(1);
        let prepared = self.prepare_with(
            backend,
            keep,
            root.txid,
            root.physical.map(|p| p.features),
            // A repair publishes in place and must be able to use the reserve.
            true,
            |plan| {
                root.tree
                    .map(|ptr| plan.copy_tree(source_backend, source, graph, &local, ptr))
                    .transpose()
            },
        )?;
        if prepared.root.identity() != root.identity() {
            return Err(corrupt("repair changed the logical metadata root"));
        }
        Ok(prepared)
    }

    pub(super) fn prepare(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        txid: u64,
        changes: &TreeChanges<K>,
        snapshot: Option<&super::SnapshotEdit<K>>,
        allow_reserve: bool,
    ) -> Result<Prepared> {
        let root = self.roots[slot].ok_or_else(|| corrupt("missing base root"))?;
        self.prepare_with(
            backend,
            slot,
            txid,
            root.physical.map(|p| p.features),
            allow_reserve,
            |plan| {
                if K::PERSISTENT_ALLOCATOR {
                    plan.update_catalog(root.tree, changes, snapshot, root.txid)
                } else if root.tree.is_none() {
                    plan.build_empty(changes)
                } else {
                    let mut tree = root.tree;
                    for (key, value) in changes {
                        tree = plan.update_root(
                            tree,
                            key.clone(),
                            value.as_deref().map(EditValue::Bytes),
                        )?;
                    }
                    Ok(tree)
                }
            },
        )
    }

    pub(super) fn prepare_feature_upgrade(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        txid: u64,
        features: MetadataFeatures,
    ) -> Result<Prepared> {
        let root = self.roots[slot].ok_or_else(|| corrupt("missing feature upgrade base"))?;
        // No existing page is rewritten. The next ordinary COW transaction
        // can use the new algorithm only after the feature root is certified.
        self.prepare_with(
            backend,
            slot,
            txid,
            Some(features),
            false,
            |_| Ok(root.tree),
        )
    }

    fn prepare_with(
        &self,
        backend: &dyn StorageBackend,
        keep: usize,
        txid: u64,
        features: Option<MetadataFeatures>,
        allow_reserve: bool,
        build: impl FnOnce(&mut Plan<'_, K>) -> Result<Option<Ptr>>,
    ) -> Result<Prepared> {
        if !self.headers_complete {
            return Err(corrupt("metadata member has incomplete recovery evidence"));
        }
        if !self.allocator_heads_valid.iter().all(|valid| *valid) {
            return Err(corrupt("member physical allocator head is damaged"));
        }
        let reads_before = self
            .allocation
            .as_ref()
            .map_or(0, AllocationMap::read_calls);
        let fast = self.allocation.is_some() && self.paired(keep);
        let rebuilt = if self.allocation.is_some() && !fast {
            let (roots, graph) = self.scan_graph(backend)?;
            if roots[keep] != self.roots[keep] {
                return Err(corrupt("base metadata graph failed recovery validation"));
            }
            Some((roots, graph))
        } else {
            None
        };
        let fallback_free = rebuilt.as_ref().map(|(_, graph)| {
            let backed = backend
                .metadata_page_limit(&self.data.disk_id, self.data.offset + self.data.length)
                .unwrap_or(self.data.pages())
                .min(self.data.pages());
            FreePages::from_graph(backed, graph)
        });
        // Resume next-fit at the highest page this handle already staged.
        // The allocator root changes on every commit, so the floor is keyed on
        // the arena geometry instead: reclaim or compaction can retire the
        // address space and reset the hint. It is only a search floor, never
        // an authority -- every candidate still comes from the authenticated
        // allocator, so a stale value cannot hand out an allocated page.
        let geometry = fast.then(|| {
            let arena = self
                .allocation
                .as_ref()
                .map(|map| map.arena_identity())
                .unwrap_or_default();
            arena
        });
        let resume = match geometry {
            Some(geometry) => {
                let mut known = self.alloc_hint_base.lock();
                let same = *known == Some(geometry);
                *known = Some(geometry);
                same
            }
            None => false,
        };
        let floor = if resume {
            self.alloc_hint.load(std::sync::atomic::Ordering::Relaxed)
        } else {
            RESERVED_PAGES
        };
        let free = if fast {
            FreeCursor::Persistent {
                map: self.allocation.as_ref().unwrap(),
                root: self.allocator_root(keep),
                next: floor,
                buffer: VecDeque::new(),
                wrapped: false,
            }
        } else {
            FreeCursor::Resident(Box::new(
                fallback_free.as_ref().unwrap_or(&self.free).iter(),
            ))
        };
        let mut plan = Plan {
            member: self,
            backend,
            free,
            recycled: Vec::new(),
            pages: BTreeMap::new(),
            decoded: BTreeMap::new(),
            reads: 0,
            high_water: floor,
            digest: features.map_or(PageDigest::Blake3, MetadataFeatures::page_digest),
        };
        let tree = build(&mut plan)?;
        self.alloc_hint
            .fetch_max(plan.high_water, std::sync::atomic::Ordering::Relaxed);
        let pages_staged = plan.pages.len();
        let mut prepared = Prepared {
            slot: 1 - keep,
            root: Root {
                txid,
                tree,
                physical: features.map(|features| PhysicalState {
                    features,
                    ..Default::default()
                }),
            },
            pages: plan.pages,
            pages_staged,
            reads: plan.reads,
            allocation: None,
            body_written: false,
        };
        if let Some(map) = &self.allocation {
            self.prepare_allocator(backend, map, keep, rebuilt.as_ref(), &mut prepared)?;
            prepared.reads += map.read_calls().saturating_sub(reads_before);
        } else {
            self.validate_plan(&prepared)?;
        }
        // Keep a reclamation reserve that ordinary growth cannot consume. A
        // transaction that replaces the retained root may still proceed when
        // it releases at least as many pages as it stages: that is exactly the
        // commit that repays a preceding deletion.
        let (reserve, free) = self.reclaim_budget(backend, keep)?;
        let staged_free = free.saturating_sub(prepared.pages.len() as u64);
        if staged_free < reserve {
            // The new authenticated allocator aggregate includes the pages
            // released by replacing the older root. No extra graph walk is
            // needed on the production path, even at the space boundary.
            let remaining = match (&self.allocation, &prepared.allocation) {
                (Some(map), Some(allocation)) => map.backed_free(backend, allocation.root())?,
                _ => staged_free.saturating_add(self.releasing_by_replacing(1 - keep, keep)),
            };
            if remaining < RECLAIM_FLOOR_PAGES
                || (!allow_reserve && remaining < reserve && remaining < free)
            {
                return Err(ArgosError::DiskFull {
                    disk_id: self.arena.disk_id.clone(),
                    required: PAGE_SIZE as u64,
                    available: remaining.saturating_mul(PAGE_SIZE as u64),
                });
            }
        }
        Ok(prepared)
    }

    /// Free pages left after staging this commit, plus the reserve that must be
    /// kept for reclamation. A fast (allocator-backed) member answers from the
    /// authenticated free aggregate; the resident cursor counts its own free
    /// list.
    fn reclamation_reserve(&self, backend: &dyn StorageBackend) -> u64 {
        // The allocator starts after the *data* arena, not after the
        // enclosing virtual arena (which also contains the allocator map).
        let backed = backend
            .metadata_page_limit(&self.data.disk_id, self.data.offset + self.data.length)
            .unwrap_or(self.data.pages())
            .min(self.data.pages());
        reclaim_reserve_pages(backed)
    }

    pub(super) fn growth_free(
        &self,
        backend: &dyn StorageBackend,
        identity: (u64, Hash),
    ) -> Result<Option<u64>> {
        Ok(self
            .backed_free(backend, identity)?
            .map(|free| free.saturating_sub(self.reclamation_reserve(backend))))
    }

    fn reclaim_budget(&self, backend: &dyn StorageBackend, keep: usize) -> Result<(u64, u64)> {
        let remaining = match &self.allocation {
            Some(map) => map.backed_free(backend, self.allocator_root(keep))?,
            None => self.free.iter().count() as u64,
        };
        Ok((self.reclamation_reserve(backend), remaining))
    }

    fn prepare_allocator(
        &self,
        backend: &dyn StorageBackend,
        map: &AllocationMap,
        keep: usize,
        rebuilt: Option<&([Option<Root>; 2], Graph)>,
        plan: &mut Prepared,
    ) -> Result<()> {
        let base = self.allocator_root(keep);
        let retained = self.allocator_root(1 - keep);
        map.open_root(backend, base)?;
        map.open_root(backend, retained)?;
        let roots = rebuilt.map_or(&self.roots, |(roots, _)| roots);
        let mut counts = BTreeMap::<u64, u32>::new();
        if let Some((_, graph)) = rebuilt {
            // An interrupted root publication can invalidate the exact
            // allocator/alternate pairing. Rebuild counts conservatively
            // from both actually intact logical roots, clearing stale
            // entries only after scanning those graphs successfully.
            for page in map.allocated_entries(backend, base)?.into_keys() {
                counts.insert(page, 0);
            }
            for (&page, entry) in graph {
                counts.insert(
                    page,
                    u32::try_from(entry.refs)
                        .map_err(|_| corrupt("physical reference count overflow"))?,
                );
            }
        }
        if rebuilt.is_none() {
            let pages: BTreeSet<_> = plan
                .pages
                .keys()
                .copied()
                .chain(
                    plan.pages
                        .values()
                        .flat_map(|page| page.children.iter().map(|ptr| ptr.page)),
                )
                .chain(plan.root.tree.map(|ptr| ptr.page))
                .chain(
                    roots[plan.slot]
                        .and_then(|root| root.tree)
                        .map(|ptr| ptr.page),
                )
                .collect();
            counts = map.reference_counts(backend, base, &pages)?;
        }
        let load = |counts: &mut BTreeMap<u64, u32>, page: u64| -> Result<u32> {
            if page < RESERVED_PAGES || page >= self.data.pages() {
                return Err(corrupt("logical pointer outside certified data arena"));
            }
            if let Some(&count) = counts.get(&page) {
                return Ok(count);
            }
            let count = if rebuilt.is_some() {
                0
            } else {
                map.reference_count(backend, base, page)?
            };
            counts.insert(page, count);
            Ok(count)
        };
        let mut identities = BTreeMap::new();
        for (&page, staged) in &plan.pages {
            if staged.ptr.page != page || load(&mut counts, page)? != 0 {
                return Err(corrupt(
                    "certified plan attempted to overwrite referenced page",
                ));
            }
            identities.insert(page, staged.ptr.hash);
        }
        // A staged page contributes outgoing references once. The root adds
        // one additional incoming reference. Existing nodes already own their
        // outgoing references, so untouched subtrees are never traversed.
        for ptr in plan
            .pages
            .values()
            .flat_map(|page| page.children.iter().copied())
            .chain(plan.root.tree)
        {
            if identities
                .insert(ptr.page, ptr.hash)
                .is_some_and(|hash| hash != ptr.hash)
            {
                return Err(corrupt(
                    "certified plan has conflicting physical page identities",
                ));
            }
            let count = load(&mut counts, ptr.page)?;
            if let Some(staged) = plan.pages.get(&ptr.page) {
                if staged.ptr != ptr {
                    return Err(corrupt("certified staged reference mismatch"));
                }
            } else if count == 0 {
                return Err(corrupt("certified plan references an unallocated page"));
            }
            counts.insert(
                ptr.page,
                count
                    .checked_add(1)
                    .ok_or_else(|| corrupt("physical reference count overflow"))?,
            );
        }
        if plan
            .pages
            .keys()
            .any(|page| counts.get(page).copied().unwrap_or(0) == 0)
        {
            return Err(corrupt("certified plan has unreachable staged page"));
        }
        // Release only the overwritten root after adding the new edges.
        // A zero transition is the only reason to read/release descendants.
        let mut pending: Vec<_> = roots[plan.slot]
            .and_then(|root| root.tree)
            .into_iter()
            .collect();
        while let Some(ptr) = pending.pop() {
            if identities
                .insert(ptr.page, ptr.hash)
                .is_some_and(|hash| hash != ptr.hash)
            {
                return Err(corrupt("certified retired page identity mismatch"));
            }
            let count = load(&mut counts, ptr.page)?
                .checked_sub(1)
                .ok_or_else(|| corrupt("physical reference count underflow"))?;
            counts.insert(ptr.page, count);
            if count == 0 {
                let (node, reads) = self.read_plan_node(backend, ptr)?;
                plan.reads += reads;
                let children = node.children();
                if rebuilt.is_none() {
                    let missing = children
                        .iter()
                        .map(|ptr| ptr.page)
                        .filter(|page| !counts.contains_key(page))
                        .collect();
                    counts.extend(map.reference_counts(backend, base, &missing)?);
                }
                pending.extend(children);
            }
        }
        let allocation = map.prepare(backend, base, retained, &counts)?;
        plan.root.physical = Some(PhysicalState {
            allocator: allocation.root(),
            retained: roots[keep].map_or([0; 32], Root::local_identity),
            features: plan
                .root
                .physical
                .ok_or_else(|| corrupt("missing certified feature set"))?
                .features,
        });
        plan.allocation = Some(allocation);
        Ok(())
    }

    /// Pages reachable from the root this commit replaces but not from the
    /// retained current root. Publishing a new root releases exactly this
    /// set once it is durable.
    fn releasing_by_replacing(&self, old_slot: usize, current_slot: usize) -> u64 {
        fn reachable<K: TreeKey>(member: &Member<K>, slot: usize) -> BTreeSet<u64> {
            let mut seen = BTreeSet::new();
            let mut pending = member.roots[slot]
                .and_then(|root| root.tree)
                .into_iter()
                .collect::<Vec<_>>();
            while let Some(ptr) = pending.pop() {
                if !seen.insert(ptr.page) {
                    continue;
                }
                if let Some(page) = member.graph.get(&ptr.page) {
                    pending.extend(page.children.iter().copied());
                }
            }
            seen
        }
        let replaced = reachable(self, old_slot);
        if replaced.is_empty() {
            return 0;
        }
        let retained = reachable(self, current_slot);
        replaced.difference(&retained).count() as u64
    }

    fn validate_plan(&self, plan: &Prepared) -> Result<()> {
        let mut incoming = BTreeMap::new();
        for (&id, page) in &plan.pages {
            if !self.free.contains(&id) || page.ptr.page != id {
                return Err(corrupt("metadata plan attempted to overwrite a live page"));
            }
            incoming.insert(id, 0usize);
        }
        for child in plan
            .pages
            .values()
            .flat_map(|page| &page.children)
            .copied()
            .chain(plan.root.tree)
        {
            if let Some(page) = plan.pages.get(&child.page) {
                if page.ptr != child {
                    return Err(corrupt("metadata plan has stale staged reference"));
                }
                *incoming.get_mut(&child.page).unwrap() += 1;
            } else if self
                .graph
                .get(&child.page)
                .is_none_or(|page| page.ptr != child)
            {
                return Err(corrupt("metadata plan has missing live reference"));
            }
        }
        if incoming.values().any(|refs| *refs != 1) {
            return Err(corrupt(
                "metadata plan contains unreachable or shared new pages",
            ));
        }
        Ok(())
    }

    pub(super) fn write_body(&self, backend: &dyn StorageBackend, plan: &Prepared) -> Result<()> {
        if plan.body_written {
            return Ok(());
        }
        // Logical pages and physical allocator pages are disjoint COW regions.
        // Neither can be referenced by a new root until both have passed the
        // same durability barrier and independent readback verification.
        const MAX_BATCH: usize = 256;
        let writes = plan
            .pages
            .iter()
            .map(|(&id, page)| Ok((self.arena.offset_of(id)?, page.bytes.as_slice())))
            .collect::<Result<Vec<_>>>()?;
        if let Some(cache) = self.plan_cache.lock().as_mut() {
            for id in plan.pages.keys() {
                cache.remove(id);
            }
        }
        backend.write_batch(&self.arena.disk_id, &writes)?;
        let allocation = plan
            .allocation
            .as_ref()
            .map(|allocation| {
                let map = self
                    .allocation
                    .as_ref()
                    .ok_or_else(|| corrupt("missing certified allocation map"))?;
                map.stage_prepared(backend, allocation)?;
                Ok::<_, ArgosError>((map, allocation))
            })
            .transpose()?;
        if !writes.is_empty()
            || allocation
                .as_ref()
                .is_some_and(|(_, p)| p.pages_written() != 0)
        {
            backend.flush_device(&self.arena.disk_id)?;
        }
        let mut actual = Vec::new();
        let mut start = 0;
        while start < writes.len() {
            let offset = writes[start].0;
            let mut end = start + 1;
            while end < writes.len()
                && end - start < MAX_BATCH
                && writes[end].0 == offset + ((end - start) * PAGE_SIZE) as u64
            {
                end += 1;
            }
            actual.resize((end - start) * PAGE_SIZE, 0);
            backend.read_at(&self.arena.disk_id, offset, &mut actual)?;
            if actual
                .as_chunks::<PAGE_SIZE>()
                .0
                .iter()
                .zip(&writes[start..end])
                .any(|(got, (_, expected))| got != *expected)
            {
                return Err(ArgosError::Checksum(format!(
                    "metadata body readback mismatch on {}",
                    self.arena.disk_id
                )));
            }
            start = end;
        }
        if let Some((map, allocation)) = allocation {
            map.verify_prepared(backend, allocation)?;
        }
        Ok(())
    }

    /// Stage and verify the body before publishing any replica root.
    /// Allocator-backed publication no longer needs the logical page bytes.
    pub(super) fn stage_body(
        &self,
        backend: &dyn StorageBackend,
        plan: &mut Prepared,
    ) -> Result<()> {
        self.write_body(backend, plan)?;
        if self.allocation.is_some() {
            plan.pages.clear();
        }
        plan.body_written = true;
        Ok(())
    }

    pub(super) fn publish(
        &mut self,
        backend: &dyn StorageBackend,
        namespace: Hash,
        plan: Prepared,
    ) -> Result<CommitIo> {
        let bytes = plan.root.encode::<K>(
            super::member_identity(namespace, &self.arena.disk_id),
            self.arena.pages(),
            false,
        );
        self.arena.write(backend, plan.slot as u64, &bytes)?;
        backend.flush_device(&self.arena.disk_id)?;
        if self.arena.read(backend, plan.slot as u64)? != bytes {
            return Err(ArgosError::Checksum(format!(
                "metadata root readback mismatch on {}",
                self.arena.disk_id
            )));
        }
        let allocator_pages = plan
            .allocation
            .as_ref()
            .map_or(0, PreparedAllocation::pages_written);
        let io = CommitIo {
            pages_read: plan.reads + plan.pages_staged + allocator_pages + 1,
            pages_written: plan.pages_staged + allocator_pages + 1,
        };
        self.headers[plan.slot] = Some(plan.root);
        if self.allocation.is_some() {
            self.roots[plan.slot] = Some(plan.root);
            self.allocator_heads_valid[plan.slot] = true;
            self.graph.clear();
            self.free = FreePages::default();
            return Ok(io);
        }
        // Only after the replacement root is durable can the retired root
        // release references. All pages reachable from the other root remain
        // allocated, including those shared by both trees.
        for (id, page) in plan.pages {
            self.free.remove(&id);
            self.graph.insert(
                id,
                GraphPage {
                    ptr: page.ptr,
                    children: page.children,
                    refs: 0,
                },
            );
        }
        // Walk only newly allocated pages; existing pages already own their
        // outgoing edges. Increment before releasing the overwritten root.
        let mut pending = plan.root.tree.into_iter().collect::<Vec<_>>();
        while let Some(ptr) = pending.pop() {
            let page = self
                .graph
                .get_mut(&ptr.page)
                .expect("validated metadata graph");
            if page.refs == 0 {
                pending.extend(page.children.iter().copied());
            }
            page.refs += 1;
        }
        if let Some(old) = self.roots[plan.slot]
            .replace(plan.root)
            .and_then(|root| root.tree)
        {
            let mut pending = vec![old];
            while let Some(ptr) = pending.pop() {
                let page = self
                    .graph
                    .get_mut(&ptr.page)
                    .expect("validated metadata graph");
                page.refs -= 1;
                if page.refs == 0 {
                    let page = self.graph.remove(&ptr.page).unwrap();
                    pending.extend(page.children);
                    self.free.insert(ptr.page);
                }
            }
        }
        Ok(io)
    }

    pub(super) fn certify(
        &mut self,
        backend: &dyn StorageBackend,
        namespace: Hash,
        identity: (u64, Hash),
    ) -> Result<()> {
        let slot = self
            .root_slot(identity)
            .ok_or_else(|| corrupt("cannot certify missing root"))?;
        self.certify_slot(backend, namespace, identity, slot)
    }

    /// Certify one specific root slot. Repair may have two local slots with
    /// the same logical identity while only the newly published slot has a
    /// readable allocator; the certificate belongs to that exact slot.
    pub(super) fn certify_slot(
        &mut self,
        backend: &dyn StorageBackend,
        namespace: Hash,
        identity: (u64, Hash),
        slot: usize,
    ) -> Result<()> {
        if !self.headers_complete {
            return Err(corrupt("member recovery evidence is incomplete"));
        }
        if !self.allocator_heads_valid[slot] {
            return Err(corrupt("member physical allocator head is damaged"));
        }
        let root = self.roots[slot]
            .filter(|root| root.identity() == identity)
            .ok_or_else(|| corrupt("cannot certify mismatched root"))?;
        let bytes = root.encode::<K>(
            super::member_identity(namespace, &self.arena.disk_id),
            self.arena.pages(),
            true,
        );
        self.arena.write(backend, slot as u64 + 2, &bytes)?;
        backend.flush_device(&self.arena.disk_id)?;
        if self.arena.read(backend, slot as u64 + 2)? != bytes {
            return Err(ArgosError::Checksum(format!(
                "metadata certificate readback mismatch on {}",
                self.arena.disk_id
            )));
        }
        self.certificates[slot] = Some(root);
        Ok(())
    }

    pub(super) fn get(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        key: &K,
    ) -> Result<Option<Vec<u8>>> {
        let mut next = self.roots[slot].and_then(|root| root.tree);
        while let Some(ptr) = next {
            match self.data.read_node::<K>(backend, ptr)? {
                Node::Branch { children, .. } => {
                    next = children
                        .get(children.partition_point(|(max, _)| max < key))
                        .map(|(_, ptr)| *ptr);
                }
                Node::Leaf(mut entries) => {
                    return entries
                        .binary_search_by(|(candidate, _)| candidate.cmp(key))
                        .ok()
                        .map(|index| {
                            self.arena
                                .read_value::<K>(backend, entries.swap_remove(index).1)
                        })
                        .transpose();
                }
                Node::Blob { .. } | Node::Catalog(_) => {
                    return Err(corrupt("metadata lookup encountered invalid page"))
                }
            }
        }
        Ok(None)
    }

    pub(super) fn scan(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        window: &super::ScanWindow<K>,
    ) -> Result<super::ScanPage<K>> {
        let root = self.roots[slot].ok_or_else(|| corrupt("missing scan root"))?;
        self.data.scan_window_with(root, window, false, |ptr| {
            self.read_plan_node(backend, ptr).map(|(node, _)| node)
        })
    }

    pub(super) fn seek_first(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        window: &super::ScanWindow<K>,
    ) -> Result<Option<(K, Vec<u8>)>> {
        let root = self.roots[slot].ok_or_else(|| corrupt("missing seek root"))?;
        Ok(self
            .data
            .scan_window_with(root, window, true, |ptr| {
                self.read_plan_node(backend, ptr).map(|(node, _)| node)
            })?
            .records
            .pop())
    }

    pub(super) fn scan_snapshot(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
        key: &K,
        window: &super::ScanWindow<K>,
    ) -> Result<super::ScanPage<K>> {
        let current =
            self.roots[slot].ok_or_else(|| corrupt("missing current snapshot catalog"))?;
        let Some(ptr) = current.tree else {
            return Err(ArgosError::NotFound("snapshot".into()));
        };
        let Node::Catalog(roots) = self.data.read_node::<K>(backend, ptr)? else {
            return Err(corrupt("missing certified catalog"));
        };
        let mut next = roots
            .into_iter()
            .find(|(domain, _)| *domain == super::SNAPSHOT_DOMAIN)
            .map(|(_, ptr)| ptr);
        let mut expected_level = None;
        let mut upper = None;
        while let Some(ptr) = next {
            let node = self.data.read_node::<K>(backend, ptr)?;
            if expected_level.is_some() && node.level() != expected_level
                || upper
                    .as_ref()
                    .is_some_and(|key| node.max_key().as_ref() != Some(key))
            {
                return Err(corrupt("invalid snapshot index path"));
            }
            match node {
                Node::Branch { level, children } => {
                    if children
                        .iter()
                        .any(|(key, _)| key.domain_id() != Some(super::SNAPSHOT_DOMAIN))
                    {
                        return Err(corrupt("invalid snapshot index domain"));
                    }
                    let child = children.get(children.partition_point(|(max, _)| max < key));
                    next = child.map(|(_, ptr)| *ptr);
                    upper = child.map(|(key, _)| key.clone());
                    expected_level = Some(level - 1);
                }
                Node::Leaf(mut entries) => {
                    let index = entries
                        .binary_search_by(|(candidate, _)| candidate.cmp(key))
                        .map_err(|_| ArgosError::NotFound("snapshot".into()))?;
                    let Value::Snapshot { txid, root } = entries.swap_remove(index).1 else {
                        return Err(corrupt("invalid snapshot record"));
                    };
                    if txid >= current.txid {
                        return Err(corrupt("snapshot references future generation"));
                    }
                    let Node::Catalog(catalog) = self.data.read_node::<K>(backend, root)? else {
                        return Err(corrupt("missing historical catalog"));
                    };
                    if catalog.iter().any(|(domain, _)| {
                        matches!(*domain, super::SNAPSHOT_DOMAIN | super::SNAPSHOT_PIN_DOMAIN)
                    }) {
                        return Err(corrupt("historical catalog contains snapshots"));
                    }
                    return self.data.scan_window(
                        backend,
                        Root {
                            txid,
                            tree: Some(root),
                            physical: None,
                        },
                        window,
                    );
                }
                _ => return Err(corrupt("invalid snapshot index node")),
            }
        }
        Err(ArgosError::NotFound("snapshot".into()))
    }

    pub(super) fn records(
        &self,
        backend: &dyn StorageBackend,
        slot: usize,
    ) -> Result<BTreeMap<K, Vec<u8>>> {
        let mut out = BTreeMap::new();
        let mut pending = self.roots[slot]
            .and_then(|root| root.tree)
            .into_iter()
            .collect::<Vec<_>>();
        while let Some(ptr) = pending.pop() {
            match self.data.read_node::<K>(backend, ptr)? {
                Node::Branch { children, .. } => {
                    pending.extend(children.into_iter().rev().map(|(_, ptr)| ptr))
                }
                Node::Catalog(roots) => pending.extend(roots.into_iter().rev().map(|(_, ptr)| ptr)),
                Node::Leaf(entries) => {
                    for (key, value) in entries {
                        if out
                            .insert(key, self.data.read_value::<K>(backend, value)?)
                            .is_some()
                        {
                            return Err(corrupt("duplicate metadata key"));
                        }
                    }
                }
                Node::Blob { .. } => {
                    return Err(corrupt("metadata traversal encountered overflow page"))
                }
            }
        }
        Ok(out)
    }
}
struct Staged {
    ptr: Ptr,
    bytes: Bytes,
    children: Vec<Ptr>,
}

pub(super) struct Prepared {
    pub(super) slot: usize,
    pub(super) root: Root,
    pages: BTreeMap<u64, Staged>,
    /// Number of logical pages staged, retained after the body is written and
    /// the page bytes are released so commit accounting stays accurate.
    pages_staged: usize,
    reads: usize,
    allocation: Option<PreparedAllocation>,
    /// True once `write_body` has durably staged this plan. A staged
    /// configuration can write each replica as soon as it is prepared instead
    /// of retaining every replica's pages until publication.
    body_written: bool,
}

impl Prepared {
    /// Physical body pages this replica plan will write, split between the
    /// logical tree and the persistent allocator. Used only for telemetry.
    pub(super) fn body_page_counts(&self) -> (usize, usize) {
        let allocator = self
            .allocation
            .as_ref()
            .map_or(0, PreparedAllocation::pages_written);
        (self.pages.len(), allocator)
    }
}

enum FreeCursor<'a> {
    Resident(Box<dyn Iterator<Item = u64> + 'a>),
    Persistent {
        map: &'a AllocationMap,
        root: AllocatorRoot,
        next: u64,
        buffer: VecDeque<u64>,
        /// A monotonic next-fit only ever moves forward, so a wrapped search
        /// must not restart indefinitely when the arena really is full.
        wrapped: bool,
    },
}

struct Plan<'a, K: TreeKey> {
    member: &'a Member<K>,
    backend: &'a dyn StorageBackend,
    free: FreeCursor<'a>,
    recycled: Vec<u64>,
    pages: BTreeMap<u64, Staged>,
    decoded: BTreeMap<u64, Node<K>>,
    reads: usize,
    /// Highest page this plan staged; persisted back by the caller.
    high_water: u64,
    digest: PageDigest,
}

#[derive(Clone, Copy)]
enum EditValue<'a> {
    Bytes(&'a [u8]),
    Snapshot { txid: u64, root: Ptr },
}

impl<K: TreeKey> Plan<'_, K> {
    fn read(&mut self, ptr: Ptr) -> Result<Node<K>> {
        if let Some(page) = self.pages.get(&ptr.page) {
            if page.ptr != ptr {
                return Err(corrupt("stale staged metadata reference"));
            }
            return self
                .decoded
                .get(&ptr.page)
                .cloned()
                .ok_or_else(|| corrupt("missing decoded staged page"));
        }
        let (node, reads) = self.member.read_plan_node(self.backend, ptr)?;
        self.reads += reads;
        Ok(node)
    }

    fn alloc(&mut self) -> Result<u64> {
        if let Some(page) = self.recycled.pop() {
            return Ok(page);
        }
        if let FreeCursor::Resident(iter) = &mut self.free {
            return iter.next().ok_or_else(|| self.disk_full());
        }
        if let FreeCursor::Persistent { buffer, .. } = &mut self.free {
            if let Some(page) = buffer.pop_front() {
                self.observe_high_water(page);
                return Ok(page);
            }
        }
        // Copies of the cursor state, so the staged set can be consulted
        // without holding a mutable borrow of the cursor.
        let (map, root, next, wrapped) = match &self.free {
            FreeCursor::Persistent {
                map,
                root,
                next,
                wrapped,
                ..
            } => (*map, *root, *next, *wrapped),
            FreeCursor::Resident(_) => return Err(self.disk_full()),
        };
        let mut search = next;
        let mut pages = map.free_window(self.backend, root, search, 128)?;
        let mut did_wrap = false;
        if pages.is_empty() && !wrapped && search > RESERVED_PAGES {
            // Reuse below the waterline before declaring the arena full:
            // freed pages can sit anywhere in the packed prefix and one
            // forward sweep from `RESERVED_PAGES` reaches them. Pages this
            // plan already staged are still unreferenced in the certified
            // base, so they have to be filtered out or the plan would stage
            // two nodes into one page.
            search = RESERVED_PAGES;
            did_wrap = true;
            pages = map
                .free_window(self.backend, root, search, 512)?
                .into_iter()
                .filter(|page| !self.pages.contains_key(page))
                .take(128)
                .collect();
        }
        if let Some(last) = pages.last() {
            search = *last + 1;
        }
        let page = {
            let FreeCursor::Persistent {
                next,
                wrapped: wrapped_flag,
                buffer,
                ..
            } = &mut self.free
            else {
                return Err(self.disk_full());
            };
            *next = search;
            *wrapped_flag |= did_wrap;
            buffer.extend(pages);
            buffer.pop_front()
        };
        let Some(page) = page else {
            return Err(self.disk_full());
        };
        self.observe_high_water(page);
        Ok(page)
    }

    fn observe_high_water(&mut self, page: u64) {
        if page > self.high_water {
            self.high_water = page;
        }
    }

    fn disk_full(&self) -> ArgosError {
        ArgosError::DiskFull {
            disk_id: self.member.arena.disk_id.clone(),
            required: PAGE_SIZE as u64,
            available: 0,
        }
    }

    fn store(&mut self, node: Node<K>, replace: Option<Ptr>) -> Result<Ptr> {
        self.store_with_digest(node, replace, self.digest)
    }

    fn store_with_digest(
        &mut self,
        node: Node<K>,
        replace: Option<Ptr>,
        digest: PageDigest,
    ) -> Result<Ptr> {
        let id = match replace.filter(|ptr| self.pages.contains_key(&ptr.page)) {
            Some(ptr) => ptr.page,
            None => self.alloc()?,
        };
        let (bytes, hash) = node.encode(digest)?;
        let ptr = Ptr { page: id, hash };
        self.pages.insert(
            id,
            Staged {
                ptr,
                bytes,
                children: node.children(),
            },
        );
        self.decoded.insert(id, node);
        Ok(ptr)
    }

    fn release_staged(&mut self, ptr: Ptr) {
        if self.pages.remove(&ptr.page).is_some() {
            self.decoded.remove(&ptr.page);
            self.recycled.push(ptr.page);
        }
    }

    fn value(&mut self, value: EditValue<'_>) -> Result<Value> {
        let bytes = match value {
            EditValue::Bytes(bytes) => bytes,
            EditValue::Snapshot { txid, root } => return Ok(Value::Snapshot { txid, root }),
        };
        if bytes.len() <= INLINE_MAX {
            return Ok(Value::Inline(bytes.to_vec()));
        }
        if bytes.len() > MAX_VALUE {
            return Err(ArgosError::FileTooLarge("paged metadata record".into()));
        }
        let mut next = None;
        for chunk in bytes.rchunks(BLOB_MAX) {
            next = Some(self.store(
                Node::Blob {
                    next,
                    data: chunk.to_vec(),
                },
                None,
            )?);
        }
        Ok(Value::Blob {
            len: bytes.len(),
            first: next.unwrap(),
        })
    }

    fn store_tree(&mut self, node: Node<K>, old: Option<Ptr>) -> Result<Vec<(K, Ptr)>> {
        if node.max_key().is_none() {
            if let Some(old) = old {
                self.release_staged(old);
            }
            return Ok(Vec::new());
        }
        if node.fits() {
            return Ok(vec![(node.max_key().unwrap(), self.store(node, old)?)]);
        }
        let (left, right) = node.split()?;
        Ok(vec![
            (left.max_key().unwrap(), self.store(left, old)?),
            (right.max_key().unwrap(), self.store(right, None)?),
        ])
    }

    fn store_tree_batch(&mut self, node: Node<K>, old: Option<Ptr>) -> Result<Vec<(K, Ptr)>> {
        if node.fits() {
            return self.store_tree(node, old);
        }
        let (left, right) = node.split()?;
        let mut result = self.store_tree_batch(left, old)?;
        result.extend(self.store_tree_batch(right, None)?);
        Ok(result)
    }

    /// Apply sorted, unique records to each affected leaf and ancestor once.
    /// Unmodified subtrees keep their exact authenticated pointers.
    fn update_batch(
        &mut self,
        ptr: Ptr,
        changes: &[(&K, &Option<Vec<u8>>)],
    ) -> Result<Vec<(K, Ptr)>> {
        let node = self.read(ptr)?;
        if changes.is_empty() {
            return Ok(vec![(
                node.max_key()
                    .ok_or_else(|| corrupt("missing metadata key"))?,
                ptr,
            )]);
        }
        match node {
            Node::Leaf(entries) => {
                let mut merged = entries.into_iter().collect::<BTreeMap<_, _>>();
                let mut modified = false;
                for &(key, value) in changes {
                    match value {
                        Some(bytes) => {
                            if matches!(merged.get(key), Some(Value::Inline(old)) if old == bytes) {
                                continue;
                            }
                            merged.insert(key.clone(), self.value(EditValue::Bytes(bytes))?);
                            modified = true;
                        }
                        None => {
                            modified |= merged.remove(key).is_some();
                        }
                    }
                }
                if !modified {
                    return Ok(vec![(
                        merged
                            .last_key_value()
                            .ok_or_else(|| corrupt("empty metadata leaf"))?
                            .0
                            .clone(),
                        ptr,
                    )]);
                }
                self.store_tree_batch(Node::Leaf(merged.into_iter().collect()), Some(ptr))
            }
            Node::Branch { level, children } => {
                let mut output = Vec::with_capacity(children.len());
                let mut remaining = changes;
                let mut modified = false;
                let mut rebalances = Vec::new();
                let count = children.len();
                for (i, (max, child)) in children.into_iter().enumerate() {
                    let n = if i + 1 == count {
                        remaining.len()
                    } else {
                        remaining.partition_point(|(key, _)| *key <= &max)
                    };
                    if n == 0 {
                        output.push((max, child));
                        continue;
                    }
                    let updates = &remaining[..n];
                    let replacement = self.update_batch(child, updates)?;
                    if replacement.as_slice() != [(max.clone(), child)] {
                        modified = true;
                        if updates.iter().any(|(_, v)| v.is_none()) && !replacement.is_empty() {
                            rebalances.push(output.len());
                        }
                    }
                    output.extend(replacement);
                    remaining = &remaining[n..];
                }
                if !modified {
                    return Ok(vec![(
                        output
                            .last()
                            .ok_or_else(|| corrupt("empty metadata branch"))?
                            .0
                            .clone(),
                        ptr,
                    )]);
                }
                // Descending positions keep earlier changed siblings stable.
                for index in rebalances.into_iter().rev() {
                    self.rebalance(&mut output, index)?;
                }
                self.store_tree_batch(
                    Node::Branch {
                        level,
                        children: output,
                    },
                    Some(ptr),
                )
            }
            _ => Err(corrupt("metadata batch encountered invalid page")),
        }
    }

    fn update_root_batch(
        &mut self,
        root: Ptr,
        changes: &[(&K, &Option<Vec<u8>>)],
    ) -> Result<Option<Ptr>> {
        let level = self
            .read(root)?
            .level()
            .ok_or_else(|| corrupt("invalid metadata tree root"))?;
        let mut updated = self.update_batch(root, changes)?;
        let mut level = level;
        while updated.len() > 1 {
            level = level
                .checked_add(1)
                .ok_or_else(|| corrupt("metadata tree height overflow"))?;
            updated = self.store_tree_batch(
                Node::Branch {
                    level,
                    children: updated,
                },
                None,
            )?;
        }
        let Some((_, mut ptr)) = updated.pop() else {
            return Ok(None);
        };
        while let Node::Branch { children, .. } = self.read(ptr)? {
            if children.len() != 1 {
                break;
            }
            self.release_staged(ptr);
            ptr = children[0].1;
        }
        Ok(Some(ptr))
    }

    // Merge or redistribute underfull siblings on deletion. Only the local
    // neighbors of a changed path are touched; no global compaction pass.
    fn rebalance(&mut self, children: &mut Vec<(K, Ptr)>, index: usize) -> Result<()> {
        if children.len() < 2 {
            return Ok(());
        }
        let index = index.min(children.len() - 1);
        let node = self.read(children[index].1)?;
        if node.used() >= NODE_CAPACITY / 3 {
            return Ok(());
        }
        let left = if index == 0 { 0 } else { index - 1 };
        let right = left + 1;
        let combined = if index == left {
            node.combine(self.read(children[right].1)?)?
        } else {
            self.read(children[left].1)?.combine(node)?
        };
        self.release_staged(children[left].1);
        self.release_staged(children[right].1);
        let replacement = self.store_tree(combined, None)?;
        children.splice(left..=right, replacement);
        Ok(())
    }

    fn update(&mut self, ptr: Ptr, key: K, value: Option<EditValue<'_>>) -> Result<Vec<(K, Ptr)>> {
        match self.read(ptr)? {
            Node::Leaf(mut entries) => {
                match (
                    entries.binary_search_by(|(candidate, _)| candidate.cmp(&key)),
                    value,
                ) {
                    (Ok(index), Some(bytes)) => {
                        // Changes are unique per transaction, so no replaced
                        // overflow chain can have been allocated by this plan.
                        if matches!((&entries[index].1,bytes), (Value::Inline(old),EditValue::Bytes(bytes)) if old == bytes)
                        {
                            return Ok(vec![(entries.last().unwrap().0.clone(), ptr)]);
                        }
                        entries[index].1 = self.value(bytes)?;
                    }
                    (Ok(index), None) => {
                        entries.remove(index);
                    }
                    (Err(index), Some(bytes)) => entries.insert(index, (key, self.value(bytes)?)),
                    (Err(_), None) => return Ok(vec![(entries.last().unwrap().0.clone(), ptr)]),
                }
                self.store_tree(Node::Leaf(entries), Some(ptr))
            }
            Node::Branch {
                level,
                mut children,
            } => {
                let index = children
                    .partition_point(|(max, _)| max < &key)
                    .min(children.len() - 1);
                let old = children[index].clone();
                let replacement = self.update(old.1, key, value)?;
                if replacement.as_slice() == [old] {
                    return Ok(vec![(children.last().unwrap().0.clone(), ptr)]);
                }
                children.splice(index..index + 1, replacement);
                if value.is_none() {
                    self.rebalance(&mut children, index)?;
                }
                self.store_tree(Node::Branch { level, children }, Some(ptr))
            }
            Node::Blob { .. } | Node::Catalog(_) => {
                Err(corrupt("metadata update encountered invalid page"))
            }
        }
    }

    // Copy the exact authenticated tree shape rather than rebuilding from
    // keys (which could change the logical digest). An explicit postorder
    // stack also handles long overflow chains without recursive stack use.
    fn copy_tree(
        &mut self,
        source_backend: &dyn StorageBackend,
        source: &Member<K>,
        graph: &Graph,
        local: &BTreeMap<Hash, Vec<&GraphPage>>,
        root: Ptr,
    ) -> Result<Ptr> {
        let mut pending = vec![(root, false)];
        let mut translated = BTreeMap::<u64, Ptr>::new();
        let mut reused = BTreeSet::new();
        while let Some((ptr, expanded)) = pending.pop() {
            if let Some(existing) = translated.get(&ptr.page) {
                if existing.hash != ptr.hash {
                    return Err(corrupt("repair shared page identity mismatch"));
                }
                continue;
            }
            let entry = graph
                .get(&ptr.page)
                .filter(|entry| entry.ptr == ptr)
                .ok_or_else(|| corrupt("repair source graph changed"))?;
            if !expanded {
                pending.push((ptr, true));
                pending.extend(entry.children.iter().rev().map(|&child| (child, false)));
                continue;
            }
            // Equal digests do not imply the same physical node: separate
            // overflow chains can contain identical bytes. Preserve the
            // source graph's sharing exactly, and only reuse a local node
            // whose outgoing references match the translated children.
            let children = entry
                .children
                .iter()
                .map(|child| {
                    translated
                        .get(&child.page)
                        .copied()
                        .filter(|new| new.hash == child.hash)
                        .ok_or_else(|| corrupt("repair child translation missing"))
                })
                .collect::<Result<Vec<_>>>()?;
            if let Some(existing) = local.get(&ptr.hash).and_then(|candidates| {
                candidates
                    .iter()
                    .filter(|candidate| {
                        !reused.contains(&candidate.ptr.page) && candidate.children == children
                    })
                    .max_by_key(|candidate| candidate.ptr.page == ptr.page)
            }) {
                reused.insert(existing.ptr.page);
                translated.insert(ptr.page, existing.ptr);
                continue;
            }
            let bytes = source.data.read(source_backend, ptr.page)?;
            let digest = PageDigest::from_page::<K>(&bytes)?;
            let mut node = Node::<K>::decode(&bytes, ptr.hash)?;
            self.reads += 1;
            let replace = |child: &mut Ptr| -> Result<()> {
                *child = translated
                    .get(&child.page)
                    .copied()
                    .filter(|new| new.hash == child.hash)
                    .ok_or_else(|| corrupt("repair child translation missing"))?;
                Ok(())
            };
            match &mut node {
                Node::Branch { children, .. } => {
                    for (_, child) in children {
                        replace(child)?;
                    }
                }
                Node::Catalog(roots) => {
                    for (_, child) in roots {
                        replace(child)?;
                    }
                }
                Node::Leaf(entries) => {
                    for (_, value) in entries {
                        match value {
                            Value::Blob { first, .. } => replace(first)?,
                            Value::Snapshot { root, .. } => replace(root)?,
                            Value::Inline(_) => {}
                        }
                    }
                }
                Node::Blob { next, .. } => {
                    if let Some(child) = next {
                        replace(child)?;
                    }
                }
            }
            let new = self.store_with_digest(node, None, digest)?;
            if new.hash != ptr.hash {
                return Err(corrupt("repair changed a logical page digest"));
            }
            translated.insert(ptr.page, new);
        }
        translated
            .get(&root.page)
            .copied()
            .ok_or_else(|| corrupt("repair did not copy root"))
    }

    fn update_catalog(
        &mut self,
        root: Option<Ptr>,
        changes: &TreeChanges<K>,
        snapshot: Option<&super::SnapshotEdit<K>>,
        base_txid: u64,
    ) -> Result<Option<Ptr>> {
        let mut roots = match root {
            Some(ptr) => match self.read(ptr)? {
                Node::Catalog(roots) => roots.into_iter().collect::<BTreeMap<_, _>>(),
                _ => return Err(corrupt("certified transaction root is not a catalog")),
            },
            None => BTreeMap::new(),
        };
        let before = roots.clone();
        let mut grouped = BTreeMap::<u16, Vec<(&K, &Option<Vec<u8>>)>>::new();
        for (key, value) in changes {
            let domain = key
                .domain_id()
                .ok_or_else(|| corrupt("certified key missing domain"))?;
            grouped.entry(domain).or_default().push((key, value));
        }
        for (domain, changes) in grouped {
            let mut subtree = roots.get(&domain).copied();
            if let Some(root) = subtree {
                if changes.len() == 1 {
                    let (key, value) = changes[0];
                    subtree = self.update_root(
                        Some(root),
                        key.clone(),
                        value.as_deref().map(EditValue::Bytes),
                    )?;
                } else {
                    subtree = self.update_root_batch(root, &changes)?;
                }
            } else {
                subtree = self.build_empty(changes)?;
            }
            if let Some(ptr) = subtree {
                roots.insert(domain, ptr);
            } else {
                roots.remove(&domain);
            }
        }
        if let Some(edit) = snapshot {
            let (key, value) = match edit {
                super::SnapshotEdit::Create(key) => {
                    let captured = before
                        .iter()
                        .filter(|(domain, _)| {
                            !matches!(
                                **domain,
                                super::SNAPSHOT_DOMAIN | super::SNAPSHOT_PIN_DOMAIN
                            )
                        })
                        .map(|(&domain, &ptr)| (domain, ptr))
                        .collect::<Vec<_>>();
                    if captured.is_empty() {
                        return Err(ArgosError::Invalid(
                            "cannot snapshot an empty metadata catalog".into(),
                        ));
                    }
                    let historical = if !before.contains_key(&super::SNAPSHOT_DOMAIN)
                        && !before.contains_key(&super::SNAPSHOT_PIN_DOMAIN)
                    {
                        root.ok_or_else(|| corrupt("snapshot base missing"))?
                    } else {
                        self.store(Node::Catalog(captured), None)?
                    };
                    (
                        key,
                        Some(EditValue::Snapshot {
                            txid: base_txid,
                            root: historical,
                        }),
                    )
                }
                super::SnapshotEdit::Delete(key) => (key, None),
            };
            let snapshot_root = roots.get(&super::SNAPSHOT_DOMAIN).copied();
            if let Some(ptr) = self.update_root(snapshot_root, key.clone(), value)? {
                roots.insert(super::SNAPSHOT_DOMAIN, ptr);
            } else {
                roots.remove(&super::SNAPSHOT_DOMAIN);
            }
        }
        if roots == before {
            return Ok(root);
        }
        if roots.is_empty() {
            return Ok(None);
        }
        if roots.len() > NODE_CAPACITY / 42 {
            return Err(ArgosError::FileTooLarge(
                "certified root catalog capacity".into(),
            ));
        }
        self.store(Node::Catalog(roots.into_iter().collect()), root)
            .map(Some)
    }

    // Initial import is a bottom-up packed build, not N repeated COW path
    // rewrites. Later transactions retain the ordinary bounded path update.
    fn build_empty<'b>(
        &mut self,
        changes: impl IntoIterator<Item = (&'b K, &'b Option<Vec<u8>>)>,
    ) -> Result<Option<Ptr>>
    where
        K: 'b,
    {
        let mut leaves = Vec::new();
        let mut entries = Vec::new();
        let mut used = 0;
        for (key, value) in changes {
            let Some(bytes) = value else { continue };
            let value = self.value(EditValue::Bytes(bytes))?;
            let len = key.encoded_len() + value.encoded_len();
            if used + len > NODE_CAPACITY {
                leaves.extend(self.store_tree(Node::Leaf(std::mem::take(&mut entries)), None)?);
                used = 0;
            }
            entries.push((key.clone(), value));
            used += len;
        }
        if !entries.is_empty() {
            leaves.extend(self.store_tree(Node::Leaf(entries), None)?);
        }
        let mut level = 1;
        while leaves.len() > 1 {
            let mut parents = Vec::new();
            let mut children = Vec::new();
            let mut used = 0;
            for (key, ptr) in leaves {
                let len = key.encoded_len() + 40;
                if used + len > NODE_CAPACITY {
                    parents.extend(self.store_tree(
                        Node::Branch {
                            level,
                            children: std::mem::take(&mut children),
                        },
                        None,
                    )?);
                    used = 0;
                }
                children.push((key, ptr));
                used += len;
            }
            if !children.is_empty() {
                parents.extend(self.store_tree(Node::Branch { level, children }, None)?);
            }
            leaves = parents;
            level += 1;
        }
        Ok(leaves.first().map(|(_, ptr)| *ptr))
    }

    fn update_root(
        &mut self,
        root: Option<Ptr>,
        key: K,
        value: Option<EditValue<'_>>,
    ) -> Result<Option<Ptr>> {
        let Some(root) = root else {
            return match value {
                Some(bytes) => {
                    let value = self.value(bytes)?;
                    Ok(Some(self.store(Node::Leaf(vec![(key, value)]), None)?))
                }
                None => Ok(None),
            };
        };
        let level = self
            .read(root)?
            .level()
            .ok_or_else(|| corrupt("invalid metadata tree root"))?;
        let updated = self.update(root, key, value)?;
        match updated.as_slice() {
            [] => Ok(None),
            [(_, ptr)] => {
                let mut ptr = *ptr;
                while let Node::Branch { children, .. } = self.read(ptr)? {
                    if children.len() != 1 {
                        break;
                    }
                    self.release_staged(ptr);
                    ptr = children[0].1;
                }
                Ok(Some(ptr))
            }
            _ => Ok(Some(self.store(
                Node::Branch {
                    level: level + 1,
                    children: updated,
                },
                None,
            )?)),
        }
    }
}

#[cfg(test)]
mod free_page_tests {
    use super::*;

    #[test]
    fn huge_sparse_arena_uses_ranges_and_reclaims_holes() {
        let mut graph = Graph::new();
        for page in [4, 6, 999_999_999] {
            graph.insert(
                page,
                GraphPage {
                    ptr: Ptr {
                        page,
                        hash: [0; 32],
                    },
                    children: Vec::new(),
                    refs: 1,
                },
            );
        }
        let mut free = FreePages::from_graph(1_000_000_000, &graph);
        assert_eq!(free.0.len(), 2);
        assert_eq!(free.iter().take(4).collect::<Vec<_>>(), vec![5, 7, 8, 9]);
        assert!(!free.contains(&6));
        free.remove(&8);
        assert_eq!(free.0.len(), 3);
        assert!(!free.contains(&8));
        free.insert(6);
        free.insert(8);
        free.insert(4);
        free.insert(999_999_999);
        assert_eq!(free.0, BTreeMap::from([(4, 1_000_000_000)]));
    }
}
