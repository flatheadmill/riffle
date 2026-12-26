//! Independent map scan. Batches are byte ranges of framed source records,
//! not Tantivy segments. Only the oracle hits and batch ledger survive it.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{oracle, support, Feature, Ids, Result};

const MANIFEST: &str = "4da9bd55b24269ef3d049f654e47e7857b76503d0a207dd34aae756c0c2e8242";
const STREAM: &str = "fa99b9ea46bd10bd4e6ca8d544b6175c194a176ecee57dc626467ed3f2242df9";
const FILE: &str = "features.geojsonseq";
const BATCH_DOCS: u64 = 50_000;
const BATCH_BYTES: u64 = 32 << 20;
pub(super) const PARK: &str = "osm:w570064954";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub(super) struct Batch {
    pub through_line: u64,
    pub through_byte: u64,
    pub rows: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub(super) struct Source {
    pub manifest: Value,
    pub manifest_sha256: String,
    bounds: Value,
    pub census: Value,
    pub parents: u64,
    pub rows: u64,
    pub batches: Vec<Batch>,
    pub same: Ids,
    pub separate: Ids,
    pub park_geometry: String,
    pub keys: BTreeMap<String, u64>,
    pub poles: usize,
    pub pole_ids_sha256: String,
    pub i90: oracle::Suite,
}

pub(super) fn reader(input: &Path) -> Result<BufReader<File>> {
    Ok(BufReader::new(File::open(input.join(FILE))?))
}

pub(super) fn next(file: &mut BufReader<File>, buffer: &mut Vec<u8>) -> Result<bool> {
    buffer.clear();
    let size = file
        .by_ref()
        .take(BATCH_BYTES + 1)
        .read_until(b'\n', buffer)?;
    if size == 0 {
        return Ok(false);
    }
    if size as u64 > BATCH_BYTES || buffer[0] != 0x1e || buffer[size - 1] != b'\n' {
        return Err("oversized or unframed source record".into());
    }
    Ok(true)
}

pub(super) fn parse(buffer: &[u8]) -> Result<Feature<'_>> {
    Ok(serde_json::from_slice(&buffer[1..buffer.len() - 1])?)
}

// Stable IDs are unique ASCII osm:<entity> strings without line breaks.
pub(super) fn ids_digest(mut ids: Vec<String>) -> String {
    ids.sort_unstable();
    let mut hash = Sha256::new();
    for id in ids {
        hash.update(id.as_bytes());
        hash.update(b"\n");
    }
    format!("{:x}", hash.finalize())
}

pub(super) fn historical(input: &Path) -> Result<Source> {
    let manifest = fs::read(input.join("manifest.json"))?;
    if support::sha256(&manifest) != MANIFEST {
        return Err("not the historical south-dakota-251010 conversion manifest".into());
    }
    let source = scan(input, &manifest, BATCH_DOCS, BATCH_BYTES)?;
    if source.manifest["files"][FILE] != STREAM
        || source.parents != 1_225_614
        || source.same.len() != 830
        || source.separate.len() != 839
    {
        return Err("historical population or school witnesses changed".into());
    }
    source.i90.verify()?;
    if source.keys.len() != 1155 || source.poles == 0 {
        return Err("historical key census changed".into());
    }
    Ok(source)
}

