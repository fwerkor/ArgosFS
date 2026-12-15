//! Bounded-memory helpers for the exhaustive metadata audit.
//!
//! The audit must not load the whole metadata tree, every data block, or every
//! physical extent into RAM.  Small sorts stay in memory; larger ones spill to
//! unlinked temporary files and merge in bounded fan-in passes.  Files are
//! unlinked as soon as they are created, so a crash or error never leaves
//! temporary audit files behind.
use crate::error::{ArgosError, Result};
use crate::storage::raw::paged_metadata::{ScanOrder, ScanWindow, TypedKey, TypedMetadata};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Bound;

const CHUNK_BYTES: usize = 32 * 1024 * 1024;
const MERGE_FANIN: usize = 32;

pub(crate) use crate::storage::raw::paged_metadata::spill::anonymous_temp_file;

fn write_entry(writer: &mut impl Write, entry: &[u8]) -> Result<()> {
    let len = u32::try_from(entry.len())
        .map_err(|_| ArgosError::Message("audit spill record too large".into()))?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(entry)?;
    Ok(())
}

fn read_entry(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    let mut read = 0usize;
    while read < len.len() {
        match reader.read(&mut len[read..])? {
            0 if read == 0 => return Ok(None),
            0 => {
                return Err(ArgosError::Message(
                    "truncated temporary audit spill file".into(),
                ))
            }
            n => read += n,
        }
    }
    let len = u32::from_le_bytes(len) as usize;
    let mut entry = vec![0u8; len];
    reader.read_exact(&mut entry)?;
    Ok(Some(entry))
}

fn seek_start(file: &mut File) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    Ok(())
}

fn merge_files_into(files: Vec<File>) -> Result<File> {
    let mut out = anonymous_temp_file()?;
    {
        let mut writer = BufWriter::new(&mut out);
        let mut readers = Vec::with_capacity(files.len());
        let mut heap = BinaryHeap::<Reverse<(Vec<u8>, usize)>>::new();
        for (index, mut file) in files.into_iter().enumerate() {
            seek_start(&mut file)?;
            let mut reader = BufReader::new(file);
            if let Some(entry) = read_entry(&mut reader)? {
                heap.push(Reverse((entry, index)));
            }
            readers.push(reader);
        }
        while let Some(Reverse((entry, index))) = heap.pop() {
            write_entry(&mut writer, &entry)?;
            if let Some(next) = read_entry(&mut readers[index])? {
                heap.push(Reverse((next, index)));
            }
        }
        writer.flush()?;
    }
    seek_start(&mut out)?;
    Ok(out)
}

/// A stable, bounded-memory external sorter over byte strings ordered
/// lexicographically. Callers encode their primary key as a big-endian prefix.
pub(crate) struct ExternalSorter {
    chunk: Vec<Vec<u8>>,
    chunk_bytes: usize,
    chunk_limit: usize,
    merge_fanin: usize,
    runs: Vec<File>,
}

impl ExternalSorter {
    pub(crate) fn new() -> Self {
        Self::with_limits(CHUNK_BYTES, MERGE_FANIN)
    }

    fn with_limits(chunk_limit: usize, merge_fanin: usize) -> Self {
        Self {
            chunk: Vec::new(),
            chunk_bytes: 0,
            chunk_limit: chunk_limit.max(1),
            merge_fanin: merge_fanin.max(2),
            runs: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, entry: Vec<u8>) -> Result<()> {
        if !self.chunk.is_empty() && self.chunk_bytes.saturating_add(entry.len()) > self.chunk_limit
        {
            self.flush_chunk()?;
        }
        self.chunk_bytes = self.chunk_bytes.saturating_add(entry.len());
        self.chunk.push(entry);
        if self.chunk_bytes >= self.chunk_limit {
            self.flush_chunk()?;
        }
        Ok(())
    }

    fn flush_chunk(&mut self) -> Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        self.chunk.sort_unstable();
        let mut file = anonymous_temp_file()?;
        {
            let mut writer = BufWriter::new(&mut file);
            for entry in self.chunk.drain(..) {
                write_entry(&mut writer, &entry)?;
            }
            writer.flush()?;
        }
        self.chunk_bytes = 0;
        self.runs.push(file);
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<SortedStream> {
        if self.runs.is_empty() {
            self.chunk.sort_unstable();
            return Ok(SortedStream::Memory {
                entries: self.chunk,
                next: 0,
            });
        }
        self.flush_chunk()?;
        while self.runs.len() > self.merge_fanin {
            let old = std::mem::take(&mut self.runs);
            for group in old.chunks(self.merge_fanin) {
                // `File` is not Clone, so move the group into a temporary Vec.
                let files = group
                    .iter()
                    .map(|file| file.try_clone())
                    .collect::<std::io::Result<Vec<_>>>()?;
                self.runs.push(merge_files_into(files)?);
            }
            // Dropping `old` releases the input files.
        }
        let mut readers = Vec::with_capacity(self.runs.len());
        let mut heap = BinaryHeap::<Reverse<(Vec<u8>, usize)>>::new();
        for (index, mut file) in self.runs.into_iter().enumerate() {
            seek_start(&mut file)?;
            let mut reader = BufReader::new(file);
            if let Some(entry) = read_entry(&mut reader)? {
                heap.push(Reverse((entry, index)));
            }
            readers.push(reader);
        }
        Ok(SortedStream::Merge { readers, heap })
    }
}

pub(crate) enum SortedStream {
    Memory {
        entries: Vec<Vec<u8>>,
        next: usize,
    },
    Merge {
        readers: Vec<BufReader<File>>,
        heap: BinaryHeap<Reverse<(Vec<u8>, usize)>>,
    },
}

impl SortedStream {
    pub(crate) fn next(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Memory { entries, next } => {
                if *next >= entries.len() {
                    return Ok(None);
                }
                let entry = std::mem::take(&mut entries[*next]);
                *next += 1;
                Ok(Some(entry))
            }
            Self::Merge { readers, heap } => {
                let Some(Reverse((entry, index))) = heap.pop() else {
                    return Ok(None);
                };
                if let Some(next) = read_entry(&mut readers[index])? {
                    heap.push(Reverse((next, index)));
                }
                Ok(Some(entry))
            }
        }
    }
}

