//! Stream one converted OSM snapshot into an index, or query a completed build.
#[path = "named_places/declaration.rs"]
mod declaration;
#[path = "named_places/ingest.rs"]
mod ingest;
#[path = "named_places/protocol.rs"]
mod protocol;
#[path = "named_places/search.rs"]
mod search;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use declaration::Fields;
use riffle::consumer::{Child, Declaration, Group, Record};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use support::Result;

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Index the directory produced by crates/named-places/scripts/geofabrik.py.
    Build {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 50_000)]
        batch_size: usize,
        /// Includes the record separator and line feed; no oversized records.
        #[arg(long, default_value_t = 33_554_432)]
        batch_bytes: usize,
        /// Verify and continue a tagged build using the original executable, corpus and bounds.
        #[arg(long)]
        resume: bool,
    },
    /// Parse a Riffle query, optionally restricting and ranking by fuzzy label.
    Search {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "*")]
        query: String,
        /// Legacy typed outer ranking; prefer label:$fuzzy("...") in --query.
        #[arg(long)]
        fuzzy: Option<String>,
        /// Count a parsed query without retrieving hits.
        #[arg(long, conflicts_with = "fuzzy")]
        count: bool,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Maximum posting candidates to verify per fuzzy document scope.
        #[arg(long, default_value_t = 10_000)]
        max_candidates: usize,
        /// Separate retrieval bound for ordinary root hits (does not affect --count).
        #[arg(long, default_value_t = 10_000)]
        max_results: usize,
    },
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Build {
            input,
            dir,
            batch_size,
            batch_bytes,
            resume,
        } => ingest::build(&input, &dir, batch_size, batch_bytes, resume),
        Command::Search {
            dir,
            query,
            fuzzy,
            count,
            limit,
            max_candidates,
            max_results,
        } => search::run(
            &dir,
            &query,
            fuzzy.as_deref(),
            count,
            limit,
            max_candidates,
            max_results,
        ),
    }
}

type Tags = BTreeMap<String, String>;

#[derive(Serialize)]
struct Label<'a> {
    key: &'a str,
    language: Option<&'a str>,
    value: &'a str,
}

// Only v2 builds and replays source records. Resolve these handles once
// per stream; stored-hit rendering continues to use the source tags.
struct Names<'a> {
    group: &'a Group,
    key: Child,
    language: Child,
    value: Child,
}

impl<'a> Names<'a> {
    fn new(declaration: &'a Declaration) -> Result<Self> {
        let group = declaration.group().ok_or("missing names declaration")?;
        let [key, language, value] = declaration::CHILDREN;
        Ok(Self {
            group,
            key: group.child(key)?,
            language: group.child(language)?,
            value: group.child(value)?,
        })
    }

    fn attach(&self, record: &mut Record<'_>, tags: &Tags) -> Result<bool> {
        let mut rows = Vec::new();
        for label in labels(tags) {
            record.label(label.value)?;
            let mut row = self.group.row();
            row.text(&self.key, label.key)?;
            if let Some(language) = label.language {
                row.text(&self.language, language)?;
            }
            row.text(&self.value, label.value)?;
            rows.push(row);
        }
        if rows.is_empty() {
            return Ok(false);
        }
        record.rows(rows)?;
        Ok(true)
    }
}

// A syntactic hint, not a language registry. In particular, do not index
// name:etymology:wikidata, name:signed, etc. as names.
fn localized(suffix: &str) -> bool {
    let mut parts = suffix.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn labels(tags: &Tags) -> impl Iterator<Item = Label<'_>> {
    tags.iter().filter_map(|(key, value)| {
        let language = key
            .strip_prefix("name:")
            .filter(|s| *s != "alt" && localized(s));
        let variant = matches!(
            key.as_str(),
            "name" | "official_name" | "short_name" | "loc_name" | "alt_name" | "name:alt"
        );
        (!value.trim().is_empty() && (variant || language.is_some())).then_some(Label {
            key,
            language,
            value,
        })
    })
}

