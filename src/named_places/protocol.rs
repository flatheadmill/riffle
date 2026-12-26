//! Only the named-places builder owns this namespace. Generic indexes may have their own payload.
use std::fs;
use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RECEIPT: &str = "corpus-ingest.json";
const FAMILY: &str = "riffle.named-places/";
pub const PREFIX: &str = "riffle.named-places/1:";

pub fn tagged(payload: &str) -> bool {
    payload.starts_with(FAMILY)
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn checkpoint(payload: &str) -> Result<Value, Box<dyn std::error::Error>> {
    let body = payload
        .strip_prefix(PREFIX)
        .ok_or("unknown named-places checkpoint version")?;
    Ok(serde_json::from_str(body)?)
}

/// Return the tagged state only after checking its immutable ingest receipt.
/// A seal retains the exact EOF payload rather than reserializing its cursor.
pub fn require_complete(
    dir: &Path,
    payload: Option<&str>,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    let Some(payload) = payload.filter(|p| tagged(p)) else {
        return Ok(None);
    };
    let state = checkpoint(payload)?;
    let eof = match state["phase"].as_str() {
        Some("eof") => payload,
        Some("sealed_for_merge") => state["eof_payload"].as_str().ok_or("missing sealed EOF")?,
        _ => return Err("named-places ingest is incomplete".into()),
    };
    let bytes = fs::read(dir.join(RECEIPT))?;
    if state["phase"] == "sealed_for_merge" && state["ingest_sha256"] != digest(&bytes) {
        return Err("sealed ingest receipt changed".into());
    }
    let receipt: Value = serde_json::from_slice(&bytes)?;
    if receipt["eof_payload_sha256"] != digest(eof.as_bytes()) {
        return Err("named-places ingest receipt does not match EOF checkpoint".into());
    }
    Ok(Some(state))
}
