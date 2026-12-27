use std::collections::HashMap;
use std::io;

use common::OwnedBytes;
use tantivy::directory::{CompositeFile, FileSlice};
use tantivy::error::DataCorruption;
use tantivy::index::SegmentComponent;
use tantivy::schema::{Field, Schema};
use tantivy::{SegmentReader, TantivyError};
use tantivy_spatial::cell_index_reader::CellIndexReader;
use tantivy_spatial::edge_reader::EdgeReader;
use tantivy_spatial::plane::Plane;
use tantivy_spatial::sphere::Sphere;
use tantivy_spatial::surface::Surface;

use crate::OpaqueGeoJson;

#[cfg(feature = "raddle-scale")]
pub mod measure;

pub(crate) const EXTENSIONS: &[&str] = &["cells", "edges", "docids"];

fn decode(file: &FileSlice) -> tantivy::Result<CompositeFile> {
    #[cfg(feature = "raddle-scale")]
    measure::DECODES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(CompositeFile::open(file)?)
}

// The on-disk layout does not identify a surface. Only the schema does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpatialSurface {
    Sphere,
    Plane,
}

impl SpatialSurface {
    pub(crate) fn from_name(name: &str) -> tantivy::Result<Self> {
        match name {
            "sphere" => Ok(Self::Sphere),
            "plane" => Ok(Self::Plane),
            _ => Err(TantivyError::InvalidArgument(format!(
                "spatial index '{name}' is not registered"
            ))),
        }
    }
}

/// Shared by all three captured components and clones of one segment reader.
pub(crate) struct SpatialReaders {
    fields: HashMap<Field, SpatialFieldReader>,
}

impl SpatialReaders {
    pub(crate) fn new(
        schema: &Schema,
        cells: &FileSlice,
        edges: &FileSlice,
        doc_ids: &FileSlice,
    ) -> tantivy::Result<Self> {
        let cells = decode(cells)?;
        let edges = decode(edges)?;
        let doc_ids = decode(doc_ids)?;
        let mut fields = HashMap::new();
        for (field, entry) in schema.fields() {
            let Some(surface) = OpaqueGeoJson::index_name(entry)? else {
                continue;
            };
            // Even fields without values have entries in all three directories.
            let member = |file: &CompositeFile, ext: &str| -> tantivy::Result<OwnedBytes> {
                let slice = file.open_read(field).ok_or_else(|| {
                    DataCorruption::comment_only(format!(
                        "missing .{ext} member for spatial field '{}'",
                        entry.name()
                    ))
                })?;
                Ok(slice.read_bytes()?)
            };
            let data = SpatialFieldReader {
                surface: SpatialSurface::from_name(surface)?,
                cells: member(&cells, "cells")?,
                edges: member(&edges, "edges")?,
                doc_ids: member(&doc_ids, "docids")?,
            };
            data.check_layout()?;
            fields.insert(field, data);
        }
        #[cfg(feature = "raddle-scale")]
        measure::READERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self { fields })
    }

    fn missing() -> TantivyError {
        TantivyError::InvalidArgument(
            "missing retained spatial reader; register the Riffle spatial plugin".into(),
        )
    }

    fn get(reader: &SegmentReader) -> tantivy::Result<&Self> {
        reader
            .plugin_reader::<Self>("cells")?
            .ok_or_else(Self::missing)
    }
}

/// Shared component bytes for one spatial field. Cloning copies the handles,
/// not the underlying data (mmap-backed for MmapDirectory).
#[derive(Clone)]
pub struct SpatialFieldReader {
    pub(crate) surface: SpatialSurface,
    cells: OwnedBytes,
    edges: OwnedBytes,
    doc_ids: OwnedBytes,
}

impl SpatialFieldReader {
    // The algorithm readers borrow their inputs and check the directory layouts.
    // This is a footer and extent check, not a traversal of the spatial data.
    fn check_layout(&self) -> tantivy::Result<()> {
        let cells = CellIndexReader::open_with_doc_ids(&self.cells, &self.doc_ids)?;
        if cells.cell_count() != 0 && !cells.has_doc_ids() {
            return Err(DataCorruption::comment_only("missing spatial document ids").into());
        }
        match self.surface {
            SpatialSurface::Sphere => {
                self.edges::<Sphere>()?;
            }
            SpatialSurface::Plane => {
                self.edges::<Plane>()?;
            }
        }
        Ok(())
    }

