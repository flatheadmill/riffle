//! Disposable, open-data composition exhibit. No named-places index is opened.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use raddle::{GroupReader, RaddlePlugin};
use riffle::composition::{compose, validate, Layout};
use riffle::{fuzzy, open_index_with_plugins};
use serde_json::json;
use tantivy::indexer::NoMergePolicy;
use tantivy::{Index, IndexSettings, IndexWriter, Result, SegmentPlugin, Term};

mod common;
#[path = "composition/rejections.rs"]
mod rejections;
#[path = "composition/witnesses.rs"]
mod witnesses;

use common::combined;
use witnesses::*;

fn settings() -> IndexSettings {
    IndexSettings {
        docstore_blocksize: 8192,
        ..Default::default()
    }
}

fn writer(index: &Index) -> Result<IndexWriter> {
    let writer = index.writer_with_num_threads(1, 30_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    Ok(writer)
}

fn create(dir: &Path, first: bool) -> Result<Index> {
    fs::create_dir(dir)?;
    let schema = schema()?;
    let mut builder = Index::builder().schema(schema.clone()).settings(settings());
    for plugin in combined(first)(&schema)? {
        builder = builder.register_plugin(plugin);
    }
    let index = builder.create_in_dir(dir)?;
    fuzzy::register_tokenizers(&index);
    Ok(index)
}

fn build(dir: &Path, ids: &[&str], first: bool) -> Result<()> {
    let index = create(dir, first)?;
    let source = records();
    let mut writer = writer(&index)?;
    for &id in ids {
        writer.add_document(document(&index, &source[id])?)?;
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    assert_eq!(index.searchable_segment_ids()?.len(), 1);
    let searcher = index.reader()?.searcher();
    assert_eq!(hits(&searcher, "*", 2)?.len(), ids.len());
    assert!(hits(&searcher, JOIN, 2)?.is_empty());
    Ok(())
}

fn candidates(root: &Path, first: bool) -> Result<[PathBuf; 2]> {
    let parks = root.join("parks");
    let rivers = root.join("rivers");
    build(&parks, PARKS, first)?;
    build(&rivers, RIVERS, !first)?;
    Ok([parks, rivers])
}

type Files = BTreeMap<PathBuf, Vec<u8>>;

fn snapshot(dir: &Path) -> Files {
    let mut files = Files::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "lock") {
            files.insert(
                PathBuf::from(path.file_name().unwrap()),
                fs::read(path).unwrap(),
            );
        }
    }
    files
}

fn components(dir: &Path) -> Files {
    let mut files = snapshot(dir);
    files.remove(Path::new("meta.json")).unwrap();
    files.remove(Path::new(".managed.json")).unwrap();
    files
}

fn lifecycle(dir: &Path, first: bool) -> Result<()> {
    let index = open_index_with_plugins(dir, combined(first))?;
    fuzzy::register_tokenizers(&index);
    let old = index.reader()?.searcher();
    let original = components(dir);
    let mut writer = writer(&index)?;
    writer.garbage_collect_files().wait()?;
    assert_eq!(components(dir), original);
    writer.add_document(document(&index, &records()[APPEND])?)?;
    writer.commit()?;
    assert_eq!(index.searchable_segment_ids()?.len(), 3);
    answers(&old, false)?;
    let field = index.schema().get_field("source_id")?;
    for id in [FAR, CLOSEST] {
        writer.delete_term(Term::from_field_text(field, id));
    }
    writer.commit()?;
    answers(&index.reader()?.searcher(), true)?;
    let retired = components(dir);
    assert_eq!(retired.len(), 3 * (6 + 3 + 5) + 2);
    assert_eq!(
        retired
            .keys()
            .filter(|p| p.extension().unwrap() == "del")
            .count(),
        2
    );
    answers(&old, false)?;
    for (file, bytes) in &original {
        assert_eq!(&fs::read(dir.join(file))?, bytes);
    }
    // Merge runs its own GC before wait() returns.
    drop(old);
    writer.merge(&index.searchable_segment_ids()?).wait()?;
    assert_eq!(index.searchable_segment_ids()?.len(), 1);
    answers(&index.reader()?.searcher(), true)?;
    writer.garbage_collect_files().wait()?;
    writer.wait_merging_threads()?;
    let managed = index.directory().list_managed_files();
    for file in retired.keys() {
        assert!(
            !dir.join(file).exists() && !managed.contains(file),
            "{file:?}"
        );
    }
    drop(index);
    validate(dir, combined(!first))?;
    let reopened = open_index_with_plugins(dir, combined(!first))?;
    fuzzy::register_tokenizers(&reopened);
    answers(&reopened.reader()?.searcher(), true)
}

