//! Parent-owned repeated rows for Tantivy. Construct a [`Group`] and [`RaddlePlugin`] from
//! the index schema, attach typed observations, then open a [`GroupReader`] on an existing
//! segment snapshot. The experimental v0 format is deliberately uncompressed.
#![doc = include_str!("../README.md")]

use std::io;
use std::ops::Range;

mod api;
mod format;
mod input;
mod merge;
mod reader;
mod schema;
mod writer;

#[cfg(test)]
mod tests;

pub use api::{Child, Group, GroupReader, Row, RowMatches, StringField, U64Field};
pub use input::{MAX_DECODED_PARENT_BYTES, MAX_ENCODED_PARENT_BYTES};
use schema::GroupSchema;
pub use writer::Plugin as RaddlePlugin;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cell<'a> {
    Missing,
    U64(u64),
    Str(&'a str),
}

/// Both the bounded ingest buffer and the validated mmap-backed bundle implement this view.
/// Callers use schema field ordinals and rows within the validated population.
trait RowSource {
    fn num_parents(&self) -> u32;
    fn row_range(&self, parent: u32) -> Range<u32>;
    fn cell(&self, field: usize, row: u32) -> Cell<'_>;
}

#[derive(Clone, Debug, Default)]
struct MemoryStats {
    writer_retained_peak: usize,
    flush_aux_peak: usize,
    merge_aux_peak: usize,
    mapped_source_bytes: usize,
    engine_parent_schedule_bytes: usize,
    merge_mappings: [usize; 3],
}
