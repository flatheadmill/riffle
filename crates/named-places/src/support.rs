//! Builder provenance and segment inventory for the Named Places checkpoint.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tantivy::Searcher;

pub use super::protocol::digest as sha256;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn file_sha256(path: &Path) -> Result<String> {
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

fn dependency_sources(lock: &str) -> Result<(Vec<Value>, Vec<Value>)> {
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
    let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"));
    let (dependencies, unused_patches) = dependency_sources(lock)?;
    Ok(json!({
        "sha256": file_sha256(&std::env::current_exe()?)?,
        "package_version": env!("CARGO_PKG_VERSION"),
        "cargo_lock_sha256": sha256(lock.as_bytes()),
        "dependencies": dependencies,
        "unused_patches": unused_patches,
    }))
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
