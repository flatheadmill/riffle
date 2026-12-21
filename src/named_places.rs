//! Build and search a reproducible named-place index from GeoJSON.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use riffle::fuzzy::{self, Fields as FuzzyFields, FOLDED_NAME_TOKENIZER, NAME_TOKENIZER};
use riffle::query::SpatialQuery;
use serde_json::{json, Value};
use tantivy::indexer::NoMergePolicy;
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, STORED, STRING,
};
use tantivy::{IndexWriter, TantivyDocument};

#[derive(Parser)]
#[command(about = "Build and search the Riffle named-places example")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build a fresh index from an osmium GeoJSON FeatureCollection.
    Build {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        dataset: String,
        #[arg(long, default_value_t = 100)]
        batch_size: usize,
    },
    /// Run bounded fuzzy name search inside a longitude/latitude rectangle.
    Search {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(
            long,
            num_args = 4,
            allow_hyphen_values = true,
            value_names = ["WEST", "SOUTH", "EAST", "NORTH"]
        )]
        bbox: Vec<f64>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long, default_value_t = 10_000)]
        max_candidates: usize,
    },
}

#[derive(Clone, Copy)]
struct PlaceFields {
    id: Field,
    dataset: Field,
    names: FuzzyFields,
    kind: Field,
    properties: Field,
    stored_geometry: Field,
    geometry: Field,
}

fn main() -> tantivy::Result<()> {
    match Args::parse().command {
        Command::Build {
            input,
            dir,
            dataset,
            batch_size,
        } => build(&input, &dir, &dataset, batch_size),
        Command::Search {
            dir,
            name,
            bbox,
            limit,
            max_candidates,
        } => search(&dir, &name, &bbox, limit, max_candidates),
    }
}

fn schema() -> (Schema, PlaceFields) {
    let indexed = |tokenizer: &str| {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenizer)
                .set_index_option(IndexRecordOption::WithFreqs),
        )
    };
    let mut builder = Schema::builder();
    let id = builder.add_text_field("source_id", STRING | STORED);
    let dataset = builder.add_text_field("dataset", STRING | STORED);
    let canonical = builder.add_text_field("name", indexed(NAME_TOKENIZER));
    let folded = builder.add_text_field("name_folded", indexed(FOLDED_NAME_TOKENIZER));
    let stored = builder.add_text_field("name_stored", STRING | STORED);
    let kind = builder.add_text_field("kind", STRING | STORED);
    let properties = builder.add_bytes_field("properties", STORED);
    let stored_geometry = builder.add_bytes_field("source_geometry", STORED);
    let geometry = builder.add_custom_field(
        "geometry",
        "spatial",
        json!({
            "index": "sphere",
        }),
    );
    (
        builder.build(),
        PlaceFields {
            id,
            dataset,
            names: FuzzyFields {
                canonical,
                folded,
                stored,
            },
            kind,
            properties,
            stored_geometry,
            geometry,
        },
    )
}

fn fields(schema: &Schema) -> tantivy::Result<PlaceFields> {
    Ok(PlaceFields {
        id: schema.get_field("source_id")?,
        dataset: schema.get_field("dataset")?,
        names: FuzzyFields {
            canonical: schema.get_field("name")?,
            folded: schema.get_field("name_folded")?,
            stored: schema.get_field("name_stored")?,
        },
        kind: schema.get_field("kind")?,
        properties: schema.get_field("properties")?,
        stored_geometry: schema.get_field("source_geometry")?,
        geometry: schema.get_field("geometry")?,
    })
}

