//! Bounded-memory exhaustive audit of one published namespace view.
//!
//! The namespace tree is walked in key order and spilled to fixed-size
//! temporary tables (inodes, entries/children, orphans and quota memberships).
//! Joins then run sequentially or through the external sorter, so the audit
//! does not retain a map of every inode or namespace node in RAM.
use super::spool::{anonymous_temp_file, ExternalSorter, SortedCursor};
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::spill::DiskBitset;
use crate::storage::raw::paged_metadata::{
    objects::namespace::{self, NamespaceKind, NsBody, NsKey, NsRef, NsValue},
    TypedMetadata,
};
use crate::types::StorageTier;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;

use super::TierUsage;

const INODE_ROW: usize = 64;
const ENTRY_ROW: usize = 16;
const CHILD_INDEX_ROW: usize = 24;
const CHILD_ROW: usize = 8;
const ORPHAN_ROW: usize = 8;
const QUOTA_ACTUAL_ROW: usize = 24;

fn corrupt(message: &str) -> ArgosError {
    ArgosError::CorruptedMetadata(message.into())
}

struct TableWriter<'a> {
    writer: BufWriter<&'a File>,
    row_size: usize,
    rows: u64,
}

impl<'a> TableWriter<'a> {
    fn new(file: &'a File, row_size: usize) -> Self {
        Self {
            writer: BufWriter::new(file),
            row_size,
            rows: 0,
        }
    }

    fn push(&mut self, row: &[u8]) -> Result<()> {
        debug_assert_eq!(row.len(), self.row_size);
        self.writer.write_all(row)?;
        self.rows += 1;
        Ok(())
    }

    fn finish(&mut self) -> Result<u64> {
        self.writer.flush()?;
        Ok(self.rows)
    }
}

/// Fixed-size row table over an anonymous temporary file.
struct FixedTable {
    file: File,
    row_size: usize,
    rows: u64,
}

impl FixedTable {
    fn row_bytes_at(&self, index: u64) -> Result<Vec<u8>> {
        if index >= self.rows {
            return Err(corrupt("namespace audit table index out of range"));
        }
        let mut buf = vec![0u8; self.row_size];
        let offset = index
            .checked_mul(self.row_size as u64)
            .ok_or_else(|| corrupt("namespace audit table offset overflow"))?;
        self.file.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }

    fn cursor(&self) -> TableCursor<'_> {
        TableCursor {
            table: self,
            index: 0,
            buf: Vec::new(),
            buf_start: 0,
            buf_rows: 0,
        }
    }
}

struct TableCursor<'a> {
    table: &'a FixedTable,
    index: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_rows: u64,
}

impl TableCursor<'_> {
    fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.index >= self.table.rows {
            return Ok(None);
        }
        if self.index < self.buf_start || self.index >= self.buf_start + self.buf_rows {
            let per_page = (65536 / self.table.row_size).max(1) as u64;
            let count = (self.table.rows - self.index).min(per_page);
            let byte_len = usize::try_from(count * self.table.row_size as u64)
                .map_err(|_| corrupt("namespace audit table page overflow"))?;
            self.buf.resize(byte_len, 0);
            let offset = self
                .index
                .checked_mul(self.table.row_size as u64)
                .ok_or_else(|| corrupt("namespace audit table offset overflow"))?;
            self.table.file.read_exact_at(&mut self.buf, offset)?;
            self.buf_start = self.index;
            self.buf_rows = count;
        }
        let rel = usize::try_from((self.index - self.buf_start) * self.table.row_size as u64)
            .map_err(|_| corrupt("namespace audit table row overflow"))?;
        let row = self.buf[rel..rel + self.table.row_size].to_vec();
        self.index += 1;
        Ok(Some(row))
    }
}

#[derive(Clone, Copy)]
struct InodeRow {
    id: u64,
    kind: NamespaceKind,
    size: u64,
    parent: u64,
    links: u64,
    subdirs: u64,
    quota_limit: Option<u64>,
    quota_used: u64,
}

fn kind_byte(kind: NamespaceKind) -> u8 {
    match kind {
        NamespaceKind::Directory => 0,
        NamespaceKind::File => 1,
        NamespaceKind::Symlink => 2,
        NamespaceKind::Fifo => 3,
        NamespaceKind::CharDevice => 4,
        NamespaceKind::BlockDevice => 5,
        NamespaceKind::Socket => 6,
    }
}

