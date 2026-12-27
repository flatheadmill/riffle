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

// Before dictionary serialization, Tantivy's arena truncates a posting key
// to u16::MAX bytes. A JSON string's IndexingTerm contains a field ID (4),
// an interned path ID (4), and a type byte, not the path's UTF-8 spelling.
const JSON_VALUE_BUDGET: usize = u16::MAX as usize - 4 - 4 - 1;

// Raw text is one token. Tantivy stores overlong values even when the
// corresponding posting is dropped or truncated.
fn check_exact(role: &str, value: &str, limit: usize) -> Result<()> {
    if value.len() > limit {
        return Err(Error::new(
            ErrorKind::InvalidArgument,
            format!("{role} is {} UTF-8 bytes; maximum is {limit}", value.len()),
        ));
    }
    Ok(())
}

pub(super) fn check_identity(identity: &str) -> Result<()> {
    if identity.is_empty() {
        return Err(Error::new(ErrorKind::InvalidArgument, "empty identity"));
    }
    check_exact("identity", identity, MAX_TOKEN_LEN)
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
        check_exact("text", value, MAX_TOKEN_LEN)?;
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

    /// Store exact strings without inferring dates or expanding dots.
    /// Keys may be empty but cannot contain U+0000 or U+0001. Values
    /// may contain either character and at most 65,526 UTF-8 bytes.
    /// An invalid key or oversized value rejects the entire map.
    pub fn string_map(
        &mut self,
        field: &Field<BTreeMap<String, String>>,
        values: BTreeMap<String, String>,
    ) -> Result<()> {
        let field = field.resolve(&self.declaration.owner)?;
        let limit = MAX_TOKEN_LEN.min(JSON_VALUE_BUDGET);
        let object = values
            .into_iter()
            .map(|(key, value)| {
                if let Some(code) = crate::reserved_json_char(&key) {
                    return Err(Error::new(
                        ErrorKind::InvalidArgument,
                        format!("string map key contains reserved {code}"),
                    ));
                }
                check_exact("string map value", &value, limit)?;
                Ok((key, OwnedValue::Str(value)))
            })
            .collect::<Result<_>>()?;
        self.document.add_object(field, object);
        Ok(())
    }

    /// One label supplies both analyzers and the exact verification witness.
    /// The whole label must fit in 65,530 UTF-8 bytes for exact indexing.
    /// The analyzers' separate per-word limits still apply.
    pub fn label(&mut self, value: &str) -> Result<()> {
        check_exact("label", value, MAX_TOKEN_LEN)?;
        let fields = self.declaration.labels;
        self.document.add_text(fields.stored, value);
        self.document.add_text(fields.canonical, value);
        self.document.add_text(fields.folded, value);
        Ok(())
    }
}