    /// Resolve a declared field from a registered spatial reader. Missing
    /// registration, incompatible state or a missing entry is always an error.
    pub fn retained(reader: &SegmentReader, field: Field) -> tantivy::Result<Self> {
        SpatialReaders::get(reader)?
            .fields
            .get(&field)
            .cloned()
            .ok_or_else(|| {
                DataCorruption::comment_only(format!("missing retained spatial field {field:?}"))
                    .into()
            })
    }

    /// Read-only compatibility API. Non-spatial fields have no entry. Only an
    /// index with no spatial owner may decode the files by name.
    pub fn open(reader: &SegmentReader, field: Field) -> tantivy::Result<Option<Self>> {
        match reader.plugin_reader::<SpatialReaders>("cells")? {
            Some(state) => Ok(state.fields.get(&field).cloned()),
            None if registered(reader) => Err(SpatialReaders::missing()),
            None => Self::open_unregistered(reader, field),
        }
    }

    /// A predicate has already resolved the field in the schema.
    pub(crate) fn for_query(reader: &SegmentReader, field: Field) -> tantivy::Result<Self> {
        Self::open(reader, field)?.ok_or_else(|| {
            DataCorruption::comment_only(format!("missing spatial field {field:?}")).into()
        })
    }

    fn open_unregistered(reader: &SegmentReader, field: Field) -> tantivy::Result<Option<Self>> {
        let Some(name) = OpaqueGeoJson::index_name(reader.schema().get_field_entry(field))? else {
            return Ok(None);
        };
        let cells = open_component(reader, "cells")?;
        let edges = open_component(reader, "edges")?;
        let doc_ids = open_component(reader, "docids")?;
        let (Some(cells), Some(edges)) = (cells.open_read(field), edges.open_read(field)) else {
            return Ok(None);
        };
        Ok(Some(Self {
            surface: SpatialSurface::from_name(name)?,
            cells: cells.read_bytes()?,
            edges: edges.read_bytes()?,
            doc_ids: match doc_ids.open_read(field) {
                Some(file) => file.read_bytes()?,
                None => OwnedBytes::empty(),
            },
        }))
    }

    fn check_surface<S: Surface>(&self) -> io::Result<()> {
        let dimensions = match self.surface {
            SpatialSurface::Sphere => Sphere::DIMENSIONS,
            SpatialSurface::Plane => Plane::DIMENSIONS,
        };
        if dimensions != S::DIMENSIONS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "wrong spatial surface: {:?} requires {dimensions} dimensions, requested {}",
                    self.surface,
                    S::DIMENSIONS
                ),
            ));
        }
        Ok(())
    }

    /// Build a lightweight edge view only for the schema-declared dimensions.
    pub fn edges<S: Surface>(&self) -> io::Result<EdgeReader<'_, S>> {
        self.check_surface::<S>()?;
        EdgeReader::<S>::open(&self.edges)
    }

    pub fn cells_bytes(&self) -> &[u8] {
        &self.cells
    }
    pub fn edges_bytes(&self) -> &[u8] {
        &self.edges
    }
    pub fn doc_ids_bytes(&self) -> &[u8] {
        &self.doc_ids
    }
}

fn registered(reader: &SegmentReader) -> bool {
    reader.index().custom_plugins().iter().any(|plugin| {
        plugin
            .extensions()
            .iter()
            .any(|ext| EXTENSIONS.contains(ext))
    })
}

fn open_component(reader: &SegmentReader, extension: &str) -> tantivy::Result<CompositeFile> {
    #[cfg(feature = "raddle-scale")]
    measure::LEGACY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = reader.open_read(SegmentComponent::Custom(extension.to_owned()))?;
    decode(&file)
}

pub mod stats;

#[cfg(test)]
mod tests;