fn byte_kind(byte: u8) -> Result<NamespaceKind> {
    match byte {
        0 => Ok(NamespaceKind::Directory),
        1 => Ok(NamespaceKind::File),
        2 => Ok(NamespaceKind::Symlink),
        3 => Ok(NamespaceKind::Fifo),
        4 => Ok(NamespaceKind::CharDevice),
        5 => Ok(NamespaceKind::BlockDevice),
        6 => Ok(NamespaceKind::Socket),
        _ => Err(corrupt("invalid namespace inode kind in audit table")),
    }
}

impl InodeRow {
    fn encode(&self) -> [u8; INODE_ROW] {
        let mut out = [0u8; INODE_ROW];
        out[0..8].copy_from_slice(&self.id.to_le_bytes());
        out[8] = kind_byte(self.kind);
        out[9..17].copy_from_slice(&self.size.to_le_bytes());
        out[17..25].copy_from_slice(&self.parent.to_le_bytes());
        out[25..33].copy_from_slice(&self.links.to_le_bytes());
        out[33..41].copy_from_slice(&self.subdirs.to_le_bytes());
        out[41] = u8::from(self.quota_limit.is_some());
        out[42..50].copy_from_slice(&self.quota_limit.unwrap_or(0).to_le_bytes());
        out[50..58].copy_from_slice(&self.quota_used.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != INODE_ROW {
            return Err(corrupt("truncated namespace inode audit row"));
        }
        let u64_at = |start: usize| -> u64 {
            u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap())
        };
        let quota_limit = match bytes[41] {
            0 => None,
            1 => Some(u64_at(42)),
            _ => return Err(corrupt("invalid quota marker in namespace audit row")),
        };
        Ok(Self {
            id: u64_at(0),
            kind: byte_kind(bytes[8])?,
            size: u64_at(9),
            parent: u64_at(17),
            links: u64_at(25),
            subdirs: u64_at(33),
            quota_limit,
            quota_used: u64_at(50),
        })
    }
}

fn encode_entry(parent: u64, child: u64) -> [u8; ENTRY_ROW] {
    let mut out = [0u8; ENTRY_ROW];
    out[0..8].copy_from_slice(&parent.to_le_bytes());
    out[8..16].copy_from_slice(&child.to_le_bytes());
    out
}

fn decode_entry(bytes: &[u8]) -> Result<(u64, u64)> {
    if bytes.len() != ENTRY_ROW {
        return Err(corrupt("truncated namespace entry audit row"));
    }
    Ok((
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
    ))
}

fn encode_u64(value: u64) -> [u8; 8] {
    value.to_le_bytes()
}

fn decode_u64(bytes: &[u8]) -> Result<u64> {
    if bytes.len() != 8 {
        return Err(corrupt("truncated namespace audit row"));
    }
    Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
}

pub(super) struct InodeTable {
    table: FixedTable,
}

impl InodeTable {
    pub(super) fn cursor(&self) -> InodeCursor<'_> {
        InodeCursor {
            cursor: self.table.cursor(),
            current: None,
            done: false,
        }
    }

    fn get(&self, id: u64) -> Result<Option<InodeRow>> {
        let mut lo = 0u64;
        let mut hi = self.table.rows;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let row = InodeRow::decode(&self.table.row_bytes_at(mid)?)?;
            match row.id.cmp(&id) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(row)),
            }
        }
        Ok(None)
    }
}

pub(super) struct InodeCursor<'a> {
    cursor: TableCursor<'a>,
    current: Option<InodeRow>,
    done: bool,
}

