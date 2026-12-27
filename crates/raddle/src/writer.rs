use std::any::Any;
use std::io::{self, Write};
use std::mem::size_of;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tantivy::indexer::doc_id_mapping::DocIdMapping;
use tantivy::plugin::{
    PendingPluginReader, PluginMergeContext, PluginReaderContext, PluginWriter,
    PluginWriterContext, SegmentPlugin,
};
use tantivy::schema::document::{ErasedDocument, ErasedValue};
use tantivy::schema::Schema;
use tantivy::{DocAddress, Segment};

use super::format::*;
use super::merge::{FlushEntry, Plan, Terms};
use super::reader::{Bundle, Column, ValidatedGroup};
use super::schema::Kind;
use super::{invalid, Cell, GroupSchema, MemoryStats, RowSource};

fn invert_permutation(old_to_new: &[u32]) -> io::Result<Vec<u32>> {
    count32(old_to_new.len() as u64)?;
    let mut order = vec![u32::MAX; old_to_new.len()];
    for (old, &new) in old_to_new.iter().enumerate() {
        let target = order
            .get_mut(new as usize)
            .ok_or_else(|| invalid("flush target out of range"))?;
        if *target != u32::MAX {
            return Err(invalid("duplicate flush target"));
        }
        *target = old as u32;
    }
    Ok(order)
}

#[test]
fn public_flush_permutation_is_validated() {
    assert_eq!(invert_permutation(&[2, 0, 1]).unwrap(), [1, 2, 0]);
    assert_eq!(invert_permutation(&[]).unwrap(), Vec::<u32>::new());
    assert!(invert_permutation(&[0, 0]).is_err());
    assert!(invert_permutation(&[0, 2]).is_err());
}

/// Private transport shared by typed attachment and writer ingestion; not a public format
/// promise. A row is a list of unique child-ID/scalar pairs.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub(super) enum Scalar {
    U64(u64),
    Str(String),
}
pub(super) type InputRows = Vec<Vec<(u32, Scalar)>>;

/// Five-file repeated-group component. Construct it from the complete index schema before
/// creating the index, and register the same component set after reopening.
pub struct Plugin {
    pub(crate) stats: Arc<Mutex<MemoryStats>>,
    schema_digest: [u8; 32],
}

impl Plugin {
    /// Component names for checking persisted extensions before constructing a plugin.
    pub const EXTENSIONS: &'static [&'static str] = &super::format::EXTENSIONS;

    /// Validates the one-group schema before an index can persist this plugin's extensions.
    pub fn new(schema: &Schema) -> tantivy::Result<Self> {
        Ok(Self {
            stats: Arc::default(),
            schema_digest: GroupSchema::from_schema(schema)?.digest,
        })
    }

    fn schema(&self, schema: &Schema) -> io::Result<GroupSchema> {
        let group = GroupSchema::from_schema(schema)?;
        if group.digest != self.schema_digest {
            return Err(invalid("plugin was constructed for another group schema"));
        }
        Ok(group)
    }
}

struct Buffer {
    offsets: Vec<u32>,
    rows: Vec<Vec<Option<Scalar>>>,
    cell_heap_bytes: usize,
}

impl Buffer {
    fn new() -> Self {
        Self {
            offsets: vec![0],
            rows: Vec::new(),
            cell_heap_bytes: 0,
        }
    }
    fn retained(&self) -> usize {
        self.offsets.capacity() * size_of::<u32>()
            + self.rows.capacity() * size_of::<Vec<Option<Scalar>>>()
            + self.cell_heap_bytes
    }
}

impl RowSource for Buffer {
    fn num_parents(&self) -> u32 {
        (self.offsets.len() - 1) as u32
    }
    fn row_range(&self, parent: u32) -> Range<u32> {
        self.offsets[parent as usize]..self.offsets[parent as usize + 1]
    }
    fn cell(&self, field: usize, row: u32) -> Cell<'_> {
        match self.rows[row as usize][field].as_ref() {
            None => Cell::Missing,
            Some(Scalar::U64(value)) => Cell::U64(*value),
            Some(Scalar::Str(text)) => Cell::Str(text),
        }
    }
}

