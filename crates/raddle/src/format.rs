use std::io::{self, Write};

use tantivy::directory::{TerminatingWrite, WritePtr};
use tantivy::index::{SegmentComponent, SegmentId};
use tantivy::Segment;

use super::{invalid, GroupSchema};

pub(super) const EXTENSIONS: [&str; 5] = ["rpar", "rowp", "rcol", "rterm", "rpost"];
pub(super) const MAGICS: [[u8; 8]; 5] = [
    *b"RADPAR00",
    *b"RADOWN00",
    *b"RADCOL00",
    *b"RADTRM00",
    *b"RADPST00",
];
pub(super) const HEADER: u64 = 80;
pub(super) const COLUMN_ENTRY: u64 = 48;
pub(super) const TERM_ENTRY: u64 = 40;
pub(super) const TERM_DIRECTORY: u64 = HEADER + 24;
pub(super) const POSTINGS: u64 = HEADER + 8;

pub(super) fn add(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| invalid("raddle byte/count addition overflow"))
}

pub(super) fn mul(a: u64, b: u64) -> io::Result<u64> {
    a.checked_mul(b)
        .ok_or_else(|| invalid("raddle byte/count multiplication overflow"))
}

pub(super) fn align64(offset: u64) -> io::Result<u64> {
    Ok(add(offset, 63)? & !63)
}

pub(super) fn count32(count: u64) -> io::Result<u32> {
    u32::try_from(count).map_err(|_| invalid("raddle population exceeds u32"))
}

pub(super) fn span(bytes: &[u8], start: u64, len: u64) -> io::Result<&[u8]> {
    let end = add(start, len)?;
    let start = usize::try_from(start).map_err(|_| invalid("offset exceeds host address space"))?;
    let end = usize::try_from(end).map_err(|_| invalid("offset exceeds host address space"))?;
    bytes
        .get(start..end)
        .ok_or_else(|| invalid("truncated raddle component"))
}

pub(super) fn u32_at(bytes: &[u8], offset: u64) -> io::Result<u32> {
    Ok(u32::from_le_bytes(
        span(bytes, offset, 4)?.try_into().unwrap(),
    ))
}

pub(super) fn u64_at(bytes: &[u8], offset: u64) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        span(bytes, offset, 8)?.try_into().unwrap(),
    ))
}

pub(super) fn exact_len(bytes: &[u8], expected: u64) -> io::Result<()> {
    if bytes.len() as u64 != expected {
        return Err(invalid("raddle component length mismatch"));
    }
    Ok(())
}

pub(super) fn zeros(bytes: &[u8], start: u64, end: u64) -> io::Result<()> {
    let len = end
        .checked_sub(start)
        .ok_or_else(|| invalid("overlapping raddle arrays"))?;
    if span(bytes, start, len)?.iter().any(|&byte| byte != 0) {
        return Err(invalid("nonzero reserved bytes or padding"));
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Header {
    pub parents: u32,
    pub rows: u32,
    pub digest: [u8; 32],
    pub segment: [u8; 16],
}

impl Header {
    pub fn new(schema: &GroupSchema, id: SegmentId, parents: u32, rows: u32) -> Self {
        Self {
            parents,
            rows,
            digest: schema.digest,
            segment: *uuid::Uuid::parse_str(&id.uuid_string())
                .expect("valid SegmentId")
                .as_bytes(),
        }
    }

    pub fn bytes(&self, component: usize) -> [u8; HEADER as usize] {
        let mut bytes = [0; HEADER as usize];
        bytes[..8].copy_from_slice(&MAGICS[component]);
        bytes[12..16].copy_from_slice(&(HEADER as u32).to_le_bytes());
        bytes[16..20].copy_from_slice(&self.parents.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.rows.to_le_bytes());
        bytes[24..56].copy_from_slice(&self.digest);
        bytes[56..72].copy_from_slice(&self.segment);
        bytes
    }

    pub fn validate(&self, bytes: &[u8], component: usize) -> io::Result<()> {
        if span(bytes, 0, HEADER)? != self.bytes(component) {
            return Err(invalid(
                "raddle magic, version, counts, schema or segment identity mismatch",
            ));
        }
        Ok(())
    }
}

/// Forward-only component body writer. Tantivy appends its own footer on termination.
pub(super) struct Output {
    writer: WritePtr,
    pub position: u64,
}

impl Output {
    pub fn open(segment: &Segment, component: usize, header: &Header) -> tantivy::Result<Self> {
        let writer =
            segment.open_write(SegmentComponent::Custom(EXTENSIONS[component].to_string()))?;
        let mut output = Self {
            writer,
            position: 0,
        };
        output.write_all(&header.bytes(component))?;
        Ok(output)
    }

    pub fn u32(&mut self, value: u32) -> io::Result<()> {
        self.write_all(&value.to_le_bytes())
    }
    pub fn u64(&mut self, value: u64) -> io::Result<()> {
        self.write_all(&value.to_le_bytes())
    }

    pub fn pad_to(&mut self, target: u64) -> io::Result<()> {
        if target < self.position {
            return Err(invalid("cannot seek backwards in raddle output"));
        }
        while self.position < target {
            let len = (target - self.position).min(64) as usize;
            self.write_all(&[0; 64][..len])?;
        }
        Ok(())
    }

    pub fn finish(self, length: u64) -> tantivy::Result<()> {
        if self.position != length {
            return Err(invalid("raddle output length mismatch").into());
        }
        self.writer.terminate()?;
        Ok(())
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        add(self.position, bytes.len() as u64)?;
        let len = self.writer.write(bytes)?;
        self.position += len as u64;
        Ok(len)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}