impl InodeCursor<'_> {
    fn next_row(&mut self) -> Result<Option<InodeRow>> {
        if self.done {
            return Ok(None);
        }
        match self.cursor.next()? {
            Some(bytes) => {
                let row = InodeRow::decode(&bytes)?;
                self.current = Some(row);
                Ok(Some(row))
            }
            None => {
                self.done = true;
                self.current = None;
                Ok(None)
            }
        }
    }

    fn advance_to(&mut self, id: u64) -> Result<Option<InodeRow>> {
        if let Some(row) = self.current {
            if row.id == id {
                return Ok(Some(row));
            }
            if row.id > id {
                return Ok(None);
            }
        }
        while !self.done {
            match self.cursor.next()? {
                Some(bytes) => {
                    let row = InodeRow::decode(&bytes)?;
                    if row.id < id {
                        continue;
                    }
                    self.current = Some(row);
                    return Ok((row.id == id).then_some(row));
                }
                None => {
                    self.done = true;
                    self.current = None;
                }
            }
        }
        Ok(None)
    }

    /// Validate one Block-tree leaf mapping against this view's inode stream.
    /// Block-tree entries are ordered by `(inode, offset)`, so the same inode
    /// cursor serves the whole view without random lookups.
    pub(super) fn check_mapping(
        &mut self,
        inode_id: u64,
        offset: u64,
        length: u64,
        namespace_block_size: u64,
    ) -> Result<()> {
        let row = self
            .advance_to(inode_id)?
            .ok_or_else(|| corrupt("Block mapping has no namespace inode"))?;
        if row.kind != NamespaceKind::File
            || !offset.is_multiple_of(namespace_block_size)
            || length > namespace_block_size
            || offset.checked_add(length).is_none_or(|end| end > row.size)
        {
            return Err(corrupt("Block mapping outside namespace file"));
        }
        Ok(())
    }
}

/// `children index` rows `(parent, first child row, count)` plus the matching
/// fixed-width child-id data table.
struct ChildrenIndex {
    index: FixedTable,
    data: FixedTable,
}

impl ChildrenIndex {
    fn range(&self, parent: u64) -> Result<Option<(u64, u64)>> {
        let mut lo = 0u64;
        let mut hi = self.index.rows;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let row = self.index.row_bytes_at(mid)?;
            let key = u64::from_le_bytes(row[0..8].try_into().unwrap());
            match key.cmp(&parent) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let offset = u64::from_le_bytes(row[8..16].try_into().unwrap());
                    let count = u64::from_le_bytes(row[16..24].try_into().unwrap());
                    let start = offset
                        .checked_div(CHILD_ROW as u64)
                        .ok_or_else(|| corrupt("invalid child index offset"))?;
                    if start
                        .checked_add(count)
                        .is_none_or(|end| end > self.data.rows)
                    {
                        return Err(corrupt("child index range out of bounds"));
                    }
                    return Ok(Some((start, count)));
                }
            }
        }
        Ok(None)
    }
}

fn frame_children(
    children: &ChildrenIndex,
    parent: u64,
    stack: &mut Vec<(u64, u64)>,
) -> Result<()> {
    if let Some((start, count)) = children.range(parent)? {
        if count > 0 {
            stack.push((start, count));
        }
    }
    Ok(())
}