fn fresh(dir: &Path, first: bool, direct: bool) -> Result<()> {
    let start = Instant::now();
    validate(dir, combined(first))?;
    let validation_ns = start.elapsed().as_nanos();
    let index = open_index_with_plugins(dir, combined(first))?;
    fuzzy::register_tokenizers(&index);
    assert_eq!(index.settings(), &settings());
    let searcher = index.reader()?.searcher();
    let plugin = RaddlePlugin::new(searcher.schema())?;
    let mut bundles = vec![];
    let mut rows = vec![];
    for segment in searcher.segment_readers() {
        let start = Instant::now();
        let group = GroupReader::open(segment)?;
        let open_ns = start.elapsed().as_nanos();
        let id = segment.segment_id().uuid_string();
        let mut bytes = BTreeMap::new();
        for ext in plugin.extensions() {
            bytes.insert(ext, fs::metadata(dir.join(format!("{id}.{ext}")))?.len());
        }
        rows.push(group.num_rows());
        bundles.push(json!({"parents":segment.max_doc(),"rows":group.num_rows(),"bytes":bytes,"open_ns":open_ns}));
    }
    rows.sort();
    assert_eq!(rows, if direct { vec![0, 7] } else { vec![7] });
    println!(
        "composition {}",
        json!({"direct":direct,"raddle_first":first,"validation_ns":validation_ns,"groups":bundles})
    );
    answers(&searcher, false)
}

#[test]
fn cross_candidate() -> Result<()> {
    const CHILD: &str = "RIFFLE_COMPOSITION_CHILD";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = Path::new(&dir);
        return fresh(
            dir,
            std::env::var_os("RIFFLE_RADDLE_FIRST").is_some(),
            dir.ends_with("direct"),
        );
    }
    for first in [true, false] {
        let root = tempfile::tempdir()?;
        let mut sources = candidates(root.path(), first)?;
        if !first {
            sources.reverse();
        }
        let before = sources.each_ref().map(|p| snapshot(p));
        let direct = root.path().join("direct");
        let rewrite = root.path().join("rewrite");
        let mut expected = components(&sources[0]);
        expected.extend(components(&sources[1]));
        assert_eq!(expected.len(), 2 * (6 + 3 + 5));
        for (dir, layout) in [(&direct, Layout::Direct), (&rewrite, Layout::Rewrite)] {
            compose(
                &sources,
                dir,
                &schema()?,
                &settings(),
                combined(first),
                layout,
            )?;
            assert_eq!(sources.each_ref().map(|p| snapshot(p)), before);
        }
        assert_eq!(components(&direct), expected);
        let rewritten = components(&rewrite);
        assert_eq!(rewritten.len(), 6 + 3 + 5);
        assert!(rewritten.keys().all(|p| !expected.contains_key(p)));
        for source in sources {
            fs::rename(&source, source.with_extension("retired"))?;
        }
        for dir in [&direct, &rewrite] {
            let mut child = Command::new(std::env::current_exe()?);
            child
                .args(["--exact", "cross_candidate", "--nocapture"])
                .env(CHILD, dir)
                .env_remove("RIFFLE_RADDLE_FIRST");
            if !first {
                child.env("RIFFLE_RADDLE_FIRST", "1");
            }
            let out = child.output()?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let sample = stdout
                .lines()
                .find(|line| line.starts_with("composition "))
                .expect("child must run the exhibit");
            println!("{sample}");
        }
        lifecycle(&direct, first)?;
    }
    Ok(())
}
