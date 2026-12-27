//! Only the named-places builder owns this namespace. Generic indexes may have their own payload.
use std::fs;
use std::path::Path;

use riffle::consumer::{Declaration, ErrorKind, Inspection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::declaration::{v1, v2, Fields, CHILDREN, GROUP};
use super::Result;

pub const RECEIPT: &str = "corpus-ingest.json";
const FAMILY: &str = "riffle.named-places/";
pub const PREFIX: &str = "riffle.named-places/1:";

pub fn tagged(payload: &str) -> bool {
    payload.starts_with(FAMILY)
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn checkpoint(payload: &str) -> Result<Value> {
    let body = payload
        .strip_prefix(PREFIX)
        .ok_or("unknown named-places checkpoint version")?;
    Ok(serde_json::from_str(body)?)
}

/// Return the inner EOF state only after checking its immutable ingest receipt.
/// A seal retains the exact EOF payload rather than reserializing its cursor.
pub fn require_complete(dir: &Path, payload: Option<&str>) -> Result<Option<Value>> {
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
    if state["phase"] == "eof" {
        return Ok(Some(state));
    }
    let inner = checkpoint(eof)?;
    if inner["phase"] != "eof" {
        return Err("sealed payload is not an EOF checkpoint".into());
    }
    Ok(Some(inner))
}

/// Preserve the original spatial block. The combined declaration appends
/// the group components in canonical order, independently of registration.
pub fn declaration_identity(declaration: &Declaration) -> Result<Value> {
    let engine = declaration.identity()?;
    let mut identity = json!({
        "schema_sha256": engine.schema_sha256,
        "settings": engine.settings,
    });
    let spatial = if declaration.group().is_some() {
        let spatial = v1()?.0.identity()?.extensions;
        let rows = engine
            .extensions
            .strip_prefix(spatial.as_slice())
            .ok_or("combined declaration does not preserve spatial ownership")?;
        identity["rows"] = json!({"group":GROUP, "children":CHILDREN, "extensions":rows});
        spatial
    } else {
        engine.extensions
    };
    identity["spatial"] = json!({"field_type":"spatial", "index":"sphere", "extensions":spatial});
    Ok(identity)
}

/// Untagged completes and disposable foreign payloads can be read under
/// either exact declaration, but they supply no resumable checkpoint.
pub fn select(index: &Inspection, eof: Option<&Value>) -> Result<(Declaration, Fields)> {
    let (declaration, fields) =
        index
            .select([v1()?, v2()?])
            .map_err(|error| -> Box<dyn std::error::Error> {
                match error.kind() {
                    ErrorKind::IncompatibleSchema => "unexpected corpus schema".into(),
                    _ => error.into(),
                }
            })?;
    if declaration.identity()? != index.identity()? {
        return Err("incompatible corpus schema serialization".into());
    }
    if let Some(checkpoint) = eof {
        let expected = declaration_identity(&declaration)?;
        let bound = &checkpoint["identity"];
        if ["schema_sha256", "settings", "spatial", "rows"]
            .iter()
            .any(|&key| expected.get(key) != bound.get(key))
        {
            return Err("checkpoint declaration does not match committed index".into());
        }
    }
    Ok((declaration, fields))
}
