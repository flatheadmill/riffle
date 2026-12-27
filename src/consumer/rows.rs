use std::sync::Arc;

use super::{Error, ErrorKind, Record, Result};

/// A declaration's single repeated group. Child names are local to the group.
pub struct Group {
    pub(super) owner: Arc<()>,
    pub(super) inner: raddle::Group,
}

/// An exact indexed string in a repeated row, not a parent field.
#[derive(Clone)]
pub struct Child {
    owner: Arc<()>,
    field: raddle::StringField,
}

/// One observation. Unset children are missing, not empty strings.
pub struct Row {
    owner: Arc<()>,
    inner: raddle::Row,
}

impl Group {
    pub fn child(&self, name: &str) -> Result<Child> {
        let field = self
            .inner
            .indexed_string_field(name)
            .map_err(|e| Error::new(ErrorKind::Declaration, e))?;
        Ok(Child {
            owner: self.owner.clone(),
            field,
        })
    }

    pub fn row(&self) -> Row {
        Row {
            owner: self.owner.clone(),
            inner: self.inner.row(),
        }
    }
}

impl Row {
    /// A child may be supplied at most once, including an empty value.
    pub fn text(&mut self, child: &Child, value: &str) -> Result<()> {
        if !Arc::ptr_eq(&self.owner, &child.owner) {
            return Err(Error::new(
                ErrorKind::ForeignField,
                "child belongs to another declaration",
            ));
        }
        self.inner
            .set_str(child.field, value)
            .map_err(|e| Error::new(ErrorKind::InvalidArgument, e))
    }
}

impl Record<'_> {
    /// Attach the complete group once, even when empty. A failed admission
    /// leaves the record unchanged. Omit this call for a parent with no rows.
    pub fn rows(&mut self, rows: Vec<Row>) -> Result<()> {
        let group = self
            .declaration
            .group()
            .ok_or_else(|| Error::new(ErrorKind::Declaration, "no repeated group"))?;
        // Identical schemas share a digest, but not their declaration handles.
        if rows.iter().any(|r| !Arc::ptr_eq(&group.owner, &r.owner)) {
            return Err(Error::new(
                ErrorKind::ForeignField,
                "row belongs to another declaration",
            ));
        }
        group
            .inner
            .attach(&mut self.document, rows.into_iter().map(|r| r.inner))
            .map_err(|e| Error::new(ErrorKind::InvalidArgument, e))
    }
}
