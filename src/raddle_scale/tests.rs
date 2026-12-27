//! Small disposable controls exercise the runner, never the evidence CLI's input gate.
//! OSM witnesses © OpenStreetMap contributors (ODbL), via Geofabrik; see docs/named-places.md.

use tantivy::collector::DocSetCollector;
use tantivy::query::AllQuery;
use tantivy::schema::{OwnedValue, Value as _};
use tantivy::TantivyDocument;

use super::*;

const STREAM: &str = "features.geojsonseq";

fn fixture(dir: &Path) -> Result<Vec<u8>> {
    let mut stream = Vec::new();
    for (i, line) in include_str!("../../tests/fixtures/riverside.jsonl")
        .lines()
        .enumerate()
    {
        let mut feature: Value = serde_json::from_str(line)?;
        // One same-row control and one split-only control.
        if i == 0 {
            feature["properties"]["amenity"] = json!("school");
        }
        if i == 1 {
            feature["properties"]["amenity"] = json!("library");
            feature["properties"]["operator:type"] = json!("school");
        }
        stream.push(0x1e);
        serde_json::to_writer(&mut stream, &feature)?;
        stream.push(b'\n');
    }
    let manifest = serde_json::to_vec(&json!({"dataset":"fixture","counts":{"admitted":5},
        "files":{STREAM:support::sha256(&stream)}}))?;
    fs::write(dir.join(STREAM), stream)?;
    fs::write(dir.join("manifest.json"), &manifest)?;
    Ok(manifest)
}

#[test]
fn rejects_wrong_snapshot_framing_limits_and_digests() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let input = temp.path();
    let manifest = fixture(input)?;
    let dir = input.join("output");
    let args = Args {
        phase: Phase::Build,
        input: input.to_owned(),
        dir: dir.clone(),
    };
    assert!(run(args).unwrap_err().to_string().contains("historical"));
    assert!(!dir.exists());
    let scan = |bytes| source::scan(input, &manifest, 2, bytes);
    assert!(scan(128).unwrap_err().to_string().contains("exceeds"));
    let mut stream = fs::read(input.join(STREAM))?;
    stream[0] = b' ';
    fs::write(input.join(STREAM), &stream)?;
    assert!(scan(32768).unwrap_err().to_string().contains("unframed"));
    stream[0] = 0x1e;
    let index = stream.windows(6).position(|w| w == b"school").unwrap();
    stream[index] = b'S';
    fs::write(input.join(STREAM), stream)?;
    assert!(scan(32768).unwrap_err().to_string().contains("manifest"));
    Ok(())
}

#[test]
fn batch_receipt_is_bound_to_the_generation_and_source_answers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let input = temp.path().join("conversion");
    fs::create_dir(&input)?;
    let manifest = fixture(&input)?;
    let root = temp.path().join("run");
    let dir = root.join("index");
    let source = source::scan(&input, &manifest, 3, 21500)?;
    assert!(source.batches.len() > 2);
    assert_eq!(source.same, Ids::from(["osm:n30049581".to_owned()]));
    assert_eq!(source.separate.len(), 2);
    assert_eq!(
        source.batches.iter().map(|b| b.rows).sum::<u64>(),
        source.rows
    );
    assert_eq!(
        source.batches.last().unwrap().through_byte,
        fs::metadata(input.join(STREAM))?.len()
    );
    build(&input, &root, source, 0)?;
    let mut receipt: Receipt = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    assert_eq!(receipt.source, source::scan(&input, &manifest, 3, 21500)?);
    assert_eq!(receipt.segments.len(), receipt.source.batches.len());
    receipt.source.batches[0].through_byte += 1;
    assert!(open(&dir, &receipt, true, false).is_err());
    receipt.source.batches[0].through_byte -= 1;
    {
        let index = open(&dir, &receipt, true, false)?;
        let (schema, fields) = profile()?;
        let field = schema.get_field_entry(fields.tags);
        assert_eq!(field.name(), "properties");
        assert!(field.is_stored() && !field.is_indexed());
        let searcher = index.reader()?.searcher();
        let mut maps = BTreeMap::new();
        for address in searcher.search(&AllQuery, &DocSetCollector)? {
            let doc: TantivyDocument = searcher.doc(address)?;
            let id = doc
                .get_first(fields.names.identity)
                .unwrap()
                .as_str()
                .unwrap();
            let properties = OwnedValue::from(doc.get_first(fields.tags).unwrap());
            maps.insert(id.to_owned(), serde_json::to_value(properties)?);
        }
        for line in fs::read_to_string(input.join(STREAM))?.lines() {
            let feature: Value = serde_json::from_str(&line[1..])?;
            let id = format!("osm:{}", feature["source"]["entity"].as_str().unwrap());
            assert_eq!(maps[&id], feature["properties"]);
        }
    }
    assert!(observe::merge(&root, &receipt).is_err()); // no pre-merge evidence
    observe::measure(&root, &receipt, false)?;
    observe::merge(&root, &receipt)?;
    assert!(open(&dir, &receipt, false, false).is_err());
    observe::measure(&root, &receipt, true)?;
    observe::replay(&root, &receipt)?;
    let after = root.join("after.json");
    let mut evidence: Value = serde_json::from_slice(&fs::read(&after)?)?;
    evidence["warm_queries"]["same"]["ids"] = json!([]);
    fs::write(after, serde_json::to_vec(&evidence)?)?;
    assert!(observe::replay(&root, &receipt).is_err());
    Ok(())
}