/// One-entry lookahead over a sorted stream for merge joins.
pub(crate) struct SortedCursor {
    stream: SortedStream,
    next: Option<Vec<u8>>,
}

impl SortedCursor {
    pub(crate) fn new(mut stream: SortedStream) -> Result<Self> {
        let next = stream.next()?;
        Ok(Self { stream, next })
    }

    pub(crate) fn peek(&self) -> Option<&[u8]> {
        self.next.as_deref()
    }

    pub(crate) fn take(&mut self) -> Result<Option<Vec<u8>>> {
        let current = self.next.take();
        self.next = self.stream.next()?;
        Ok(current)
    }
}

/// Paged forward cursor over one key range using `TypedMetadata::scan`.
/// Memory is bounded by the scan page budget rather than the tree size.
pub(crate) struct RecordCursor<'a> {
    tree: &'a TypedMetadata,
    start: Bound<TypedKey>,
    end: Bound<TypedKey>,
    done: bool,
    page: std::collections::VecDeque<(TypedKey, Vec<u8>)>,
}

impl<'a> RecordCursor<'a> {
    pub(crate) fn new(
        tree: &'a TypedMetadata,
        start: Bound<TypedKey>,
        end: Bound<TypedKey>,
    ) -> Self {
        Self {
            tree,
            start,
            end,
            done: false,
            page: std::collections::VecDeque::new(),
        }
    }

    pub(crate) fn domain(tree: &'a TypedMetadata, domain: u16) -> Result<Self> {
        let start = Bound::Included(TypedKey::new(domain, &[])?);
        let end = Bound::Excluded(TypedKey::new(
            domain
                .checked_add(1)
                .ok_or_else(|| ArgosError::Invalid("unsupported metadata domain".into()))?,
            &[],
        )?);
        Ok(Self::new(tree, start, end))
    }

    pub(crate) fn next(&mut self) -> Result<Option<(TypedKey, Vec<u8>)>> {
        loop {
            if let Some(record) = self.page.pop_front() {
                return Ok(Some(record));
            }
            if self.done {
                return Ok(None);
            }
            let window = ScanWindow {
                start: self.start.clone(),
                end: self.end.clone(),
                max_records: 1024,
                max_bytes: 16 * 1024 * 1024,
                order: ScanOrder::Ascending,
            };
            let page = self.tree.scan(&window)?;
            if page.records.is_empty() {
                self.done = true;
                return Ok(None);
            }
            let last = page.records.last().unwrap().0.clone();
            self.page.extend(page.records);
            if page.more {
                self.start = Bound::Excluded(last);
            } else {
                self.done = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_sorter_spills_and_multipass_merges_in_order() {
        let mut sorter = ExternalSorter::with_limits(64, 2);
        for index in (0..100u32).rev() {
            let mut row = vec![0u8; 12];
            row[..4].copy_from_slice(&index.to_be_bytes());
            row[4..8].copy_from_slice(&index.to_le_bytes());
            sorter.push(row).unwrap();
        }
        let mut sorted = SortedCursor::new(sorter.finish().unwrap()).unwrap();
        for expected in 0..100u32 {
            let row = sorted.take().unwrap().unwrap();
            assert_eq!(u32::from_be_bytes(row[..4].try_into().unwrap()), expected);
        }
        assert!(sorted.take().unwrap().is_none());
    }

    #[test]
    fn external_sorter_keeps_small_sorts_ordered() {
        let mut sorter = ExternalSorter::new();
        sorter.push(b"b".to_vec()).unwrap();
        sorter.push(b"a".to_vec()).unwrap();
        sorter.push(b"c".to_vec()).unwrap();
        let mut sorted = SortedCursor::new(sorter.finish().unwrap()).unwrap();
        assert_eq!(sorted.take().unwrap().unwrap(), b"a");
        assert_eq!(sorted.take().unwrap().unwrap(), b"b");
        assert_eq!(sorted.take().unwrap().unwrap(), b"c");
        assert!(sorted.take().unwrap().is_none());
    }
}