pub(super) fn scan(input: &Path, manifest: &[u8], docs: u64, bytes: u64) -> Result<Source> {
    let mut source = Source {
        manifest: serde_json::from_slice(manifest)?,
        manifest_sha256: support::sha256(manifest),
        bounds: json!({"documents":docs,"bytes":bytes}),
        census: Value::Null,
        parents: 0,
        rows: 0,
        batches: vec![],
        same: Ids::new(),
        separate: Ids::new(),
        park_geometry: String::new(),
        keys: BTreeMap::new(),
        poles: 0,
        pole_ids_sha256: String::new(),
        i90: oracle::Suite::default(),
    };
    let group = raddle::Group::from_schema(&super::profile()?.0)?;
    let mut values = HashSet::new();
    let mut poles = Vec::new();
    let mut roads = oracle::Scan::default();
    let (mut key_bytes, mut value_bytes) = (0u64, 0u64);
    let (mut max_rows, mut max_encoded, mut max_decoded) = (0usize, 0usize, 0u64);
    let mut file = reader(input)?;
    let mut buffer = Vec::new();
    let mut digest = Sha256::new();
    let mut batch = Sha256::new();
    let (mut end, mut start, mut count, mut rows) = (0u64, 0, 0, 0);
    loop {
        let more = next(&mut file, &mut buffer)?;
        // Finish the old batch before admitting the record that crossed the limit.
        let size = buffer.len() as u64;
        if count != 0 && (!more || count == docs || end - start + size > bytes) {
            source.batches.push(Batch {
                through_line: source.parents,
                through_byte: end,
                rows,
                sha256: format!("{:x}", batch.finalize_reset()),
            });
            start = end;
            count = 0;
            rows = 0;
        }
        if !more {
            break;
        }
        let feature = parse(&buffer)?;
        if size > bytes {
            return Err("record exceeds batch bytes".into());
        }
        let tags = &feature.properties;
        let id = format!("osm:{}", feature.source.entity);
        let (encoded, decoded) = group.admission_bytes(super::tags(&group, tags)?)?;
        max_rows = max_rows.max(tags.len());
        max_encoded = max_encoded.max(encoded);
        max_decoded = max_decoded.max(decoded);
        for (key, value) in tags {
            key_bytes += key.len() as u64;
            value_bytes += value.len() as u64;
            *source.keys.entry(key.clone()).or_default() += 1;
            if !values.contains(value) {
                values.insert(value.clone());
            }
        }
        if tags.get("amenity").is_some_and(|v| v == "school") {
            source.same.insert(id.clone());
        }
        let separate = tags.contains_key("amenity") && tags.values().any(|v| v == "school");
        roads.add(&feature, &id, separate)?;
        if tags.get("power").is_some_and(|v| v == "pole") {
            poles.push(id.clone());
        }
        if separate {
            source.separate.insert(id.clone());
        }
        // The independently identified Riverside/James River witness. Keep
        // its actual source bytes, not a geometry retrieved from the index.
        if id == PARK {
            if !source.park_geometry.is_empty()
                || tags.get("leisure").map(String::as_str) != Some("park")
                || tags.get("name").map(String::as_str) != Some("Riverside Park")
            {
                return Err("unexpected park witness".into());
            }
            source.park_geometry = feature.geometry.get().to_owned();
        }
        source.parents += 1;
        source.rows += tags.len() as u64;
        count += 1;
        rows += tags.len() as u64;
        end += size;
        digest.update(&buffer);
        batch.update(&buffer);
    }
    if source.manifest["files"][FILE] != format!("{:x}", digest.finalize())
        || source.manifest["counts"]["admitted"] != source.parents
        || source.park_geometry.is_empty()
    {
        return Err("source stream does not match manifest or lacks the park witness".into());
    }
    if source.keys.values().sum::<u64>() != source.rows {
        return Err("key census lost rows".into());
    }
    source.poles = poles.len();
    source.pole_ids_sha256 = ids_digest(poles);
    source.i90 = roads.finish(&source.same, &source.separate);
    let terms = (source.keys.len() + values.len()) as u64;
    let postings = source.rows * 2;
    let remaining = |n| {
        u64::from(u32::MAX)
            .checked_sub(n)
            .ok_or("corpus exceeds u32")
    };
    source.census = json!({
        "distinct_keys":source.keys.len(),"distinct_values":values.len(),
        "key_bytes":key_bytes,"value_bytes":value_bytes,"terms":terms,"postings":postings,
        "max_rows":max_rows,"max_encoded_bytes":max_encoded,"max_decoded_cost":max_decoded,
        "encoded_headroom":raddle::MAX_ENCODED_PARENT_BYTES - max_encoded,
        "decoded_headroom":raddle::MAX_DECODED_PARENT_BYTES as u64 - max_decoded,
        "u32_headroom":{"parents":remaining(source.parents)?,"rows":remaining(source.rows)?,
            "terms":remaining(terms)?,"postings":remaining(postings)?}
    });
    Ok(source)
}