#[test]
fn replay_requires_the_exact_saved_query_set() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let input = temp.path();
    let manifest = fixture(input)?;
    let root = input.join("run");
    build(input, &root, source::scan(input, &manifest, 3, 21500)?, 0)?;
    let receipt: Receipt = serde_json::from_slice(&fs::read(root.join("receipt.json"))?)?;
    observe::measure(&root, &receipt, false)?;
    observe::merge(&root, &receipt)?;
    observe::measure(&root, &receipt, true)?;
    observe::replay(&root, &receipt)?;

    // The last sidecar has no successor hash to catch an extra or renamed query.
    let after = root.join("after.json");
    let mut evidence: Value = serde_json::from_slice(&fs::read(&after)?)?;
    evidence["warm_queries"]["extra"] = evidence["warm_queries"]["same"].clone();
    for rename in [false, true] {
        if rename {
            evidence["warm_queries"]
                .as_object_mut()
                .unwrap()
                .remove("same");
        }
        fs::write(&after, serde_json::to_vec(&evidence)?)?;
        let err = observe::replay(&root, &receipt).unwrap_err();
        assert_eq!(err.to_string(), "receipt replay query set mismatch");
    }
    Ok(())
}

// The sealed replay reads existing segments, so also check what the builder
// would write. These fingerprints come from the 6971590 pre-split harness.
#[test]
fn historical_declaration_and_projection() -> Result<()> {
    use tantivy::schema::Document;
    let (schema, fields) = profile()?;
    let group = Group::from_schema(&schema)?;
    let input = tempfile::tempdir()?;
    fixture(input.path())?;
    let mut file = source::reader(input.path())?;
    let mut buffer = Vec::new();
    let mut cursor = Cursor::default();
    let mut hash = Sha256::new();
    while source::next(&mut file, &mut buffer)? {
        let feature = source::parse(&buffer)?;
        let rows = tags(&group, &feature.properties)?;
        let mut doc = cursor.document(feature, fields, "fixture")?;
        group.attach(&mut doc, rows)?;
        hash.update(doc.to_json(&schema));
        hash.update(b"\n");
    }
    assert_eq!(cursor.line, 5);
    assert_eq!(
        support::sha256(&serde_json::to_vec(&schema)?),
        "7b9617ad075515b0f37692092faca24d6990b8d6bd9b66394f10a6f8918a47e6"
    );
    // SHA-256 of the sealed receipt's canonical declaration, also used
    // together with the historical source by the generation payload.
    assert_eq!(
        support::sha256(&serde_json::to_vec(&declaration(&schema)?)?),
        "86fcc4c28b19033db029c00f451f2df4f74ca85ea7628e250aaac35021f5c4c2"
    );
    assert_eq!(
        format!("{:x}", hash.finalize()),
        "0c78c42cb65f522d5868be2fa3a1289263f81bb39d150b02f3b2b05e413d5254"
    );
    Ok(())
}
