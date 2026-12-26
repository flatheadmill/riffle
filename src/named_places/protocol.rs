//! Only the named-places builder owns this namespace. Generic indexes may have their own payload.
use std::fs;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RECEIPT: &str = "corpus-ingest.json";
const FAMILY: &str = "riffle.named-places/";
pub const PREFIX: &str = "riffle.named-places/1:";

pub fn require_complete(
    dir: &Path,
    payload: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(payload) = payload.filter(|p| p.starts_with(FAMILY)) else {
        return Ok(());
    };
    let body = payload
        .strip_prefix(PREFIX)
        .ok_or("unknown named-places checkpoint version")?;
    let checkpoint: Value = serde_json::from_str(body)?;
    if checkpoint["phase"] != "eof" {
        return Err("named-places ingest is incomplete".into());
    }
    // A crash can leave a valid EOF checkpoint without the frozen segment inventory.
    let receipt: Value = serde_json::from_slice(&fs::read(dir.join(RECEIPT))?)?;
    if receipt["eof_payload_sha256"] != format!("{:x}", Sha256::digest(payload.as_bytes())) {
        return Err("named-places ingest receipt does not match EOF checkpoint".into());
    }
    Ok(())
}
