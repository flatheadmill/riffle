use std::io;
use std::ops::{Range, RangeInclusive};

use tantivy::directory::OwnedBytes;
use tantivy::index::{SegmentComponent, SegmentId};
use tantivy::SegmentReader;

use super::format::*;
use super::schema::Kind;
use super::{invalid, Cell, GroupSchema, RowSource};

#[derive(Clone, Copy, Debug)]
pub(super) struct Column {
    pub presence: u64,
    pub values: u64,
    pub auxiliary: u64,
    pub end: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Term<'a> {
    pub field: u32,
    pub text: &'a str,
    pub posting_start: u64,
    pub posting_len: u32,
}

#[cfg(feature = "measure")]
pub(super) static VALIDATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "measure")]
pub(super) static LEGACY_OPENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// All five extensions resolve to this one private, reader-owned state.
pub(super) struct ValidatedGroup(pub Bundle);

impl ValidatedGroup {
    pub fn retained(segment: &SegmentReader) -> tantivy::Result<&Bundle> {
        segment
            .plugin_reader::<Self>(EXTENSIONS[0])?
            .map(|state| &state.0)
            .ok_or_else(|| invalid("missing registered Raddle reader").into())
    }
}

/// Immutable structural data. The OwnedBytes retain mmap-backed storage without copying arrays.
/// Opening validates the whole bundle, including the redundant ownership and posting relation.
pub(super) struct Bundle {
    pub schema: GroupSchema,
    pub header: Header,
    pub files: [OwnedBytes; 5],
    pub columns: Vec<Column>,
    pub num_terms: u64,
    term_bytes: u64,
}

impl Bundle {
    fn open_unregistered(reader: &SegmentReader) -> tantivy::Result<Self> {
        #[cfg(feature = "measure")]
        LEGACY_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let schema = GroupSchema::from_schema(reader.schema())?;
        let mut files = Vec::with_capacity(5);
        for extension in EXTENSIONS {
            files.push(
                reader
                    .open_read(SegmentComponent::Custom(extension.to_string()))?
                    .read_bytes()?,
            );
        }
        Ok(Self::from_bytes(
            schema,
            reader.segment_id(),
            reader.max_doc(),
            files.try_into().unwrap(),
        )?)
    }

    pub fn from_bytes(
        schema: GroupSchema,
        segment: SegmentId,
        parents: u32,
        files: [OwnedBytes; 5],
    ) -> io::Result<Self> {
        #[cfg(feature = "measure")]
        VALIDATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let rows = u32_at(&files[0], 20)?;
        let header = Header::new(&schema, segment, parents, rows);
        for (component, file) in files.iter().enumerate() {
            header.validate(file, component)?;
        }
        let mut bundle = Self {
            schema,
            header,
            files,
            columns: Vec::new(),
            num_terms: 0,
            term_bytes: 0,
        };
        bundle.validate_ownership()?;
        bundle.validate_columns()?;
        bundle.validate_terms()?;
        Ok(bundle)
    }

    pub fn num_rows(&self) -> u32 {
        self.header.rows
    }

    pub fn owner(&self, row: u32) -> u32 {
        u32_at(&self.files[1], HEADER + 4 * u64::from(row)).expect("validated owner")
    }

    pub fn posting(&self, ordinal: u64) -> u32 {
        u32_at(&self.files[4], POSTINGS + ordinal * 4).expect("validated posting")
    }

