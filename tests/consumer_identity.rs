//! Compare consumer admission with independently registered owners and
//! damaged on-disk metadata. No application knowledge enters the opener.
use std::fs;
use std::path::Path;

use raddle::RaddlePlugin;
use riffle::consumer::{inspect, Declaration, ErrorKind, Maintenance};
use serde_json::{json, Value};
use tantivy::Index;
use tempfile::TempDir;

mod common;

const MEMORY: usize = 15_000_000;

fn declare(children: &[&str]) -> Declaration {
    let mut b = Declaration::builder();
    b.labels("id", "label", "terms", "folded").unwrap();
    b.sphere("geometry").unwrap();
    if !children.is_empty() {
        b.repeated_strings("names", children).unwrap();
    }
    b.build().unwrap()
}

fn empty(d: &Declaration) -> TempDir {
    let dir = TempDir::new().unwrap();
    d.create_writer(dir.path(), MEMORY)
        .unwrap()
        .finish()
        .unwrap();
    dir
}

fn meta(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path.join("meta.json")).unwrap()).unwrap()
}

fn commit_two(d: &Declaration, path: &Path) {
    let mut w = d.open_writer(path, MEMORY).unwrap();
    let g = d.group().unwrap();
    for id in ["a", "b"] {
        let mut r = d.record(id).unwrap();
        let mut row = g.row();
        row.text(&g.child("value").unwrap(), id).unwrap();
        r.rows(vec![row]).unwrap();
        w.add(r).unwrap();
        w.prepare(id).unwrap().publish().unwrap();
    }
    assert_eq!(
        w.snapshot()
            .unwrap()
            .count("names:$exists(value:b)", 1)
            .unwrap(),
        1
    );
    w.finish().unwrap();
}

#[test]
fn both_registration_orders_admit_the_same_declaration() {
    let d = declare(&["value"]);
    let canonical = d.identity().unwrap();
    let template = empty(&d);
    let schema = Index::open_in_dir(template.path()).unwrap().schema();
    let original = meta(template.path());
    assert_eq!(
        original["persisted_custom_extensions"],
        json!(canonical.extensions)
    );
    let mut reversed = canonical.extensions.clone();
    reversed.rotate_right(RaddlePlugin::EXTENSIONS.len());
    assert_ne!(reversed, canonical.extensions);
    for first in [false, true] {
        let dir = TempDir::new().unwrap();
        let path = dir.path();
        riffle::create_index_with_plugins(path, schema.clone(), common::combined(first)).unwrap();
        let order = if first {
            &reversed
        } else {
            &canonical.extensions
        };
        assert_eq!(meta(path)["persisted_custom_extensions"], json!(order));
        assert!(riffle::open_opaque_index(path).is_err());
        assert_eq!(inspect(path).unwrap().identity().unwrap(), canonical);
        commit_two(&d, path);
        let mut m = Maintenance::open(path, 1).unwrap();
        let inputs = m.generation().unwrap().segments;
        assert!(m
            .submit(&[&inputs])
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .is_some());
        m.collect_garbage().unwrap();
        m.finish().unwrap();
        for input in inputs {
            for ext in &canonical.extensions {
                assert!(!path.join(format!("{}.{ext}", input.id)).exists());
            }
        }
        assert_eq!(meta(path)["persisted_custom_extensions"], json!(order));
        let i = inspect(path).unwrap();
        assert_eq!(i.identity().unwrap(), canonical);
        let (selected, tag) = i
            .select([(declare(&[]), 1), (declare(&["value"]), 2)])
            .unwrap();
        assert_eq!(tag, 2);
        let s = i.snapshot(&selected).unwrap();
        assert_eq!(s.count("names:$exists(value:b)", 1).unwrap(), 1);
    }
}

#[test]
fn selection_requires_exactly_one_matching_schema_and_settings() {
    for (names, wrong) in [(&[][..], &["value"][..]), (&["value"], &[])] {
        let d = declare(names);
        let dir = empty(&d);
        let path = dir.path();
        let i = inspect(path).unwrap();
        assert_eq!(i.identity().unwrap(), d.identity().unwrap());
        let miss = i
            .select([(declare(wrong), ()), (declare(&["other"]), ())])
            .err()
            .unwrap();
        assert_eq!(miss.kind(), ErrorKind::IncompatibleSchema);
        let ambiguous = i
            .select([(declare(names), ()), (declare(names), ())])
            .err()
            .unwrap();
        assert_eq!(ambiguous.kind(), ErrorKind::Declaration);
        let other = declare(wrong);
        assert_eq!(
            i.snapshot(&other).err().unwrap().kind(),
            ErrorKind::IncompatibleSchema
        );
        assert_eq!(
            other.open_writer(path, MEMORY).err().unwrap().kind(),
            ErrorKind::IncompatibleSchema
        );
        let view = inspect(path).unwrap().snapshot(&d).unwrap();
        if names.is_empty() {
            assert!(d.record("a").unwrap().rows(vec![]).is_err());
            assert!(view.count("names:$exists(value:b)", 1).is_err());
        }
        let mut changed = meta(path);
        changed["index_settings"]["docstore_blocksize"] = json!(32768);
        fs::write(path.join("meta.json"), changed.to_string()).unwrap();
        let i = inspect(path).unwrap();
        assert_eq!(i.identity().unwrap().settings["docstore_blocksize"], 32768);
        assert!(i.select([(declare(names), ())]).is_err());
        assert!(i.snapshot(&d).is_err());
    }
}

