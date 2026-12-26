//! The only checkpoint is the payload of the committed Tantivy generation.
//! Rebuild derived evidence by running the same splitter without a writer.
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use riffle::spatial::SpatialFieldReader;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::collector::DocSetCollector;
use tantivy::indexer::NoMergePolicy;
use tantivy::query::TermQuery;
use tantivy::schema::{IndexRecordOption, Value as _};
use tantivy::{Index, IndexSettings, IndexWriter, Searcher, TantivyDocument, Term};
use tantivy_spatial::cell_index_reader::CellIndexReader;
use tantivy_spatial::edge_reader::EdgeReader;
use tantivy_spatial::sphere::Sphere;
use tempfile::NamedTempFile;

use super::protocol::{PREFIX, RECEIPT};
use super::{fuzzy, schema, support, Cursor, Fields, Result};

const STREAM: &str = "features.geojsonseq";
const LEDGER: &str = "batches.jsonl";
#[cfg(not(test))]
const WRITER_MEMORY: usize = 128_000_000;
// Exercise Tantivy memory flushes within a logical batch on a small fixture.
#[cfg(test)]
const WRITER_MEMORY: usize = 15_000_000;

#[cfg(test)]
fn interrupt(stage: &str, at: u64) {
    if std::env::var("RIFFLE_TEST_STOP").is_ok_and(|stop| stop == format!("{stage}:{at}")) {
        // Deliberately skip Drop (writer rollback, temporary file cleanup, etc.).
        std::process::exit(86);
    }
}

#[derive(Clone, Copy, Serialize)]
struct Bounds {
    batch_size: usize,
    batch_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Ingesting,
    Eof,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    documents: usize,
    bytes: usize,
    through_byte: u64,
    through_line: u64,
    through_source_ordinal: u64,
    source_sha256: String,
}

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    identity: Value,
    phase: Phase,
    cursor: Cursor,
    byte_end: u64,
    prefix_sha256: String,
    batch_count: u64,
    last_batch: Option<Batch>,
    batches_sha256: String,
}

fn digest(hash: &Sha256) -> String {
    format!("{:x}", hash.clone().finalize())
}

impl Checkpoint {
    fn load(payload: Option<&str>, identity: &Value) -> Result<Self> {
        let body = payload
            .and_then(|p| p.strip_prefix(PREFIX))
            .ok_or("missing or unsupported named-places checkpoint")?;
        let saved: Self = serde_json::from_str(body)?;
        if &saved.identity != identity {
            return Err(
                "resume identity mismatch: verify the manifest, bounds and original builder".into(),
            );
        }
        Ok(saved)
    }

    fn publish(&self, writer: &mut IndexWriter) -> Result<()> {
        let payload = format!("{PREFIX}{}", serde_json::to_string(self)?);
        let mut prepared = writer.prepare_commit()?;
        prepared.set_payload(&payload);
        #[cfg(test)]
        interrupt("prepared", self.batch_count);
        prepared.commit()?;
        #[cfg(test)]
        interrupt("published", self.batch_count);
        Ok(())
    }
}

struct Stream<'a> {
    input: BufReader<File>,
    pending: Vec<u8>,
    dataset: &'a str,
    fields: Fields,
    bounds: Bounds,
    cursor: Cursor,
    byte_end: u64,
    hash: Sha256,
    batch_count: u64,
    last_batch: Option<Batch>,
    ledger: NamedTempFile,
    ledger_hash: Sha256,
}

