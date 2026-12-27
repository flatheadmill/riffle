use std::collections::BTreeMap;

use tantivy::schema::OwnedValue;
use tantivy::tokenizer::MAX_TOKEN_LEN;
use tantivy::TantivyDocument;

use super::{Declaration, Error, ErrorKind, Field, Result};

/// Field marker for opaque spatial data, distinct from stored bytes.
#[derive(Clone)]
pub enum GeoJson {}

/// A checked projection can be built and discarded during prefix replay,
/// without an open index or a writer.
pub struct Record<'a> {
    pub(super) declaration: &'a Declaration,
    pub(super) document: TantivyDocument,
}

// Raw text is one token. Tantivy stores longer values but silently drops
// their postings, which would also make an identity impossible to delete.
fn check_exact(role: &str, value: &str) -> Result<()> {
    if value.len() > MAX_TOKEN_LEN {
        return Err(Error::new(
            ErrorKind::InvalidArgument,
            format!(
                "{role} is {} UTF-8 bytes; maximum is {MAX_TOKEN_LEN}",
                value.len()
            ),
        ));
    }
    Ok(())
}

pub(super) fn check_identity(identity: &str) -> Result<()> {
    if identity.is_empty() {
        return Err(Error::new(ErrorKind::InvalidArgument, "empty identity"));
    }
    check_exact("identity", identity)
}

impl Declaration {
    /// Supply the identity exactly once, before any other field.
    /// It must be nonempty and fit in one exact token (65,530 UTF-8 bytes).
    pub fn record(&self, identity: &str) -> Result<Record<'_>> {
        check_identity(identity)?;
        let mut document = TantivyDocument::new();
        document.add_text(self.labels.identity, identity);
        Ok(Record {
            declaration: self,
            document,
        })
    }
}

impl Record<'_> {
    /// Add one exact value of at most 65,530 UTF-8 bytes, including empty strings.
    pub fn text(&mut self, field: &Field<String>, value: &str) -> Result<()> {
        let field = field.resolve(&self.declaration.owner)?;
        check_exact("text", value)?;
        self.document.add_text(field, value);
        Ok(())
    }

    pub fn unsigned(&mut self, field: &Field<u64>, value: u64) -> Result<()> {
        self.document
            .add_u64(field.resolve(&self.declaration.owner)?, value);
        Ok(())
    }

    pub fn bytes(&mut self, field: &Field<Vec<u8>>, value: &[u8]) -> Result<()> {
        self.document
            .add_bytes(field.resolve(&self.declaration.owner)?, value);
        Ok(())
    }

    /// Stage opaque bytes. The spatial owner validates them during indexing;
    /// a malformed geometry fails the batch before publication.
    pub fn geojson(&mut self, field: &Field<GeoJson>, value: &[u8]) -> Result<()> {
        self.document
            .add_custom(field.resolve(&self.declaration.owner)?, value);
        Ok(())
    }

    /// Never let JSON conversion infer dates or expand dotted keys.
    pub fn string_map(
        &mut self,
        field: &Field<BTreeMap<String, String>>,
        values: BTreeMap<String, String>,
    ) -> Result<()> {
        self.document.add_object(
            field.resolve(&self.declaration.owner)?,
            values
                .into_iter()
                .map(|(k, v)| (k, OwnedValue::Str(v)))
                .collect(),
        );
        Ok(())
    }

    /// One label supplies both analyzers and the exact verification witness.
    pub fn label(&mut self, value: &str) {
        let fields = self.declaration.labels;
        self.document.add_text(fields.stored, value);
        self.document.add_text(fields.canonical, value);
        self.document.add_text(fields.folded, value);
    }
}
