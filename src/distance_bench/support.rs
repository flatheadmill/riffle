use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::Searcher;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub const INGEST_RECORD: &str = "source-ingest.json";

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = BufReader::new(File::open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn dependency_sources(lock: &str) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut sections = Vec::<(bool, BTreeMap<&str, String>)>::new();
    let mut active = false;
    for line in lock.lines().map(str::trim) {
        if line.starts_with('[') {
            active = matches!(line, "[[package]]" | "[[patch.unused]]");
            if active {
                sections.push((line == "[[patch.unused]]", BTreeMap::new()));
            }
        } else if active {
            if let Some((key, value)) = line.split_once(" = ") {
                if matches!(key, "name" | "version" | "source") {
                    // Cargo writes these package identifiers as quoted strings.
                    sections
                        .last_mut()
                        .unwrap()
                        .1
                        .insert(key, serde_json::from_str(value)?);
                }
            }
        }
    }
    let mut dependencies = Vec::new();
    let mut unused_patches = Vec::new();
    for (unused, fields) in sections {
        if matches!(
            fields.get("name").map(String::as_str),
            Some("tantivy" | "tantivy-spatial" | "tantivy-common")
        ) {
            let package = json!({
                "name": fields["name"], "version": fields["version"],
                "source": fields.get("source").map(String::as_str).unwrap_or("local (no source in lock)"),
            });
            if unused {
                unused_patches.push(package);
            } else {
                dependencies.push(package);
            }
        }
    }
    Ok((dependencies, unused_patches))
}

pub fn executable_record() -> Result<Value> {
    let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"));
    let (dependencies, unused_patches) = dependency_sources(lock)?;
    Ok(json!({
        "sha256": file_sha256(&std::env::current_exe()?)?,
        "package_version": env!("CARGO_PKG_VERSION"),
        "cargo_lock_sha256": sha256(lock.as_bytes()),
        "dependencies": dependencies,
        "unused_patches": unused_patches,
    }))
}

pub fn create_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().write(true).create_new(true).open(path)?)
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    if path.try_exists()? {
        return Err(format!("output already exists: {}", path.display()).into());
    }
    let temporary = path.with_file_name(format!(
        "{}.partial",
        path.file_name()
            .ok_or("output has no filename")?
            .to_string_lossy()
    ));
    let mut file = BufWriter::with_capacity(1 << 20, create_file(&temporary)?);
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    file.get_ref().sync_all()?;
    drop(file);
    // Publish a complete file without replacing an existing result.
    fs::hard_link(&temporary, path)?;
    fs::remove_file(temporary)?;
    Ok(())
}

pub fn segments(searcher: &Searcher) -> Vec<Value> {
    searcher
        .segment_readers()
        .iter()
        .map(|segment| {
            json!({
                "id": segment.segment_id().uuid_string(),
                "max_doc": segment.max_doc(),
                "live_docs": segment.num_docs(),
                "deleted_docs": segment.max_doc() - segment.num_docs(),
            })
        })
        .collect()
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkippedLine {
    pub source_line: u64,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestRecord {
    pub version: u32,
    pub source_path: String,
    pub source_sha256: String,
    pub source_bytes: u64,
    pub lines_read: u64,
    pub accepted: u64,
    pub skipped: Vec<SkippedLine>,
    pub limit: Option<usize>,
    pub batch_size: usize,
    pub memory_bytes: usize,
    pub writer_threads: usize,
    pub rings_reversed: usize,
    pub documents_reversed: usize,
    pub surface: String,
    pub segments_at_ingest: Vec<Value>,
}

pub fn read_ingest_record(dir: &Path) -> Result<(IngestRecord, String)> {
    let bytes = fs::read(dir.join(INGEST_RECORD))?;
    let record: IngestRecord = serde_json::from_slice(&bytes)?;
    if record.version != 1
        || record.source_sha256.len() != 64
        || !matches!(record.surface.as_str(), "sphere" | "plane")
    {
        return Err("expected a version 1 source ingest record".into());
    }
    Ok((record, sha256(&bytes)))
}
