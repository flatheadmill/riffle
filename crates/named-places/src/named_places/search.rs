//! Receipt policy, command dispatch and JSON rendering.
use std::io::Write;
use std::path::Path;

use riffle::consumer::{self, ErrorKind, Hit, Limits};
use serde_json::{json, Value};

use super::declaration::Fields;
use super::{labels, protocol, Result};

pub(super) fn render(hit: &Hit, fields: &Fields) -> Result<Value> {
    let geometry = hit
        .bytes(&fields.stored_geometry)?
        .ok_or("missing geometry")?;
    let tags = hit.string_map(&fields.tags)?.ok_or("missing tags")?;
    let labels: Vec<_> = labels(&tags).collect();
    Ok(json!({
        "source_id": hit.identity, "dataset": hit.text(&fields.dataset)?,
        "representation_id": hit.text(&fields.representation)?, "source_type": hit.text(&fields.source_type)?,
        "shape": hit.text(&fields.shape)?, "decision": hit.text(&fields.decision)?,
        "source_ordinal": hit.unsigned(&fields.ordinal)?, "export_ordinal": hit.unsigned(&fields.export_ordinal)?,
        "source_line": hit.unsigned(&fields.source_line)?, "tags": tags,
        "geometry": serde_json::from_slice::<Value>(geometry)?,
        "name": hit.text(&fields.name)?, "labels": labels, "route_ref": hit.texts(&fields.route_ref)?,
        "population": hit.unsigned(&fields.population)?, "admin_level": hit.unsigned(&fields.admin_level)?,
        "match": hit.matched.as_ref().map(|m| json!({"label":m.label, "edits":m.edits, "folded":m.folded,
            "extra_tokens":m.extra_tokens})),
    }))
}

fn diagnostic(error: consumer::Error) -> Box<dyn std::error::Error> {
    match error.kind() {
        ErrorKind::IncompatibleSchema => "unexpected corpus schema".into(),
        ErrorKind::MissingIdentity => "missing source ID".into(),
        ErrorKind::ConflictingRanking => "cannot combine --fuzzy with a root $fuzzy".into(),
        _ => error.into(),
    }
}

pub(super) fn run(
    dir: &Path,
    query: &str,
    input: Option<&str>,
    count: bool,
    limit: usize,
    max_candidates: usize,
    max_results: usize,
) -> Result<()> {
    if limit == 0 || max_candidates == 0 || max_results == 0 {
        return Err("limit, max_candidates and max_results must be positive".into());
    }
    if !dir.join(protocol::RECEIPT).is_file() {
        return Err("missing completed corpus ingest".into());
    }
    let index = consumer::inspect(dir)?;
    let eof = protocol::require_complete(dir, index.payload())?;
    let (declaration, fields) = protocol::select(&index, eof.as_ref())?;
    let snapshot = index.snapshot(&declaration).map_err(diagnostic)?;
    if count {
        println!("{}", snapshot.count(query, max_candidates)?);
        return Ok(());
    }
    let limits = Limits {
        limit,
        max_candidates,
        max_results,
    };
    let hits = snapshot.search(query, input, limits).map_err(diagnostic)?;
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "{}",
        json!({"candidates": hits.candidates(), "returned": hits.len()})
    )?;
    for hit in hits {
        writeln!(out, "{}", render(&hit?, &fields)?)?;
    }
    Ok(())
}