impl Stream<'_> {
    // Read one batch, retaining the first record of the next batch in pending.
    // Read-ahead never enters the cursor or either digest until admitted.
    fn next_batch(&mut self, writer: Option<&IndexWriter>) -> Result<Phase> {
        let mut documents = 0;
        let mut bytes = 0;
        let mut batch_hash = Sha256::new();
        let phase = loop {
            if self.pending.is_empty() {
                self.input
                    .by_ref()
                    .take(self.bounds.batch_bytes as u64 + 1)
                    .read_until(b'\n', &mut self.pending)?;
            }
            let len = self.pending.len();
            if len == 0 {
                break Phase::Eof;
            }
            let line = self.cursor.line + 1;
            if len > self.bounds.batch_bytes {
                return Err(format!("line {line} exceeds batch byte limit").into());
            }
            if self.pending[0] != 0x1e || self.pending[len - 1] != b'\n' {
                return Err(format!("invalid GeoJSONSeq framing on line {line}").into());
            }
            if documents == self.bounds.batch_size || len > self.bounds.batch_bytes - bytes {
                break Phase::Ingesting;
            }
            let feature = serde_json::from_slice(&self.pending[1..len - 1])
                .map_err(|e| format!("line {line}: {e}"))?;
            let doc = self
                .cursor
                .document(feature, self.fields, self.dataset)
                .map_err(|e| format!("line {line}: {e}"))?;
            if let Some(writer) = writer {
                writer.add_document(doc)?;
                #[cfg(test)]
                interrupt("document", line);
            }
            self.hash.update(&self.pending);
            batch_hash.update(&self.pending);
            self.byte_end += len as u64;
            documents += 1;
            bytes += len;
            self.pending.clear();
        };
        if documents != 0 {
            let batch = Batch {
                documents,
                bytes,
                through_byte: self.byte_end,
                through_line: self.cursor.line,
                through_source_ordinal: self.cursor.ordinal,
                source_sha256: digest(&batch_hash),
            };
            let mut row = serde_json::to_vec(&batch)?;
            row.push(b'\n');
            self.ledger.write_all(&row)?;
            self.ledger_hash.update(&row);
            self.batch_count += 1;
            self.last_batch = Some(batch);
        }
        Ok(phase)
    }

    fn checkpoint(&self, identity: &Value, phase: Phase) -> Checkpoint {
        Checkpoint {
            identity: identity.clone(),
            phase,
            cursor: self.cursor.clone(),
            byte_end: self.byte_end,
            prefix_sha256: digest(&self.hash),
            batch_count: self.batch_count,
            last_batch: self.last_batch.clone(),
            batches_sha256: digest(&self.ledger_hash),
        }
    }

    fn replay(&mut self, saved: &Checkpoint) -> Result<()> {
        let mut phase = Phase::Ingesting;
        // The empty stream still distinguishes its initial and EOF commits.
        while self.batch_count < saved.batch_count || saved.phase == Phase::Eof {
            phase = self.next_batch(None)?;
            if phase == Phase::Eof || self.byte_end >= saved.byte_end {
                break;
            }
        }
        if self.checkpoint(&saved.identity, phase) != *saved {
            return Err("source prefix or logical batch ledger does not match checkpoint".into());
        }
        Ok(())
    }
}

fn verify_index(index: &Index, fields: Fields, cursor: &Cursor, dataset: &str) -> Result<Searcher> {
    let searcher = index.reader()?.searcher();
    if searcher.num_docs() != cursor.line {
        return Err("committed document count mismatch".into());
    }
    for segment in searcher.segment_readers() {
        if segment.num_deleted_docs() != 0 {
            return Err("cannot resume an index with deletions".into());
        }
        let spatial = SpatialFieldReader::open(segment, fields.geometry)?
            .ok_or("missing spatial field in committed segment")?;
        let cells =
            CellIndexReader::open_with_doc_ids(spatial.cells_bytes(), spatial.doc_ids_bytes())?;
        if cells.cell_count() != 0 && !cells.has_doc_ids() {
            return Err("missing spatial document ids".into());
        }
        EdgeReader::<Sphere>::open(spatial.edges_bytes())?;
    }
    if cursor.line > 0 {
        let find = |line| {
            searcher.search(
                &TermQuery::new(
                    Term::from_field_u64(fields.source_line, line),
                    IndexRecordOption::Basic,
                ),
                &DocSetCollector,
            )
        };
        let hits = find(cursor.line)?;
        if hits.len() != 1 || !find(cursor.line + 1)?.is_empty() {
            return Err("index does not end at the committed source line".into());
        }
        let doc: TantivyDocument = searcher.doc(*hits.iter().next().unwrap())?;
        let (rank, id) = cursor.entity;
        let kind = ["n", "w", "r"]
            .get(rank as usize)
            .ok_or("invalid checkpoint entity")?;
        let entity = format!("osm:{kind}{id}");
        let text = |field| doc.get_first(field).and_then(|value| value.as_str());
        let number = |field| doc.get_first(field).and_then(|value| value.as_u64());
        if text(fields.names.identity) != Some(entity.as_str())
            || text(fields.dataset) != Some(dataset)
            || number(fields.ordinal) != Some(cursor.ordinal)
            || number(fields.source_line) != Some(cursor.line)
        {
            return Err("stored source boundary does not match checkpoint".into());
        }
    }
    Ok(searcher)
}

fn finish(dir: &Path, ledger: NamedTempFile, receipt: &Value) -> Result<()> {
    let path = dir.join(RECEIPT);
    let mut bytes = serde_json::to_vec_pretty(receipt)?;
    bytes.push(b'\n');
    let exists = path.try_exists()?;
    if exists && fs::read(&path)? != bytes {
        return Err("conflicting corpus ingest receipt".into());
    }
    // A torn or corrupted progress file cannot advance or invalidate the cursor.
    // Replacing the derived ledger is safe only after matching any existing receipt.
    let parent = File::open(dir)?;
    ledger.as_file().sync_all()?;
    ledger.persist(dir.join(LEDGER))?;
    parent.sync_all()?;
    #[cfg(test)]
    interrupt("ledger", 0);
    if !exists {
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        #[cfg(test)]
        interrupt("receipt", 0);
        tmp.persist_noclobber(path)?;
    }
    parent.sync_all()?;
    Ok(())
}