struct Writer {
    schema: GroupSchema,
    buffer: Buffer,
    budget: usize,
    poisoned: bool,
    stats: Arc<Mutex<MemoryStats>>,
    retained_peak: usize,
}

impl SegmentPlugin for Plugin {
    fn extensions(&self) -> &[&str] {
        &EXTENSIONS
    }

    fn capture_reader(
        &self,
        ctx: &mut PluginReaderContext<'_>,
    ) -> tantivy::Result<Option<PendingPluginReader>> {
        let schema = self.schema(&ctx.schema())?;
        let id = ctx.segment_id();
        let parents = ctx.max_doc();
        let files = EXTENSIONS
            .iter()
            .map(|ext| ctx.open_read(ext))
            .collect::<tantivy::Result<Vec<_>>>()?;
        Ok(Some(Box::new(move || {
            let bytes = files
                .iter()
                .map(|file| file.read_bytes())
                .collect::<io::Result<Vec<_>>>()?;
            let bundle = Bundle::from_bytes(schema, id, parents, bytes.try_into().unwrap())?;
            Ok(Arc::new(ValidatedGroup(bundle)))
        })))
    }

    fn create_writer(&self, ctx: &PluginWriterContext) -> tantivy::Result<Box<dyn PluginWriter>> {
        Ok(Box::new(Writer {
            schema: self.schema(&ctx.segment.schema())?,
            buffer: Buffer::new(),
            budget: ctx.memory_budget_in_bytes,
            poisoned: false,
            stats: self.stats.clone(),
            retained_peak: 0,
        }))
    }

    fn merge(&self, ctx: PluginMergeContext) -> tantivy::Result<()> {
        let schema = self.schema(ctx.schema)?;
        let sources = ctx
            .readers
            .iter()
            .map(ValidatedGroup::retained)
            .collect::<tantivy::Result<Vec<_>>>()?;
        if sources
            .iter()
            .any(|source| source.schema.digest != schema.digest)
        {
            return Err(invalid("merge source schema mismatch").into());
        }
        let plan = Plan::merged(
            sources
                .iter()
                .map(|&source| source as &dyn RowSource)
                .collect(),
            ctx.doc_id_mapping,
        )?;
        let terms = Terms::Merged {
            sources: &sources,
            bases: &plan.bases,
        };
        // Count the borrowed source table, not the segments' retained bundles, columns
        // or schemas. The engine schedule and mapped source bytes are reported separately.
        let scratch = plan.memory_bytes()
            + sources.capacity() * size_of::<&Bundle>()
            + sources.len() * 128
            + schema.fields.len() * size_of::<Column>()
            + 2 * 8192
            + schema.memory_bytes();
        {
            let mut stats = self.stats.lock().unwrap();
            stats.merge_aux_peak = stats.merge_aux_peak.max(scratch);
            stats.engine_parent_schedule_bytes =
                plan.parent_count as usize * size_of::<DocAddress>();
            stats.mapped_source_bytes = sources
                .iter()
                .flat_map(|source| &source.files)
                .map(|file| file.len())
                .sum();
            use tantivy::indexer::doc_id_mapping::MappingType;
            stats.merge_mappings[match ctx.doc_id_mapping.mapping_type() {
                MappingType::Stacked => 0,
                MappingType::StackedWithDeletes => 1,
                MappingType::Shuffled => 2,
            }] += 1;
        }
        write_bundle(ctx.target_segment, &schema, &plan, &terms)
    }
}