    fn try_term(&self, ordinal: u64) -> io::Result<Term<'_>> {
        let base = add(TERM_DIRECTORY, mul(ordinal, TERM_ENTRY)?)?;
        let start = u64_at(&self.files[3], base + 8)?;
        let length = u32_at(&self.files[3], base + 16)?;
        let text = std::str::from_utf8(span(
            &self.files[3],
            add(self.term_bytes, start)?,
            u64::from(length),
        )?)
        .map_err(|_| invalid("invalid UTF-8 term"))?;
        Ok(Term {
            field: u32_at(&self.files[3], base)?,
            text,
            posting_start: u64_at(&self.files[3], base + 24)?,
            posting_len: u32_at(&self.files[3], base + 32)?,
        })
    }

    pub fn term(&self, ordinal: u64) -> Term<'_> {
        self.try_term(ordinal).expect("validated term")
    }

    pub fn find_term(&self, field: u32, text: &str) -> Option<Term<'_>> {
        let (mut low, mut high) = (0, self.num_terms);
        while low < high {
            let mid = low + (high - low) / 2;
            let term = self.term(mid);
            match (term.field, term.text).cmp(&(field, text)) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(term),
            }
        }
        None
    }

    fn validate_ownership(&self) -> io::Result<()> {
        exact_len(
            &self.files[0],
            add(HEADER, mul(u64::from(self.header.parents) + 1, 4)?)?,
        )?;
        exact_len(
            &self.files[1],
            add(HEADER, mul(u64::from(self.header.rows), 4)?)?,
        )?;
        if u32_at(&self.files[0], HEADER)? != 0 {
            return Err(invalid("ownership must start at zero"));
        }
        let mut previous = 0;
        for parent in 0..self.header.parents {
            let end = u32_at(&self.files[0], HEADER + (u64::from(parent) + 1) * 4)?;
            if end < previous || end > self.num_rows() {
                return Err(invalid("nonmonotone parent ranges"));
            }
            for row in previous..end {
                if self.owner(row) != parent {
                    return Err(invalid("rpar and rowp disagree"));
                }
            }
            previous = end;
        }
        if previous != self.num_rows() {
            return Err(invalid("terminal parent offset disagrees with row count"));
        }
        Ok(())
    }

    fn validate_columns(&mut self) -> io::Result<()> {
        let bytes = &self.files[2];
        let field_count = u32_at(bytes, HEADER)?;
        if field_count as usize != self.schema.fields.len()
            || u32_at(bytes, HEADER + 4)? != COLUMN_ENTRY as u32
        {
            return Err(invalid("column directory disagrees with schema"));
        }
        let directory_end = add(HEADER + 16, mul(u64::from(field_count), COLUMN_ENTRY)?)?;
        let mut cursor = align64(directory_end)?;
        if u64_at(bytes, HEADER + 8)? != cursor {
            return Err(invalid("invalid column payload offset"));
        }
        zeros(bytes, directory_end, cursor)?;
        let rows = u64::from(self.num_rows());
        for (ordinal, child) in self.schema.fields.iter().enumerate() {
            let entry = HEADER + 16 + ordinal as u64 * COLUMN_ENTRY;
            if u32_at(bytes, entry)? != child.id || u32_at(bytes, entry + 4)? != child.kind.tag() {
                return Err(invalid("column ID or type mismatch"));
            }
            zeros(bytes, entry + 40, entry + 48)?;
            let column = Column {
                presence: u64_at(bytes, entry + 8)?,
                values: u64_at(bytes, entry + 16)?,
                auxiliary: u64_at(bytes, entry + 24)?,
                end: u64_at(bytes, entry + 32)?,
            };
            let presence = align64(cursor)?;
            if column.presence != presence {
                return Err(invalid("invalid presence offset"));
            }
            zeros(bytes, cursor, presence)?;
            let presence_end = add(presence, rows)?;
            if span(bytes, presence, rows)?.iter().any(|&byte| byte > 1) {
                return Err(invalid("presence must be zero or one"));
            }
            let values = align64(presence_end)?;
            if column.values != values {
                return Err(invalid("invalid value offset"));
            }
            zeros(bytes, presence_end, values)?;
            match child.kind {
                Kind::U64 => {
                    if column.auxiliary != 0 || column.end != add(values, mul(rows, 8)?)? {
                        return Err(invalid("invalid u64 column extent"));
                    }
                    span(bytes, values, mul(rows, 8)?)?;
                    for row in 0..rows {
                        if bytes[(presence + row) as usize] == 0
                            && u64_at(bytes, values + row * 8)? != 0
                        {
                            return Err(invalid("missing u64 must have a zero slot"));
                        }
                    }
                }
                Kind::Str => {
                    let offsets_end = add(values, mul(add(rows, 1)?, 8)?)?;
                    let auxiliary = align64(offsets_end)?;
                    if column.auxiliary != auxiliary || column.end < auxiliary {
                        return Err(invalid("invalid string column extent"));
                    }
                    zeros(bytes, offsets_end, auxiliary)?;
                    let text_bytes = span(bytes, auxiliary, column.end - auxiliary)?;
                    let text = std::str::from_utf8(text_bytes)
                        .map_err(|_| invalid("invalid column UTF-8"))?;
                    if u64_at(bytes, values)? != 0 {
                        return Err(invalid("string offsets must start at zero"));
                    }
                    let mut previous = 0;
                    for row in 0..rows {
                        let end = u64_at(bytes, values + (row + 1) * 8)?;
                        if end < previous
                            || end > text.len() as u64
                            || !text.is_char_boundary(end as usize)
                        {
                            return Err(invalid("invalid string boundary"));
                        }
                        if bytes[(presence + row) as usize] == 0 && previous != end {
                            return Err(invalid("missing string must consume no bytes"));
                        }
                        previous = end;
                    }
                    if previous != text.len() as u64 {
                        return Err(invalid("terminal string offset mismatch"));
                    }
                }
            }
            cursor = column.end;
            self.columns.push(column);
        }
        exact_len(bytes, cursor)
    }

    fn validate_terms(&mut self) -> io::Result<()> {
        let bytes = &self.files[3];
        self.num_terms = u64_at(bytes, HEADER)?;
        if u32_at(bytes, HEADER + 8)? != TERM_ENTRY as u32 || u32_at(bytes, HEADER + 12)? != 0 {
            return Err(invalid("invalid term directory header"));
        }
        self.term_bytes = u64_at(bytes, HEADER + 16)?;
        if self.term_bytes != add(TERM_DIRECTORY, mul(self.num_terms, TERM_ENTRY)?)? {
            return Err(invalid("invalid term byte offset"));
        }
        span(bytes, 0, self.term_bytes)?;
        let total_postings = u64_at(&self.files[4], HEADER)?;
        exact_len(&self.files[4], add(POSTINGS, mul(total_postings, 4)?)?)?;
        let mut expected_bytes = 0;
        let mut expected_postings = 0;
        let mut previous_key = None;
        for ordinal in 0..self.num_terms {
            let entry = TERM_DIRECTORY + ordinal * TERM_ENTRY;
            if u32_at(bytes, entry + 4)? != Kind::Str.tag()
                || u64_at(bytes, entry + 8)? != expected_bytes
                || u32_at(bytes, entry + 20)? != 0
                || u32_at(bytes, entry + 36)? != 0
            {
                return Err(invalid("invalid term directory entry"));
            }
            let term = self.try_term(ordinal)?;
            let field = self.schema.ordinal(term.field)?;
            if !self.schema.fields[field].indexed || self.schema.fields[field].kind != Kind::Str {
                return Err(invalid("term belongs to an unindexed field"));
            }
            let key = (term.field, term.text);
            if previous_key.is_some_and(|previous| previous >= key) {
                return Err(invalid("term keys must increase"));
            }
            previous_key = Some(key);
            if term.posting_start != expected_postings || term.posting_len == 0 {
                return Err(invalid("invalid posting slice"));
            }
            expected_postings = add(expected_postings, u64::from(term.posting_len))?;
            if expected_postings > total_postings {
                return Err(invalid("posting slice exceeds file"));
            }
            let mut previous_row = None;
            for index in term.posting_start..expected_postings {
                let row = self.posting(index);
                if row >= self.num_rows() || previous_row.is_some_and(|previous| previous >= row) {
                    return Err(invalid("posting rows must increase within the row domain"));
                }
                if self.cell(field, row) != Cell::Str(term.text) {
                    return Err(invalid("posting disagrees with column"));
                }
                previous_row = Some(row);
            }
            expected_bytes = add(expected_bytes, term.text.len() as u64)?;
        }
        exact_len(bytes, add(self.term_bytes, expected_bytes)?)?;
        let mut present = 0;
        for (field, child) in self
            .schema
            .fields
            .iter()
            .enumerate()
            .filter(|(_, child)| child.indexed)
        {
            debug_assert_eq!(child.kind, Kind::Str);
            present = add(
                present,
                span(
                    &self.files[2],
                    self.columns[field].presence,
                    u64::from(self.num_rows()),
                )?
                .iter()
                .map(|&value| u64::from(value))
                .sum(),
            )?;
        }
        if expected_postings != total_postings || present != total_postings {
            return Err(invalid(
                "postings do not cover exactly the indexed scalar values",
            ));
        }
        Ok(())
    }
}