#[test]
fn group_and_extension_claims_must_agree_before_any_handle_escapes() {
    let d = declare(&["value"]);
    let dir = empty(&d);
    let path = dir.path();
    let good = meta(path);
    let spatial = declare(&[]).identity().unwrap().extensions;
    let all = d.identity().unwrap().extensions;
    let refuse = |schema: &Value, extensions: &[String]| {
        let mut changed = good.clone();
        changed["schema"] = schema.clone();
        changed["persisted_custom_extensions"] = json!(extensions);
        fs::write(path.join("meta.json"), changed.to_string()).unwrap();
        for error in [
            inspect(path).err().unwrap(),
            Maintenance::open(path, 1).err().unwrap(),
            d.open_writer(path, MEMORY).err().unwrap(),
        ] {
            assert_eq!(error.kind(), ErrorKind::IncompatibleSchema, "{error}");
        }
        assert_eq!(meta(path), changed);
    };
    let mut plain = good["schema"].as_array().unwrap().clone();
    let mut group = plain.pop().unwrap();
    let plain = Value::Array(plain);
    for (schema, expected) in [(&good["schema"], &all), (&plain, &spatial)] {
        refuse(schema, &[]);
        refuse(schema, &expected[1..]);
        for extra in ["unknown", "cells"] {
            let mut changed = expected.clone();
            changed.push(extra.to_owned());
            refuse(schema, &changed);
        }
    }
    refuse(&plain, &all);
    refuse(&good["schema"], &spatial);
    let mut bad = good["schema"].clone();
    group["name"] = json!("second");
    bad.as_array_mut().unwrap().push(group);
    refuse(&bad, &all);
    let mut bad = good["schema"].clone();
    bad.as_array_mut().unwrap().last_mut().unwrap()["options"]["params"]["version"] = json!(9);
    refuse(&bad, &all);
    // A malformed group is not absence, even with just the spatial claims.
    refuse(&bad, &spatial);
}

#[test]
fn component_damage_is_checked_at_the_reader_checksum_and_merge_boundaries() {
    let d = declare(&["value"]);
    let dir = empty(&d);
    let path = dir.path();
    commit_two(&d, path);
    let original = meta(path);
    let segments = inspect(path).unwrap().snapshot(&d).unwrap().segments();
    let component = |i: usize| path.join(format!("{}.rcol", segments[i].id));
    let file = component(0);
    let bytes = fs::read(&file).unwrap();
    let mut damaged = bytes.clone();
    damaged[0] ^= 1;
    let other = fs::read(component(1)).unwrap();
    for (replacement, checksum) in [
        (None, None),
        (Some(&bytes[..3]), None),
        (Some(&damaged), Some(false)),
        // A valid footer from another segment is not a valid bundle.
        (Some(&other), Some(true)),
    ] {
        match &replacement {
            Some(content) => fs::write(&file, content).unwrap(),
            None => fs::remove_file(&file).unwrap(),
        }
        let i = inspect(path).unwrap();
        assert_eq!(i.snapshot(&d).err().unwrap().kind(), ErrorKind::Storage);
        let mut m = Maintenance::open(path, 1).unwrap();
        match checksum {
            None => assert!(m.damaged_files().is_err()),
            Some(false) => {
                assert!(m
                    .damaged_files()
                    .unwrap()
                    .contains(Path::new(file.file_name().unwrap())));
            }
            Some(true) => assert!(m.damaged_files().unwrap().is_empty()),
        }
        let sources = m.generation().unwrap().segments;
        let failure = m.submit(&[&sources]).unwrap().next().unwrap().unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::Storage);
        assert!(m.prepare("late").is_err());
        m.finish().unwrap();
        assert_eq!(meta(path), original);
    }
    fs::write(file, bytes).unwrap();
    assert_eq!(inspect(path).unwrap().snapshot(&d).unwrap().num_docs(), 2);
}
