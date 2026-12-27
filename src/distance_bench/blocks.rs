//! Cache document lists for the lifetime of one open index.

use std::collections::HashMap;
use std::io;
use std::ops::Deref;

use tantivy::index::SegmentId;
use tantivy::schema::Field;
use tantivy::SegmentReader;
use tantivy_spatial::cell_index_reader::{CellIndexSource, DocIdBlocks};

use super::*;

type Key = (SegmentId, Field);

pub(super) struct IndexedField {
    key: Key,
    spatial: SpatialFieldReader,
}

impl IndexedField {
    pub(super) fn open(reader: &SegmentReader, field: Field) -> tantivy::Result<Option<Self>> {
        Ok(
            SpatialFieldReader::open(reader, field)?.map(|spatial| Self {
                key: (reader.segment_id(), field),
                spatial,
            }),
        )
    }
}

impl Deref for IndexedField {
    type Target = SpatialFieldReader;

    fn deref(&self) -> &Self::Target {
        &self.spatial
    }
}

impl CellIndexSource for IndexedField {
    type Id = Key;

    fn identity(&self) -> Key {
        self.key
    }

    fn cells_bytes(&self) -> &[u8] {
        self.spatial.cells_bytes()
    }

    fn doc_ids_bytes(&self) -> &[u8] {
        self.spatial.doc_ids_bytes()
    }
}

#[derive(Default)]
pub(super) struct BlockCache {
    fields: HashMap<Key, DocIdBlocks<IndexedField>>,
}

impl BlockCache {
    fn build(searcher: &Searcher) -> Result<Self> {
        let field = searcher.schema().get_field("geometry")?;
        let mut fields = HashMap::new();
        for reader in searcher.segment_readers() {
            // The query gets its own field handles. No mapping is kept by the cache.
            if let Some(source) = IndexedField::open(reader, field)? {
                fields.insert(source.identity(), DocIdBlocks::build(&source)?);
            }
        }
        Ok(Self { fields })
    }

    pub(super) fn reader<'a>(&'a self, field: &'a IndexedField) -> io::Result<CellIndexReader<'a>> {
        match self.fields.get(&field.identity()) {
            Some(blocks) => blocks.open_reader(field),
            None => CellIndexReader::open_with_doc_ids(field.cells_bytes(), field.doc_ids_bytes()),
        }
    }

    pub(super) fn prepare(searcher: &Searcher, enabled: bool) -> Result<(Self, Value)> {
        if !enabled {
            return Ok((Self::default(), Value::Null));
        }
        let start = Instant::now();
        let cache = Self::build(searcher)?;
        let elapsed = start.elapsed();
        let bytes: usize = cache.fields.values().map(DocIdBlocks::num_bytes).sum();
        let report = json!({
            "build_ns": elapsed.as_nanos(),
            "fields": cache.fields.len(),
            "list_bytes": bytes,
        });
        Ok((cache, report))
    }
}

#[cfg(test)]
mod tests {
    use tantivy::indexer::NoMergePolicy;
    use tantivy::schema::{Schema, Term, STRING};
    use tantivy::IndexWriter;

    use super::*;

    #[test]
    fn test_blocks_follow_the_field_across_delete_only_reloads() -> Result<()> {
        let mut schema = Schema::builder();
        let id = schema.add_text_field("id", STRING);
        let options = json!({"index": "sphere"});
        let geometry = schema.add_custom_field("geometry", "spatial", options.clone());
        let other = schema.add_custom_field("other", "spatial", options);
        let index = riffle::create_index_in_ram(schema.build())?;
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let point = br#"{"type":"Point","coordinates":[1,2]}"#;
        for value in ["one", "two"] {
            let mut doc = TantivyDocument::new();
            doc.add_text(id, value);
            doc.add_custom(geometry, point);
            doc.add_custom(other, point);
            writer.add_document(doc)?;
        }
        writer.commit()?;
        let reader = index.reader()?;
        let cache = BlockCache::build(&reader.searcher())?;
        let entry = cache.fields.values().next().unwrap();
        writer.delete_term(Term::from_field_text(id, "one"));
        writer.commit()?;
        reader.reload()?;
        let searcher = reader.searcher();
        let segment = &searcher.segment_readers()[0];
        assert_eq!(segment.num_deleted_docs(), 1);
        let source = IndexedField::open(segment, geometry)?.unwrap();
        let second = IndexedField::open(segment, other)?.unwrap();
        assert_eq!(source.cells_bytes(), second.cells_bytes());
        assert_eq!(source.doc_ids_bytes(), second.doc_ids_bytes());
        assert!(entry.open_reader(&source)?.has_doc_ids());
        assert!(entry.open_reader(&second).is_err());
        // There is no entry for the second field. Its raw reader still works.
        assert!(cache.reader(&second)?.has_doc_ids());
        Ok(())
    }
}
