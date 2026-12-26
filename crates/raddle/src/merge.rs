use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;

use tantivy::indexer::doc_id_mapping::SegmentDocIdMapping;
use tantivy::DocAddress;

use super::format::{add, count32};
use super::reader::Bundle;
use super::{invalid, Cell, RowSource};

/// Replays Tantivy's existing schedule without copying a parent or observation permutation.
pub(super) enum Parents<'a> {
    Flush(&'a [DocAddress]),
    Merge(&'a SegmentDocIdMapping),
}

impl Parents<'_> {
    pub fn iter(&self) -> impl Iterator<Item = DocAddress> + '_ {
        let (slice, mapping) = match self {
            Self::Flush(slice) => (Some(*slice), None),
            Self::Merge(mapping) => (None, Some(*mapping)),
        };
        slice.into_iter().flatten().copied().chain(
            mapping
                .into_iter()
                .flat_map(|mapping| mapping.iter_old_doc_addrs()),
        )
    }
}

/// One base per source parent, never one address per observation. None means that the parent
/// was omitted; Some(u32::MAX) can legitimately describe an empty terminal parent.
pub(super) struct Plan<'a> {
    pub sources: Vec<&'a dyn RowSource>,
    pub parents: Parents<'a>,
    pub parent_count: u32,
    pub bases: Vec<Vec<Option<u32>>>,
    pub rows: u32,
}

impl<'a> Plan<'a> {
    pub fn new(
        sources: Vec<&'a dyn RowSource>,
        parents: &'a [DocAddress],
        monotone: bool,
    ) -> io::Result<Self> {
        Self::with_parents(sources, Parents::Flush(parents), monotone)
    }

    pub fn merged(
        sources: Vec<&'a dyn RowSource>,
        mapping: &'a SegmentDocIdMapping,
    ) -> io::Result<Self> {
        Self::with_parents(sources, Parents::Merge(mapping), true)
    }

    fn with_parents(
        sources: Vec<&'a dyn RowSource>,
        parents: Parents<'a>,
        monotone: bool,
    ) -> io::Result<Self> {
        let mut bases: Vec<_> = sources
            .iter()
            .map(|source| vec![None; source.num_parents() as usize])
            .collect();
        let mut previous = vec![None; sources.len()];
        let mut rows = 0u64;
        let mut parent_count = 0u32;
        for address in parents.iter() {
            parent_count = count32(u64::from(parent_count) + 1)?;
            let source = sources
                .get(address.segment_ord as usize)
                .ok_or_else(|| invalid("invalid source segment"))?;
            if address.doc_id >= source.num_parents() {
                return Err(invalid("invalid source parent"));
            }
            let entry = &mut bases[address.segment_ord as usize][address.doc_id as usize];
            if entry.is_some() {
                return Err(invalid("parent appears twice in merge mapping"));
            }
            if monotone
                && previous[address.segment_ord as usize].is_some_and(|old| old >= address.doc_id)
            {
                return Err(invalid("merge must preserve each source's parent order"));
            }
            previous[address.segment_ord as usize] = Some(address.doc_id);
            *entry = Some(count32(rows)?);
            let range = source.row_range(address.doc_id);
            rows = add(rows, u64::from(range.end - range.start))?;
            count32(rows)?;
        }
        Ok(Self {
            sources,
            parents,
            parent_count,
            bases,
            rows: count32(rows)?,
        })
    }

    pub fn cells(
        &self,
        field: usize,
        mut visit: impl FnMut(Cell<'_>) -> io::Result<()>,
    ) -> io::Result<()> {
        for address in self.parents.iter() {
            let source = self.sources[address.segment_ord as usize];
            for row in source.row_range(address.doc_id) {
                visit(source.cell(field, row))?;
            }
        }
        Ok(())
    }

    pub fn memory_bytes(&self) -> usize {
        self.sources.capacity() * std::mem::size_of::<&dyn RowSource>()
            + self.bases.capacity() * std::mem::size_of::<Vec<Option<u32>>>()
            + self
                .bases
                .iter()
                .map(|base| base.capacity() * std::mem::size_of::<Option<u32>>())
                .sum::<usize>()
    }
}

#[derive(Clone, Copy)]
pub(super) struct FlushEntry<'a> {
    pub field: u32,
    pub text: &'a str,
    pub row: u32,
}