#[derive(Deserialize)]
struct Feature<'a> {
    r#type: String,
    id: String,
    properties: Tags,
    source: Source,
    #[serde(borrow)]
    geometry: &'a RawValue,
}

#[derive(Deserialize)]
struct Source {
    entity: String,
    ordinal: u64,
    export_ordinal: u64,
    decision: String,
}

#[derive(Deserialize)]
struct Geometry<'a> {
    r#type: &'a str,
}

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    entity: (u8, u64),
    ordinal: u64,
    line: u64,
    labeled: u64,
    promotion_failures: BTreeMap<String, u64>,
}

impl Cursor {
    fn record<'a>(
        &mut self,
        f: Feature<'_>,
        declaration: &'a Declaration,
        fields: &Fields,
        names: &Names<'_>,
        dataset: &str,
    ) -> Result<Record<'a>> {
        let source = f.source;
        let tags = f.properties;
        let geometry: Geometry = serde_json::from_str(f.geometry.get())?;
        let (prefix, digits) = source.entity.split_at_checked(1).ok_or("empty source ID")?;
        let id: u64 = digits.parse()?;
        let (rank, kind, shape, representation) = match (prefix, geometry.r#type) {
            ("n", "Point") => (0, "node", "point", format!("n{id}")),
            ("w", "LineString") => (1, "way", "line", format!("w{id}")),
            ("w", "MultiPolygon") => (1, "way", "polygon", format!("a{}", 2 * u128::from(id))),
            ("r", "MultiPolygon") => (
                2,
                "relation",
                "polygon",
                format!("a{}", 2 * u128::from(id) + 1),
            ),
            _ => return Err("invalid source/geometry combination".into()),
        };
        if f.r#type != "Feature"
            || id == 0
            || digits != id.to_string()
            || f.id != representation
            || tags.is_empty()
            || source.export_ordinal == 0
            || source.decision.is_empty()
        {
            return Err(format!("invalid feature for {}", source.entity).into());
        }
        // Sorted extract order proves uniqueness without a statewide HashSet.
        if (rank, id) <= self.entity || source.ordinal <= self.ordinal {
            return Err(format!("duplicate or out-of-order source {}", source.entity).into());
        }
        self.entity = (rank, id);
        self.ordinal = source.ordinal;
        self.line += 1;

        let mut record = declaration.record(&format!("osm:{}", source.entity))?;
        record.text(&fields.dataset, dataset)?;
        record.text(&fields.representation, &f.id)?;
        record.text(&fields.source_type, kind)?;
        record.text(&fields.shape, shape)?;
        record.text(&fields.decision, &source.decision)?;
        record.unsigned(&fields.ordinal, self.ordinal)?;
        record.unsigned(&fields.export_ordinal, source.export_ordinal)?;
        record.unsigned(&fields.source_line, self.line)?;
        record.bytes(&fields.stored_geometry, f.geometry.get().as_bytes())?;
        record.geojson(&fields.geometry, f.geometry.get().as_bytes())?;

        if let Some(name) = tags.get("name") {
            record.text(&fields.name, name)?;
        }
        self.labeled += u64::from(names.attach(&mut record, &tags)?);
        if let Some(raw) = tags.get("ref") {
            for part in raw
                .split(';')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect::<BTreeSet<_>>()
            {
                record.text(&fields.route_ref, part)?;
            }
        }
        for (key, field) in [
            ("population", &fields.population),
            ("admin_level", &fields.admin_level),
        ] {
            if let Some(raw) = tags.get(key) {
                match raw.parse::<u64>() {
                    Ok(n) if raw.bytes().all(|b| b.is_ascii_digit()) => {
                        record.unsigned(field, n)?
                    }
                    _ => *self.promotion_failures.entry(key.to_string()).or_default() += 1,
                }
            }
        }
        record.string_map(&fields.tags, tags)?;
        Ok(record)
    }
}

#[cfg(test)]
#[path = "named_places/recovery_tests.rs"]
mod recovery_tests;
