//! Shared structural and deterministic admission checks. These are not allocator limits.

use std::collections::BTreeSet;
use std::io;

use super::format::{add, count32, mul};
use super::invalid;
use super::schema::{GroupSchema, Kind};
use super::writer::{InputRows, Scalar};

/// Maximum encoded bytes for one group's input on one parent (256 KiB).
pub const MAX_ENCODED_PARENT_BYTES: usize = 256 * 1024;
/// Maximum conservative row/cell/string admission cost per parent (512 KiB).
///
/// Includes dense schema-width slots and an allowance for the decoded adapter. This bounds
/// admitted input, not total allocator usage, Vec growth, or a multi-document indexing batch.
/// The portable cost is 72 bytes per row, 32 per schema child slot, 64 per supplied child,
/// and twice the UTF-8 string bytes. It does not depend on compiler enum layout.
pub const MAX_DECODED_PARENT_BYTES: usize = 512 * 1024;

pub(super) struct Admission<'a> {
    schema: &'a GroupSchema,
    pub(super) cost: u64,
    rows: u64,
}

impl<'a> Admission<'a> {
    pub fn new(schema: &'a GroupSchema) -> Self {
        Self {
            schema,
            cost: 0,
            rows: 0,
        }
    }

    pub fn row(&mut self, row: &[(u32, Scalar)]) -> io::Result<()> {
        self.rows = add(self.rows, 1)?;
        count32(self.rows)?;
        let dense = mul(self.schema.fields.len() as u64, 32)?;
        let adapter = mul(row.len() as u64, 64)?;
        self.cost = add(self.cost, add(dense, add(adapter, 72)?)?)?;
        self.check_cost()?;
        let mut seen = BTreeSet::new();
        for (id, value) in row {
            let field = self.schema.ordinal(*id)?;
            if !seen.insert(*id) {
                return Err(invalid("duplicate scalar child in observation"));
            }
            match (value, self.schema.fields[field].kind) {
                (Scalar::U64(_), Kind::U64) => {}
                (Scalar::Str(text), Kind::Str) => {
                    count32(text.len() as u64)?;
                    self.cost = add(self.cost, mul(text.len() as u64, 2)?)?;
                    self.check_cost()?;
                }
                _ => return Err(invalid("scalar type disagrees with schema")),
            }
        }
        Ok(())
    }

    fn check_cost(&self) -> io::Result<()> {
        if self.cost > MAX_DECODED_PARENT_BYTES as u64 {
            return Err(invalid("parent exceeds decoded admission limit"));
        }
        Ok(())
    }
}

pub(super) fn encoded(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_ENCODED_PARENT_BYTES {
        return Err(invalid("parent exceeds encoded admission limit"));
    }
    Ok(())
}

pub(super) fn validate(schema: &GroupSchema, rows: &InputRows) -> io::Result<()> {
    let mut admission = Admission::new(schema);
    for row in rows {
        admission.row(row)?;
    }
    Ok(())
}

#[test]
fn admission_boundaries_are_inclusive_and_shared() -> tantivy::Result<()> {
    let mut builder = tantivy::schema::Schema::builder();
    crate::Group::add_to_schema(
        &mut builder,
        "g",
        [
            crate::Child::u64(3, "year"),
            crate::Child::string(9, "crop", true),
        ],
    )?;
    let schema = GroupSchema::from_schema(&builder.build())?;
    // One supplied string has cost 72 + 2*32 + 64 + 2*UTF8 bytes = 200 + 2*bytes.
    let exact = (MAX_DECODED_PARENT_BYTES - 200) / 2;
    validate(&schema, &vec![vec![(9, Scalar::Str("x".repeat(exact)))]])?;
    assert!(validate(
        &schema,
        &vec![vec![(9, Scalar::Str("x".repeat(exact + 1)))]]
    )
    .is_err());
    encoded(&vec![0; MAX_ENCODED_PARENT_BYTES])?;
    assert!(encoded(&vec![0; MAX_ENCODED_PARENT_BYTES + 1]).is_err());
    Ok(())
}