impl Writer {
    fn ingest(&mut self, doc_id: u32, document: &dyn ErasedDocument) -> io::Result<()> {
        if self.poisoned {
            return Err(invalid("raddle writer is poisoned"));
        }
        if doc_id != self.buffer.num_parents() {
            return Err(invalid("parent IDs must be contiguous"));
        }
        count32(u64::from(doc_id) + 1)?;
        let mut payload = None;
        for (field, value) in document.erased_fields() {
            if field != self.schema.field {
                continue;
            }
            if payload.is_some() {
                return Err(invalid("one repeated group value is allowed per parent"));
            }
            let ErasedValue::Leaf(value) = value else {
                return Err(invalid("expected internal custom-field adapter"));
            };
            payload = Some(
                value
                    .as_custom()
                    .ok_or_else(|| invalid("expected custom bytes"))?,
            );
        }
        let rows: InputRows = if let Some(payload) = payload {
            super::input::encoded(payload)?;
            serde_json::from_slice(payload)
                .map_err(|error| invalid(format!("malformed row adapter: {error}")))?
        } else {
            Vec::new()
        };
        super::input::validate(&self.schema, &rows)?;
        let end = count32(add(self.buffer.rows.len() as u64, rows.len() as u64)?)?;
        for input in rows {
            let mut row = vec![None; self.schema.fields.len()];
            for (id, value) in input {
                let field = self.schema.ordinal(id)?;
                if row[field].is_some() {
                    return Err(invalid("duplicate scalar child in observation"));
                }
                match (&value, self.schema.fields[field].kind) {
                    (Scalar::U64(_), Kind::U64) => {}
                    (Scalar::Str(text), Kind::Str) => {
                        u32::try_from(text.len())
                            .map_err(|_| invalid("string exceeds term length bound"))?;
                    }
                    _ => return Err(invalid("scalar type disagrees with schema")),
                }
                row[field] = Some(value);
            }
            self.buffer.cell_heap_bytes += row.capacity() * size_of::<Option<Scalar>>()
                + row
                    .iter()
                    .filter_map(|value| match value {
                        Some(Scalar::Str(text)) => Some(text.capacity()),
                        _ => None,
                    })
                    .sum::<usize>();
            self.buffer.rows.push(row);
            if self.mem_usage() > self.budget {
                return Err(invalid("raddle retained ingest budget exceeded"));
            }
        }
        self.buffer.offsets.push(end);
        let retained = self.mem_usage();
        if retained > self.budget {
            return Err(invalid("raddle retained ingest budget exceeded"));
        }
        self.retained_peak = self.retained_peak.max(retained);
        Ok(())
    }
}

impl PluginWriter for Writer {
    fn add_document(
        &mut self,
        doc_id: u32,
        document: &dyn ErasedDocument,
        _: &Schema,
    ) -> tantivy::Result<()> {
        if let Err(error) = self.ingest(doc_id, document) {
            self.poisoned = true;
            return Err(error.into());
        }
        Ok(())
    }

    fn serialize(
        self: Box<Self>,
        segment: &Segment,
        mapping: Option<&DocIdMapping>,
    ) -> tantivy::Result<()> {
        if self.poisoned {
            return Err(invalid("cannot serialize poisoned raddle writer").into());
        }
        let order: Vec<_> = match mapping {
            Some(mapping) => invert_permutation(mapping.old_to_new_ids())?,
            None => (0..self.buffer.num_parents()).collect(),
        };
        if order.len() != self.buffer.num_parents() as usize {
            return Err(invalid("flush mapping length mismatch").into());
        }
        let parents: Vec<_> = order
            .iter()
            .map(|&doc_id| DocAddress {
                segment_ord: 0,
                doc_id,
            })
            .collect();
        let plan = Plan::new(vec![&self.buffer], &parents, false)?;
        // This bounded flush pays arbitrary ordering once. Values are borrowed from the ingest
        // buffer; the only sortable entries are (field, scalar string, final row ID).
        let mut entries = Vec::new();
        for (field, child) in self
            .schema
            .fields
            .iter()
            .enumerate()
            .filter(|(_, child)| child.indexed)
        {
            for address in &parents {
                let range = self.buffer.row_range(address.doc_id);
                let base = plan.bases[0][address.doc_id as usize].unwrap();
                for row in range.clone() {
                    if let Cell::Str(text) = self.buffer.cell(field, row) {
                        entries.push(FlushEntry {
                            field: child.id,
                            text,
                            row: base + (row - range.start),
                        });
                    }
                }
            }
        }
        entries.sort_unstable_by(|a, b| (a.field, a.text, a.row).cmp(&(b.field, b.text, b.row)));
        let scratch = plan.memory_bytes()
            + order.capacity() * size_of::<u32>()
            + parents.capacity() * size_of::<DocAddress>()
            + entries.capacity() * size_of::<FlushEntry<'_>>()
            + self.schema.fields.len() * size_of::<Column>()
            + 2 * 8192;
        {
            let mut stats = self.stats.lock().unwrap();
            stats.writer_retained_peak = stats.writer_retained_peak.max(self.retained_peak);
            stats.flush_aux_peak = stats.flush_aux_peak.max(scratch);
        }
        write_bundle(segment, &self.schema, &plan, &Terms::Flush(&entries))
    }