impl RowSource for Bundle {
    fn num_parents(&self) -> u32 {
        self.header.parents
    }
    fn row_range(&self, parent: u32) -> Range<u32> {
        let offset = HEADER + u64::from(parent) * 4;
        u32_at(&self.files[0], offset).unwrap()..u32_at(&self.files[0], offset + 4).unwrap()
    }
    fn cell(&self, field: usize, row: u32) -> Cell<'_> {
        let column = self.columns[field];
        let bytes = &self.files[2];
        if bytes[column.presence as usize + row as usize] == 0 {
            return Cell::Missing;
        }
        match self.schema.fields[field].kind {
            Kind::U64 => Cell::U64(u64_at(bytes, column.values + u64::from(row) * 8).unwrap()),
            Kind::Str => {
                let start = u64_at(bytes, column.values + u64::from(row) * 8).unwrap();
                let end = u64_at(bytes, column.values + (u64::from(row) + 1) * 8).unwrap();
                Cell::Str(
                    std::str::from_utf8(
                        span(bytes, column.auxiliary + start, end - start).unwrap(),
                    )
                    .unwrap(),
                )
            }
        }
    }
}

// Only a read-only index without a registered owner needs a private copy.
pub(super) enum BundleRef<'s> {
    Retained(&'s Bundle),
    Unregistered(Box<Bundle>),
}