pub(super) fn build(
    input: &Path,
    dir: &Path,
    batch_size: usize,
    batch_bytes: usize,
    resume: bool,
) -> Result<()> {
    if batch_size == 0 || batch_bytes == 0 || batch_bytes == usize::MAX {
        return Err("invalid batch limits".into());
    }
    let bounds = Bounds {
        batch_size,
        batch_bytes,
    };
    let manifest = fs::read(input.join("manifest.json"))?;
    let conversion: Value = serde_json::from_slice(&manifest)?;
    let source = conversion["source_sha256"]
        .as_str()
        .ok_or("missing source hash")?;
    let expected = conversion["files"][STREAM]
        .as_str()
        .ok_or("missing stream hash")?;
    let dataset = format!("osm:osm-shape-v1:{source}:{expected}");
    if conversion["policy"] != "osm-shape-v1"
        || conversion["dataset"] != dataset
        || [source, expected]
            .iter()
            .any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("invalid conversion policy or dataset".into());
    }
    let input = BufReader::new(File::open(input.join(STREAM))?);
    let (schema, fields) = schema();
    let settings = IndexSettings::default();
    let plugin = riffle::opaque_spatial_plugin();
    let identity = json!({
        "dataset": dataset,
        "manifest_sha256": support::sha256(&manifest),
        "schema_sha256": support::sha256(&serde_json::to_vec(&schema)?),
        "settings": settings,
        // The pinned tantivy-spatial source in builder.dependencies supplies
        // the format readers; reject incompatible component headers on reopen.
        "spatial": {"field_type":"spatial", "index":"sphere", "extensions":plugin.extensions()},
        "bounds": bounds, "writer_memory": WRITER_MEMORY,
        "builder": support::executable_record()?,
    });
    let index = if resume {
        riffle::open_opaque_index(dir)?
    } else {
        fs::create_dir(dir)?;
        riffle::create_opaque_index(dir, schema.clone())?
    };
    fuzzy::register_tokenizers(&index);
    let mut writer: IndexWriter = index.writer_with_num_threads(1, WRITER_MEMORY)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));

    // Do not rely on a snapshot read before acquiring the writer lock.
    let meta = index.load_metas()?;
    if meta.schema != schema
        || meta.index_settings != settings
        || meta.persisted_custom_extensions != plugin.extensions()
    {
        return Err("unexpected schema, settings or spatial plugin extensions".into());
    }
    let checkpoint = if resume {
        let saved = Checkpoint::load(meta.payload.as_deref(), &identity)?;
        if saved.phase == Phase::Ingesting && dir.join(RECEIPT).try_exists()? {
            return Err("receipt present during partial ingest".into());
        }
        let damaged = index.validate_checksum()?;
        if !damaged.is_empty() {
            return Err(format!("damaged committed index files: {damaged:?}").into());
        }
        verify_index(&index, fields, &saved.cursor, &dataset)?;
        Some(saved)
    } else {
        None
    };
    drop(meta);
    let mut stream = Stream {
        input,
        pending: Vec::new(),
        dataset: &dataset,
        fields,
        bounds,
        cursor: Cursor::default(),
        byte_end: 0,
        hash: Sha256::new(),
        batch_count: 0,
        last_batch: None,
        ledger: NamedTempFile::new_in(dir)?,
        ledger_hash: Sha256::new(),
    };
    let complete = |state: &Checkpoint| -> Result<()> {
        if state.prefix_sha256 != expected || conversion["counts"]["admitted"] != state.cursor.line
        {
            return Err("conversion digest or count mismatch".into());
        }
        Ok(())
    };
    let mut state = if let Some(saved) = checkpoint {
        stream.replay(&saved)?;
        if saved.phase == Phase::Eof {
            complete(&saved)?;
        } else {
            writer.garbage_collect_files().wait()?;
        }
        saved
    } else {
        let header = stream.checkpoint(&identity, Phase::Ingesting);
        header.publish(&mut writer)?;
        header
    };
    while state.phase != Phase::Eof {
        let phase = stream.next_batch(Some(&writer))?;
        state = stream.checkpoint(&identity, phase);
        if phase == Phase::Eof {
            complete(&state)?;
        }
        state.publish(&mut writer)?;
    }

    let meta = index.load_metas()?;
    if Checkpoint::load(meta.payload.as_deref(), &identity)? != state {
        return Err("unexpected EOF generation".into());
    }
    let searcher = verify_index(&index, fields, &state.cursor, &dataset)?;
    let mut segments = support::segments(&searcher);
    segments.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let totals = json!({
        "dataset": dataset, "committed": state.cursor.line, "labeled": state.cursor.labeled,
        "promotion_failures": state.cursor.promotion_failures, "segments": segments.len(),
    });
    let receipt = json!({
        "version": 2,
        "conversion": conversion, "manifest_sha256": identity["manifest_sha256"],
        "batch_size": batch_size, "batch_bytes": batch_bytes, "totals": totals,
        "batches_sha256": state.batches_sha256, "segments": segments,
        "eof_payload_sha256": support::sha256(meta.payload.as_deref().unwrap().as_bytes()),
    });
    // wait_merging_threads consumes the writer and releases its lock.
    finish(dir, stream.ledger, &receipt)?;
    writer.wait_merging_threads()?;
    println!("{totals}");
    Ok(())
}
