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

use crate::OpaqueGeoJson;

#[cfg(feature = "raddle-scale")]
pub mod measure;

pub(crate) const EXTENSIONS: &[&str] = &["cells", "edges", "docids"];

fn decode(file: &FileSlice) -> tantivy::Result<CompositeFile> {
    #[cfg(feature = "raddle-scale")]
    measure::DECODES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(CompositeFile::open(file)?)
}

/// The host retains the component slices once finish has checked every field.
pub(crate) struct SpatialReaders;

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
                cells: member(&cells, "cells")?,
                edges: member(&edges, "edges")?,
                doc_ids: member(&doc_ids, "docids")?,
            };
            data.check_layout(surface)?;
        }
        #[cfg(feature = "raddle-scale")]
        measure::READERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self)
    }

    pub(crate) fn get(reader: &SegmentReader) -> tantivy::Result<&Self> {
        reader.plugin_reader::<Self>("cells")?.ok_or_else(|| {
            TantivyError::InvalidArgument(
                "missing retained spatial reader; register the Riffle spatial plugin".into(),
            )
        })
    }
}

/// Mapped component slices for one spatial field in a segment.
pub struct SpatialFieldReader {
    cells: OwnedBytes,
    edges: OwnedBytes,
    doc_ids: OwnedBytes,
}

impl SpatialFieldReader {
    // The algorithm readers borrow their inputs and check the directory layouts.
    // This is a footer and extent check, not a traversal of the spatial data.
    fn check_layout(&self, surface: &str) -> tantivy::Result<()> {
        let cells = CellIndexReader::open_with_doc_ids(&self.cells, &self.doc_ids)?;
        if cells.cell_count() != 0 && !cells.has_doc_ids() {
            return Err(DataCorruption::comment_only("missing spatial document ids").into());
        }
        match surface {
            "sphere" => {
                EdgeReader::<Sphere>::open(&self.edges)?;
            }
            "plane" => {
                EdgeReader::<Plane>::open(&self.edges)?;
            }
            _ => {
                return Err(TantivyError::InvalidArgument(format!(
                    "spatial index '{surface}' is not registered"
                )))
            }
        }
        Ok(())
    }

    pub fn open(reader: &SegmentReader, field: Field) -> tantivy::Result<Option<Self>> {
        if registered(reader) {
            SpatialReaders::get(reader)?;
        }
        let cells = open_component(reader, "cells")?;
        let edges = open_component(reader, "edges")?;
        let doc_ids = open_component(reader, "docids")?;
        let (Some(cells), Some(edges)) = (cells.open_read(field), edges.open_read(field)) else {
            return Ok(None);
        };
        Ok(Some(Self {
            cells: cells.read_bytes()?,
            edges: edges.read_bytes()?,
            doc_ids: match doc_ids.open_read(field) {
                Some(file) => file.read_bytes()?,
                None => OwnedBytes::empty(),
            },
        }))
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

pub(crate) fn open_component(
    reader: &SegmentReader,
    extension: &str,
) -> tantivy::Result<CompositeFile> {
    #[cfg(feature = "raddle-scale")]
    if !registered(reader) {
        measure::LEGACY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let file = reader.open_read(SegmentComponent::Custom(extension.to_owned()))?;
    decode(&file)
}

pub mod stats;