impl std::ops::Deref for BundleRef<'_> {
    type Target = Bundle;

    fn deref(&self) -> &Bundle {
        match self {
            Self::Retained(bundle) => bundle,
            Self::Unregistered(bundle) => bundle,
        }
    }
}

pub(super) struct Reader<'s> {
    pub bundle: BundleRef<'s>,
    pub segment: &'s SegmentReader,
}

pub(super) struct Matches<'a, 's> {
    domain: &'a Reader<'s>,
    rows: Vec<u32>,
}

impl<'s> Reader<'s> {
    pub fn open(segment: &'s SegmentReader) -> tantivy::Result<Self> {
        let registered = segment.index().custom_plugins().iter().any(|plugin| {
            plugin
                .extensions()
                .iter()
                .any(|ext| EXTENSIONS.contains(ext))
        });
        let bundle = if registered {
            BundleRef::Retained(ValidatedGroup::retained(segment)?)
        } else {
            BundleRef::Unregistered(Box::new(Bundle::open_unregistered(segment)?))
        };
        Ok(Self { bundle, segment })
    }

    fn live(&self, row: u32) -> bool {
        !self.segment.is_deleted(self.bundle.owner(row))
    }

    pub fn range(&self, field: u32, range: RangeInclusive<u64>) -> io::Result<Matches<'_, 's>> {
        let ordinal = self.bundle.schema.ordinal(field)?;
        if self.bundle.schema.fields[ordinal].kind != Kind::U64 {
            return Err(invalid("range needs a u64 field"));
        }
        let rows = (0..self.bundle.num_rows())
            .filter(|&row| {
                matches!(self.bundle.cell(ordinal, row), Cell::U64(value) if range.contains(&value))
                    && self.live(row)
            })
            .collect();
        Ok(Matches { domain: self, rows })
    }

    pub fn equal(&self, field: u32, text: &str) -> io::Result<Matches<'_, 's>> {
        let ordinal = self.bundle.schema.ordinal(field)?;
        if !self.bundle.schema.fields[ordinal].indexed {
            return Err(invalid("equality needs an indexed string field"));
        }
        let rows = self
            .bundle
            .find_term(field, text)
            .into_iter()
            .flat_map(|term| {
                (term.posting_start..term.posting_start + u64::from(term.posting_len))
                    .map(|posting| self.bundle.posting(posting))
            })
            .filter(|&row| self.live(row))
            .collect();
        Ok(Matches { domain: self, rows })
    }

    pub fn all(&self) -> Matches<'_, 's> {
        Matches {
            domain: self,
            rows: (0..self.bundle.num_rows())
                .filter(|&row| self.live(row))
                .collect(),
        }
    }

    pub fn project(&self, matches: &Matches<'_, 's>) -> io::Result<Vec<u32>> {
        if !std::ptr::eq(self, matches.domain) {
            return Err(invalid("row results belong to another reader/snapshot"));
        }
        let mut parents = Vec::new();
        for &row in &matches.rows {
            let parent = self.bundle.owner(row);
            if !self.segment.is_deleted(parent) && parents.last() != Some(&parent) {
                parents.push(parent);
            }
        }
        Ok(parents)
    }

    pub fn not_exists(&self, matches: &Matches<'_, 's>) -> io::Result<Vec<u32>> {
        let parents = self.project(matches)?;
        Ok(self
            .segment
            .doc_ids_alive()
            .filter(|parent| parents.binary_search(parent).is_err())
            .collect())
    }
}

impl<'a, 's> Matches<'a, 's> {
    pub fn as_slice(&self) -> &[u32] {
        &self.rows
    }

    pub fn intersect(&self, other: &Matches<'a, 's>) -> io::Result<Matches<'a, 's>> {
        if !std::ptr::eq(self.domain, other.domain) {
            return Err(invalid("cannot intersect different row domains"));
        }
        let mut rows = Vec::new();
        let (mut left, mut right) = (0, 0);
        while left < self.rows.len() && right < other.rows.len() {
            match self.rows[left].cmp(&other.rows[right]) {
                std::cmp::Ordering::Less => left += 1,
                std::cmp::Ordering::Greater => right += 1,
                std::cmp::Ordering::Equal => {
                    rows.push(self.rows[left]);
                    left += 1;
                    right += 1;
                }
            }
        }
        Ok(Matches {
            domain: self.domain,
            rows,
        })
    }
}