fn visit_subtree_files(
    inodes: &InodeTable,
    children: &ChildrenIndex,
    root: u64,
    quota: u64,
    expected: &mut ExternalSorter,
) -> Result<()> {
    let mut stack = Vec::<(u64, u64)>::new();
    frame_children(children, root, &mut stack)?;
    while let Some((mut start, mut remaining)) = stack.pop() {
        while remaining > 0 {
            let child = decode_u64(&children.data.row_bytes_at(start)?)?;
            start += 1;
            remaining -= 1;
            let row = inodes
                .get(child)?
                .ok_or_else(|| corrupt("quota audit missing inode"))?;
            match row.kind {
                NamespaceKind::File => {
                    let mut entry = Vec::with_capacity(24);
                    entry.extend_from_slice(&child.to_be_bytes());
                    entry.extend_from_slice(&quota.to_be_bytes());
                    entry.extend_from_slice(&row.size.to_be_bytes());
                    expected.push(entry)?;
                }
                NamespaceKind::Directory => {
                    if remaining > 0 {
                        stack.push((start, remaining));
                    }
                    frame_children(children, child, &mut stack)?;
                    break;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn check_subdir_ledger(table: &FixedTable, mut subdirs: SortedCursor) -> Result<()> {
    let mut inodes = table.cursor();
    while let Some(bytes) = inodes.next()? {
        let row = InodeRow::decode(&bytes)?;
        let mut count = 0u64;
        while let Some(entry) = subdirs.peek() {
            let id = u64::from_be_bytes(
                entry[..8]
                    .try_into()
                    .map_err(|_| corrupt("invalid subdir audit row"))?,
            );
            if id < row.id {
                return Err(corrupt("directory subdirectory ledger mismatch"));
            }
            if id != row.id {
                break;
            }
            subdirs.take()?;
            count = count
                .checked_add(1)
                .ok_or_else(|| corrupt("directory subdir audit overflow"))?;
        }
        if count != row.subdirs {
            return Err(corrupt("directory subdirectory ledger mismatch"));
        }
    }
    if subdirs.peek().is_some() {
        return Err(corrupt("directory subdirectory ledger mismatch"));
    }
    Ok(())
}

/// Result of auditing one namespace view: its live tier summary (when asked)
/// and the inode table retained to cross-check this view's Block tree.
pub(super) struct ViewAudit {
    pub tiers: BTreeMap<StorageTier, TierUsage>,
    pub inodes: InodeTable,
}

pub(super) fn audit_view(
    tree: &TypedMetadata,
    root: &NsRef,
    collect_tiers: bool,
) -> Result<ViewAudit> {
    let inode_file = anonymous_temp_file()?;
    let entry_file = anonymous_temp_file()?;
    let child_index_file = anonymous_temp_file()?;
    let child_data_file = anonymous_temp_file()?;
    let orphan_file = anonymous_temp_file()?;
    let quota_actual_file = anonymous_temp_file()?;

    let mut inode_w = TableWriter::new(&inode_file, INODE_ROW);
    let mut entry_w = TableWriter::new(&entry_file, ENTRY_ROW);
    let mut child_index_w = TableWriter::new(&child_index_file, CHILD_INDEX_ROW);
    let mut child_data_w = TableWriter::new(&child_data_file, CHILD_ROW);
    let mut orphan_w = TableWriter::new(&orphan_file, ORPHAN_ROW);
    let mut quota_actual_w = TableWriter::new(&quota_actual_file, QUOTA_ACTUAL_ROW);

    let mut edge_sorter = ExternalSorter::new();
    let mut tiers = BTreeMap::<StorageTier, TierUsage>::new();
    let mut max_inode_id = 0u64;
    let mut root_valid = false;
    let mut previous_key: Option<NsKey> = None;
    let mut current_parent: Option<u64> = None;
    let mut current_children_start = 0u64;
    let mut current_children_count = 0u64;

    let mut stack = vec![root.clone()];
    while let Some(ptr) = stack.pop() {
        let node = namespace::verify_node_for_audit(tree, &ptr)?;
        match node.body {
            NsBody::Branch(children) => {
                for child in children.into_iter().rev() {
                    stack.push(child);
                }
            }
            NsBody::Leaf(records) => {
                for (key, value) in records {
                    if let Some(previous) = &previous_key {
                        if key <= *previous {
                            return Err(corrupt("duplicate or out-of-order namespace audit key"));
                        }
                    }
                    previous_key = Some(key.clone());
                    match (key, value) {
                        (NsKey::Inode(id), NsValue::Inode(inode)) => {
                            if inode.id != id {
                                return Err(corrupt("namespace inode identity mismatch"));
                            }
                            if id == 1 {
                                root_valid = inode.kind == NamespaceKind::Directory
                                    && inode.parent == 1
                                    && inode.links == 1;
                            }
                            max_inode_id = max_inode_id.max(id);
                            let row = InodeRow {
                                id,
                                kind: inode.kind,
                                size: inode.size,
                                parent: inode.parent,
                                links: inode.links,
                                subdirs: inode.subdirs,
                                quota_limit: inode.quota_limit,
                                quota_used: inode.quota_used,
                            };
                            inode_w.push(&row.encode())?;
                            if collect_tiers {
                                let entry = tiers.entry(inode.storage_class).or_default();
                                entry.inodes = entry.inodes.saturating_add(1);
                                entry.logical_bytes =
                                    entry.logical_bytes.saturating_add(inode.size);
                            }
                        }
                        (NsKey::Entry(parent, _), NsValue::Entry(child)) => {
                            if current_parent != Some(parent) {
                                if let Some(previous) = current_parent {
                                    let mut row = [0u8; CHILD_INDEX_ROW];
                                    row[0..8].copy_from_slice(&previous.to_le_bytes());
                                    row[8..16]
                                        .copy_from_slice(&current_children_start.to_le_bytes());
                                    row[16..24]
                                        .copy_from_slice(&current_children_count.to_le_bytes());
                                    child_index_w.push(&row)?;
                                }
                                current_parent = Some(parent);
                                current_children_start = child_data_w.rows * CHILD_ROW as u64;
                                current_children_count = 0;
                            }
                            let child_row = encode_u64(child);
                            child_data_w.push(&child_row)?;
                            current_children_count += 1;
                            entry_w.push(&encode_entry(parent, child))?;
                            let mut edge = Vec::with_capacity(16);
                            edge.extend_from_slice(&child.to_be_bytes());
                            edge.extend_from_slice(&parent.to_be_bytes());
                            edge_sorter.push(edge)?;
                        }
                        (NsKey::Orphan(id), NsValue::Orphan) => {
                            orphan_w.push(&encode_u64(id))?;
                        }
                        (NsKey::QuotaMember(file, quota), NsValue::QuotaMember(count)) => {
                            let mut row = [0u8; QUOTA_ACTUAL_ROW];
                            row[0..8].copy_from_slice(&file.to_be_bytes());
                            row[8..16].copy_from_slice(&quota.to_be_bytes());
                            row[16..24].copy_from_slice(&count.to_le_bytes());
                            quota_actual_w.push(&row)?;
                        }
                        _ => return Err(corrupt("invalid namespace audit record")),
                    }
                }
            }
        }
    }
    if let Some(previous) = current_parent {
        let mut row = [0u8; CHILD_INDEX_ROW];
        row[0..8].copy_from_slice(&previous.to_le_bytes());
        row[8..16].copy_from_slice(&current_children_start.to_le_bytes());
        row[16..24].copy_from_slice(&current_children_count.to_le_bytes());
        child_index_w.push(&row)?;
    }
    if !root_valid {
        return Err(corrupt("missing valid namespace root inode"));
    }
    let inode_rows = inode_w.finish()?;
    let entry_rows = entry_w.finish()?;
    let child_index_rows = child_index_w.finish()?;
    let child_data_rows = child_data_w.finish()?;
    let orphan_rows = orphan_w.finish()?;
    let quota_actual_rows = quota_actual_w.finish()?;
    drop(inode_w);
    drop(entry_w);
    drop(child_index_w);
    drop(child_data_w);
    drop(orphan_w);
    drop(quota_actual_w);

    let inodes = InodeTable {
        table: FixedTable {
            file: inode_file,
            row_size: INODE_ROW,
            rows: inode_rows,
        },
    };
    let entries = FixedTable {
        file: entry_file,
        row_size: ENTRY_ROW,
        rows: entry_rows,
    };
    let children = ChildrenIndex {
        index: FixedTable {
            file: child_index_file,
            row_size: CHILD_INDEX_ROW,
            rows: child_index_rows,
        },
        data: FixedTable {
            file: child_data_file,
            row_size: CHILD_ROW,
            rows: child_data_rows,
        },
    };
    let orphans = FixedTable {
        file: orphan_file,
        row_size: ORPHAN_ROW,
        rows: orphan_rows,
    };
    let quota_actual = FixedTable {
        file: quota_actual_file,
        row_size: QUOTA_ACTUAL_ROW,
        rows: quota_actual_rows,
    };

    // 1. Every directory entry's parent must be a live directory.
    let mut inode_cursor = inodes.cursor();
    let mut entry_cursor = entries.cursor();
    let mut cached_parent: Option<(u64, InodeRow)> = None;
    while let Some(bytes) = entry_cursor.next()? {
        let (parent, _child) = decode_entry(&bytes)?;
        if cached_parent.as_ref().map(|(id, _)| *id) != Some(parent) {
            let row = inode_cursor
                .advance_to(parent)?
                .ok_or_else(|| corrupt("directory entry has missing or non-directory parent"))?;
            if row.kind != NamespaceKind::Directory || row.links == 0 {
                return Err(corrupt(
                    "directory entry has missing or non-directory parent",
                ));
            }
            cached_parent = Some((parent, row));
        }
    }

    // 2. Walk inodes and all incoming entries together to verify child kind,
    // parent linkage, link counts, orphan markers, and directory subdirs.
    let mut edge_cursor = SortedCursor::new(edge_sorter.finish()?)?;
    let mut subdir_sorter = ExternalSorter::new();
    let mut orphan_cursor = orphans.cursor();
    let mut next_orphan = orphan_cursor
        .next()?
        .map(|bytes| decode_u64(&bytes))
        .transpose()?;
    let mut inode_cursor = inodes.cursor();
    while let Some(row) = inode_cursor.next_row()? {
        let id = row.id;
        let mut edge_count = 0u64;
        while let Some(edge) = edge_cursor.peek() {
            let child = u64::from_be_bytes(
                edge[..8]
                    .try_into()
                    .map_err(|_| corrupt("invalid namespace edge audit row"))?,
            );
            if child < id {
                return Err(corrupt("directory entry references missing inode"));
            }
            if child != id {
                break;
            }
            let edge = edge_cursor.take()?.unwrap();
            let parent = u64::from_be_bytes(edge[8..16].try_into().unwrap());
            if row.links == 0 || id == 1 {
                return Err(corrupt("invalid directory parent edge"));
            }
            if row.kind == NamespaceKind::Directory && row.parent != parent {
                return Err(corrupt("invalid directory parent edge"));
            }
            if row.kind == NamespaceKind::Directory {
                subdir_sorter.push(parent.to_be_bytes().to_vec())?;
            }
            edge_count += 1;
        }
        if next_orphan.is_some_and(|orphan| orphan < id) {
            return Err(corrupt("invalid orphan reachability"));
        }
        let has_orphan = next_orphan == Some(id);
        if has_orphan {
            next_orphan = orphan_cursor
                .next()?
                .map(|bytes| decode_u64(&bytes))
                .transpose()?;
        }
        if has_orphan != (row.links == 0) {
            return Err(corrupt("orphan ownership mismatch"));
        }
        if id != 1
            && row.links != 0
            && (edge_count != row.links || row.kind == NamespaceKind::Directory && row.links != 1)
        {
            return Err(corrupt("namespace link ledger mismatch"));
        }
    }
    if next_orphan.is_some() {
        return Err(corrupt("invalid orphan reachability"));
    }
    if edge_cursor.peek().is_some() {
        return Err(corrupt("directory entry references missing inode"));
    }
    let subdirs = SortedCursor::new(subdir_sorter.finish()?)?;
    check_subdir_ledger(&inodes.table, subdirs)?;

    // 3. Reachability from inode 1 (plus orphan inodes), with cycle checks.
    let mut seen = DiskBitset::new(max_inode_id)?;
    seen.mark(1)?;
    let mut stack = Vec::<(u64, u64)>::new();
    frame_children(&children, 1, &mut stack)?;
    while let Some((mut start, mut remaining)) = stack.pop() {
        while remaining > 0 {
            let child = decode_u64(&children.data.row_bytes_at(start)?)?;
            start += 1;
            remaining -= 1;
            let row = inodes
                .get(child)?
                .ok_or_else(|| corrupt("directory entry references missing inode"))?;
            if seen.mark(child)? {
                if row.kind == NamespaceKind::Directory {
                    return Err(corrupt("namespace directory cycle"));
                }
                continue;
            }
            if row.kind == NamespaceKind::Directory {
                if remaining > 0 {
                    stack.push((start, remaining));
                }
                frame_children(&children, child, &mut stack)?;
                break;
            }
        }
    }
    let mut orphan_cursor = orphans.cursor();
    while let Some(bytes) = orphan_cursor.next()? {
        let id = decode_u64(&bytes)?;
        if inodes.get(id)?.is_none() || seen.mark(id)? {
            return Err(corrupt("invalid orphan reachability"));
        }
    }
    let mut inode_cursor = inodes.cursor();
    while let Some(row) = inode_cursor.next_row()? {
        if !seen.contains(row.id)? {
            return Err(corrupt("unreachable namespace inode"));
        }
    }

    // 4. Quota membership and usage ledgers.
    let mut quota_expected = ExternalSorter::new();
    let mut quota_used = ExternalSorter::new();
    let mut inode_cursor = inodes.cursor();
    while let Some(row) = inode_cursor.next_row()? {
        if row.quota_limit.is_some() {
            visit_subtree_files(&inodes, &children, row.id, row.id, &mut quota_expected)?;
        }
    }
    let mut expected = SortedCursor::new(quota_expected.finish()?)?;
    let mut actual_cursor = quota_actual.cursor();
    let mut actual = actual_cursor.next()?;
    loop {
        let expected_key = expected.peek().map(|entry| &entry[..16]);
        let actual_key = actual.as_deref().map(|entry| &entry[..16]);
        match (expected_key, actual_key) {
            (None, None) => break,
            (Some(e), Some(a)) if e == a => {
                let key = e.to_vec();
                let file = u64::from_be_bytes(key[0..8].try_into().unwrap());
                let root = u64::from_be_bytes(key[8..16].try_into().unwrap());
                let actual_count =
                    u64::from_le_bytes(actual.as_deref().unwrap()[16..24].try_into().unwrap());
                let mut count = 0u64;
                let mut size = None;
                while let Some(entry) = expected.peek() {
                    if &entry[..16] != key.as_slice() {
                        break;
                    }
                    let entry = expected.take()?.unwrap();
                    let entry_size = u64::from_be_bytes(entry[16..24].try_into().unwrap());
                    if size.is_some_and(|s| s != entry_size) {
                        return Err(corrupt("inconsistent quota file size"));
                    }
                    size = Some(entry_size);
                    count += 1;
                }
                if count != actual_count {
                    return Err(corrupt("quota membership ledger mismatch"));
                }
                let _ = file;
                let mut used = Vec::with_capacity(16);
                used.extend_from_slice(&root.to_be_bytes());
                used.extend_from_slice(&size.unwrap_or(0).to_be_bytes());
                quota_used.push(used)?;
                actual = actual_cursor.next()?;
            }
            (Some(e), Some(a)) if e < a => return Err(corrupt("quota membership ledger mismatch")),
            (_, Some(_)) => return Err(corrupt("quota membership ledger mismatch")),
            (Some(_), None) => return Err(corrupt("quota membership ledger mismatch")),
        }
    }
    let mut used_cursor = SortedCursor::new(quota_used.finish()?)?;
    let mut current_used: Option<(u64, u64)> = None;
    if let Some(entry) = used_cursor.peek() {
        current_used = Some((u64::from_be_bytes(entry[0..8].try_into().unwrap()), 0));
    }
    let mut inode_cursor = inodes.cursor();
    while let Some(row) = inode_cursor.next_row()? {
        if let Some((root, used)) = current_used {
            if root < row.id {
                return Err(corrupt("quota usage ledger mismatch"));
            }
            if root == row.id {
                let mut total = used;
                while let Some(entry) = used_cursor.peek() {
                    let root = u64::from_be_bytes(entry[0..8].try_into().unwrap());
                    if root != row.id {
                        break;
                    }
                    let entry = used_cursor.take()?.unwrap();
                    let size = u64::from_be_bytes(entry[8..16].try_into().unwrap());
                    total = total
                        .checked_add(size)
                        .ok_or_else(|| corrupt("quota audit usage overflow"))?;
                }
                current_used = used_cursor
                    .peek()
                    .map(|entry| (u64::from_be_bytes(entry[0..8].try_into().unwrap()), 0));
                if let Some(limit) = row.quota_limit {
                    if total != row.quota_used || total > limit {
                        return Err(corrupt("quota usage ledger mismatch"));
                    }
                } else {
                    return Err(corrupt("quota membership refers to non-quota inode"));
                }
            } else if row.quota_limit.is_some() && row.quota_used != 0 {
                return Err(corrupt("quota usage ledger mismatch"));
            }
        } else if row.quota_limit.is_some() && row.quota_used != 0 {
            return Err(corrupt("quota usage ledger mismatch"));
        }
    }
    if used_cursor.peek().is_some() {
        return Err(corrupt("quota usage ledger mismatch"));
    }

    Ok(ViewAudit { tiers, inodes })
}