pub(super) enum Terms<'a> {
    Flush(&'a [FlushEntry<'a>]),
    Merged {
        sources: &'a [&'a Bundle],
        bases: &'a [Vec<Option<u32>>],
    },
}

type VisitTerm<'a> =
    dyn FnMut(u32, &str, &mut dyn Iterator<Item = io::Result<u32>>) -> io::Result<()> + 'a;

impl Terms<'_> {
    /// Replays a sorted term stream. A merge retains only one term and posting cursor per source.
    pub fn visit(&self, visit: &mut VisitTerm<'_>) -> io::Result<()> {
        match self {
            Self::Flush(entries) => {
                let mut start = 0;
                while start < entries.len() {
                    let first = entries[start];
                    let mut end = start + 1;
                    while end < entries.len()
                        && (entries[end].field, entries[end].text) == (first.field, first.text)
                    {
                        end += 1;
                    }
                    let mut rows = entries[start..end].iter().map(|entry| Ok(entry.row));
                    visit(first.field, first.text, &mut rows)?;
                    start = end;
                }
            }
            Self::Merged { sources, bases } => {
                let mut terms = vec![0u64; sources.len()];
                loop {
                    let minimum = sources
                        .iter()
                        .enumerate()
                        .filter(|&(source, bundle)| terms[source] < bundle.num_terms)
                        .map(|(source, bundle)| bundle.term(terms[source]))
                        .min_by(|a, b| (a.field, a.text).cmp(&(b.field, b.text)));
                    let Some(minimum) = minimum else {
                        break;
                    };
                    let mut cursors = Vec::with_capacity(sources.len());
                    for (source, bundle) in sources.iter().enumerate() {
                        if terms[source] == bundle.num_terms {
                            continue;
                        }
                        let term = bundle.term(terms[source]);
                        if (term.field, term.text) == (minimum.field, minimum.text) {
                            terms[source] += 1;
                            cursors.push(PostingCursor {
                                source,
                                next: term.posting_start,
                                end: term.posting_start + u64::from(term.posting_len),
                            });
                        }
                    }
                    let mut rows = PostingMerge::new(sources, bases, cursors)?;
                    visit(minimum.field, minimum.text, &mut rows)?;
                }
            }
        }
        Ok(())
    }
}

struct PostingCursor {
    source: usize,
    next: u64,
    end: u64,
}

struct PostingMerge<'a> {
    sources: &'a [&'a Bundle],
    bases: &'a [Vec<Option<u32>>],
    cursors: Vec<PostingCursor>,
    heap: BinaryHeap<Reverse<(u32, usize)>>,
    previous: Option<u32>,
    failed: bool,
}

impl<'a> PostingMerge<'a> {
    fn new(
        sources: &'a [&'a Bundle],
        bases: &'a [Vec<Option<u32>>],
        cursors: Vec<PostingCursor>,
    ) -> io::Result<Self> {
        let heap = BinaryHeap::with_capacity(cursors.len());
        let mut merge = Self {
            sources,
            bases,
            cursors,
            heap,
            previous: None,
            failed: false,
        };
        for cursor in 0..merge.cursors.len() {
            merge.advance(cursor)?;
        }
        Ok(merge)
    }

    fn advance(&mut self, index: usize) -> io::Result<()> {
        let cursor = &mut self.cursors[index];
        let source = &self.sources[cursor.source];
        while cursor.next < cursor.end {
            let row = source.posting(cursor.next);
            cursor.next += 1;
            let parent = source.owner(row);
            if let Some(base) = self.bases[cursor.source][parent as usize] {
                let offset = row - source.row_range(parent).start;
                let target = base
                    .checked_add(offset)
                    .ok_or_else(|| invalid("mapped row overflow"))?;
                self.heap.push(Reverse((target, index)));
                break;
            }
        }
        Ok(())
    }
}

impl Iterator for PostingMerge<'_> {
    type Item = io::Result<u32>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let Reverse((row, source)) = self.heap.pop()?;
        if self.previous.is_some_and(|previous| previous >= row) {
            self.failed = true;
            return Some(Err(invalid(
                "mapped posting stream is not strictly increasing",
            )));
        }
        self.previous = Some(row);
        if let Err(error) = self.advance(source) {
            self.failed = true;
            return Some(Err(error));
        }
        Some(Ok(row))
    }
}