    fn mem_usage(&self) -> usize {
        self.buffer.retained() + self.schema.memory_bytes()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

fn column_layout(schema: &GroupSchema, plan: &Plan<'_>) -> io::Result<Vec<Column>> {
    let mut cursor = align64(add(
        HEADER + 16,
        mul(schema.fields.len() as u64, COLUMN_ENTRY)?,
    )?)?;
    let mut columns = Vec::with_capacity(schema.fields.len());
    for (field, child) in schema.fields.iter().enumerate() {
        let presence = align64(cursor)?;
        let values = align64(add(presence, u64::from(plan.rows))?)?;
        let (auxiliary, end) = match child.kind {
            Kind::U64 => (0, add(values, mul(u64::from(plan.rows), 8)?)?),
            Kind::Str => {
                let auxiliary = align64(add(values, mul(u64::from(plan.rows) + 1, 8)?)?)?;
                let mut length = 0;
                plan.cells(field, |cell| {
                    if let Cell::Str(text) = cell {
                        length = add(length, text.len() as u64)?;
                    }
                    Ok(())
                })?;
                (auxiliary, add(auxiliary, length)?)
            }
        };
        usize::try_from(end).map_err(|_| invalid("column extent exceeds host address space"))?;
        columns.push(Column {
            presence,
            values,
            auxiliary,
            end,
        });
        cursor = end;
    }
    Ok(columns)
}

#[derive(Default)]
struct TermTotals {
    terms: u64,
    bytes: u64,
    postings: u64,
}

fn term_totals(terms: &Terms<'_>) -> io::Result<TermTotals> {
    let mut totals = TermTotals::default();
    terms.visit(&mut |_, text, rows| {
        let mut count = 0;
        for row in rows {
            row?;
            count = add(count, 1)?;
        }
        if count != 0 {
            count32(count)?;
            count32(text.len() as u64)?;
            totals.terms = add(totals.terms, 1)?;
            totals.bytes = add(totals.bytes, text.len() as u64)?;
            totals.postings = add(totals.postings, count)?;
        }
        Ok(())
    })?;
    Ok(totals)
}

fn write_bundle(
    segment: &Segment,
    schema: &GroupSchema,
    plan: &Plan<'_>,
    terms: &Terms<'_>,
) -> tantivy::Result<()> {
    // Preflight lengths and all population arithmetic before opening any Raddle output file.
    let header = Header::new(schema, segment.id(), plan.parent_count, plan.rows);
    let columns = column_layout(schema, plan)?;
    let totals = term_totals(terms)?;
    let term_bytes = add(TERM_DIRECTORY, mul(totals.terms, TERM_ENTRY)?)?;
    let term_end = add(term_bytes, totals.bytes)?;
    let post_end = add(POSTINGS, mul(totals.postings, 4)?)?;
    for length in [term_end, post_end] {
        usize::try_from(length).map_err(|_| invalid("file exceeds host address space"))?;
    }

    let mut ranges = Output::open(segment, 0, &header)?;
    let mut owners = Output::open(segment, 1, &header)?;
    ranges.u32(0)?;
    let mut end = 0;
    for (parent, address) in plan.parents.iter().enumerate() {
        let range = plan.sources[address.segment_ord as usize].row_range(address.doc_id);
        for _ in range.clone() {
            owners.u32(parent as u32)?;
        }
        end = count32(add(u64::from(end), u64::from(range.end - range.start))?)?;
        ranges.u32(end)?;
    }
    ranges.finish(add(HEADER, mul(u64::from(header.parents) + 1, 4)?)?)?;
    owners.finish(add(HEADER, mul(u64::from(plan.rows), 4)?)?)?;

    let mut output = Output::open(segment, 2, &header)?;
    output.u32(schema.fields.len() as u32)?;
    output.u32(COLUMN_ENTRY as u32)?;
    let payload = align64(add(HEADER + 16, mul(columns.len() as u64, COLUMN_ENTRY)?)?)?;
    output.u64(payload)?;
    for (child, column) in schema.fields.iter().zip(&columns) {
        output.u32(child.id)?;
        output.u32(child.kind.tag())?;
        output.u64(column.presence)?;
        output.u64(column.values)?;
        output.u64(column.auxiliary)?;
        output.u64(column.end)?;
        output.u64(0)?;
    }
    output.pad_to(payload)?;
    for (field, (child, column)) in schema.fields.iter().zip(&columns).enumerate() {
        output.pad_to(column.presence)?;
        plan.cells(field, |cell| {
            output.write_all(&[u8::from(cell != Cell::Missing)])
        })?;
        output.pad_to(column.values)?;
        match child.kind {
            Kind::U64 => plan.cells(field, |cell| {
                output.u64(match cell {
                    Cell::U64(value) => value,
                    _ => 0,
                })
            })?,
            Kind::Str => {
                let mut offset = 0;
                output.u64(offset)?;
                plan.cells(field, |cell| {
                    if let Cell::Str(text) = cell {
                        offset = add(offset, text.len() as u64)?;
                    }
                    output.u64(offset)
                })?;
                output.pad_to(column.auxiliary)?;
                plan.cells(field, |cell| {
                    if let Cell::Str(text) = cell {
                        output.write_all(text.as_bytes())?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    output.finish(columns.last().map_or(payload, |column| column.end))?;

    let mut directory = Output::open(segment, 3, &header)?;
    let mut postings = Output::open(segment, 4, &header)?;
    directory.u64(totals.terms)?;
    directory.u32(TERM_ENTRY as u32)?;
    directory.u32(0)?;
    directory.u64(term_bytes)?;
    postings.u64(totals.postings)?;
    let (mut posting_start, mut text_start) = (0u64, 0u64);
    terms.visit(&mut |field, text, rows| {
        let mut length = 0;
        for row in rows {
            postings.u32(row?)?;
            length += 1;
        }
        if length != 0 {
            directory.u32(field)?;
            directory.u32(Kind::Str.tag())?;
            directory.u64(text_start)?;
            directory.u32(count32(text.len() as u64)?)?;
            directory.u32(0)?;
            directory.u64(posting_start)?;
            directory.u32(count32(length)?)?;
            directory.u32(0)?;
            posting_start = add(posting_start, length)?;
            text_start = add(text_start, text.len() as u64)?;
        }
        Ok(())
    })?;
    postings.finish(post_end)?;
    if directory.position != term_bytes {
        return Err(invalid("term replay changed directory size").into());
    }
    terms.visit(&mut |_, text, rows| {
        if rows.next().transpose()?.is_some() {
            directory.write_all(text.as_bytes())?;
        }
        Ok(())
    })?;
    directory.finish(term_end)
}