fn build(input: &Path, dir: &Path, dataset: &str, batch_size: usize) -> tantivy::Result<()> {
    if batch_size == 0 || dataset.is_empty() {
        return Err(tantivy::TantivyError::InvalidArgument(
            "batch_size and dataset must be nonempty".into(),
        ));
    }
    if dir.exists() {
        return Err(tantivy::TantivyError::InvalidArgument(format!(
            "destination already exists: {}",
            dir.display()
        )));
    }
    fs::create_dir_all(dir)?;
    let (schema, fields) = schema();
    let index = riffle::create_opaque_index(dir, schema)?;
    fuzzy::register_tokenizers(&index);
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 64_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));

    let source: Value = serde_json::from_reader(BufReader::new(File::open(input)?))?;
    let features = source
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument(
                "input must be a GeoJSON FeatureCollection".into(),
            )
        })?;
    let mut ids = HashSet::new();
    let mut admitted = 0usize;
    let mut named = 0usize;
    let mut rejected = 0usize;
    let mut pending = 0usize;
    for feature in features {
        let Some(id) = feature.get("id").and_then(Value::as_str) else {
            rejected += 1;
            continue;
        };
        let Some(geometry) = feature.get("geometry").filter(|value| value.is_object()) else {
            rejected += 1;
            continue;
        };
        if !ids.insert(id.to_owned()) {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "duplicate source identity {id}"
            )));
        }
        let properties = feature
            .get("properties")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let name = properties.get("name").and_then(Value::as_str);
        let kind = properties
            .get("place")
            .or_else(|| properties.get("boundary"))
            .or_else(|| properties.get("natural"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| geometry.get("type").and_then(Value::as_str).unwrap_or(""));
        let properties = serde_json::to_vec(&properties)?;
        let geometry = serde_json::to_vec(geometry)?;
        let mut document = TantivyDocument::new();
        document.add_text(fields.id, id);
        document.add_text(fields.dataset, dataset);
        document.add_text(fields.kind, kind);
        document.add_bytes(fields.properties, &properties);
        document.add_bytes(fields.stored_geometry, &geometry);
        document.add_custom(fields.geometry, &geometry);
        if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
            document.add_text(fields.names.canonical, name);
            document.add_text(fields.names.folded, name);
            document.add_text(fields.names.stored, name);
            named += 1;
        }
        writer.add_document(document)?;
        admitted += 1;
        pending += 1;
        if pending == batch_size {
            writer.commit()?;
            pending = 0;
        }
    }
    if pending > 0 {
        writer.commit()?;
    }
    writer.wait_merging_threads()?;
    println!(
        "{}",
        json!({
            "dataset": dataset,
            "source_features": features.len(),
            "admitted": admitted,
            "named": named,
            "rejected": rejected,
            "segments": index.searchable_segment_ids()?.len(),
        })
    );
    Ok(())
}

fn search(
    dir: &Path,
    name: &str,
    bbox: &[f64],
    limit: usize,
    max_candidates: usize,
) -> tantivy::Result<()> {
    if bbox.len() != 4 || !bbox.iter().all(|value| value.is_finite()) {
        return Err(tantivy::TantivyError::InvalidArgument(
            "bbox requires four finite coordinates".into(),
        ));
    }
    let index = riffle::open_opaque_index(dir)?;
    fuzzy::register_tokenizers(&index);
    let fields = fields(&index.schema())?;
    let reader = index.reader()?;
    let searcher = reader.searcher();
    let spatial =
        SpatialQuery::intersects_bounds(fields.geometry, [[bbox[0], bbox[1]], [bbox[2], bbox[3]]]);
    let result = fuzzy::search(
        &index,
        &searcher,
        fields.names,
        name,
        Some(Box::new(spatial)),
        limit,
        max_candidates,
    )?;
    println!(
        "{}",
        json!({"query": name, "candidates": result.candidates})
    );
    for hit in result.hits {
        let doc: TantivyDocument = searcher.doc(hit.address)?;
        let text = |field| {
            use tantivy::schema::Value;
            doc.get_first(field)
                .and_then(|value| value.as_value().as_str())
                .unwrap_or("")
        };
        let bytes = |field| {
            use tantivy::schema::Value;
            doc.get_first(field)
                .and_then(|value| value.as_value().as_bytes())
                .unwrap_or(&[])
        };
        let properties: Value = serde_json::from_slice(bytes(fields.properties))?;
        let geometry: Value = serde_json::from_slice(bytes(fields.stored_geometry))?;
        println!(
            "{}",
            json!({
                "source_id": text(fields.id),
                "dataset": text(fields.dataset),
                "name": hit.name,
                "kind": text(fields.kind),
                "edit_distance": hit.edit_distance,
                "extra_tokens": hit.extra_tokens,
                "folded": hit.folded,
                "properties": properties,
                "geometry": geometry,
            })
        );
    }
    Ok(())
}
