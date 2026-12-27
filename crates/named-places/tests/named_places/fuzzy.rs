//! Public language, lexical evidence and live thresholds through the CLI.
use riffle::consumer::inspect;

use super::*;

const PARK: &str = r#"label:$fuzzy("Riversdie Park")"#;
const RIVER: &str = r#"shape:line AND tags.waterway:river AND label:$fuzzy("Jmaes River")"#;
const FALSE_ALIAS: &str = r#"shape:line AND label:$fuzzy("Interstate Highway")"#;

fn join(inner: &str) -> String {
    format!("geometry:$within(200ft, $query({inner}))")
}

pub(super) fn remaining_witnesses(dir: &Path, live: usize, joined: usize) {
    let cap = live.max(1).to_string();
    let args = ["--max-candidates", &cap];
    let count = records(run(
        dir,
        "search",
        &["--query", RIVER, "--count", "--max-candidates", &cap],
    ));
    assert_eq!(count[0], live);
    let both = format!("{PARKS} AND {PARK} AND {}", join(RIVER));
    assert_eq!(search(dir, &both, &args).len(), joined);
    if live > 1 {
        failure(
            run(
                dir,
                "search",
                &[
                    "--query",
                    &both,
                    "--max-candidates",
                    &(live - 1).to_string(),
                ],
            ),
            &format!("{live} candidates"),
        );
    }
}

fn replay() -> (TempDir, std::path::PathBuf) {
    let root = TempDir::new().unwrap();
    stage(root.path(), REPLAY);
    let dir = root.path().join("index");
    records(build(&dir, &["--batch-size", "2"]));
    (root, dir)
}

fn refuse(dir: &Path, query: &str, message: &str) {
    refusal(dir, query, &[], message);
}

fn refusal(dir: &Path, query: &str, bounds: &[&str], message: &str) {
    for options in [&[][..], &["--count"][..]] {
        let mut args = vec!["--query", query];
        args.extend_from_slice(bounds);
        args.extend_from_slice(options);
        let output = run(dir, "search", &args);
        assert_eq!(output.status.code(), Some(1), "{query}: {output:?}");
        failure(output, message);
    }
}

#[test]
fn placement_refusals_reach_ranked_and_count_paths() {
    let (_root, dir) = replay();
    for (bad, reason) in [
        (r#"$fuzzy("Park")"#, "UnsupportedQuery"),
        (r#"name:$fuzzy("Park")"#, "UnsupportedQuery"),
        (r#"label:$unknown("Park")"#, "SyntaxError"),
        (r#"label:$fuzzy ("Park")"#, "SyntaxError"),
        ("label:$fuzzy()", "SyntaxError"),
        ("label:$fuzzy(Park)", "SyntaxError"),
        (r#"label:$fuzzy("Park", 2)"#, "SyntaxError"),
        (r#"label:$fuzzy("...")"#, "UnsupportedQuery"),
        (r#"label:$fuzzy("Park""#, "SyntaxError"),
        (r#"label:($fuzzy("Park"))"#, "UnsupportedQuery"),
        (r#"name:(label:$fuzzy("Park"))"#, "UnsupportedQuery"),
        (r#"shape:line OR label:$fuzzy("Park")"#, "UnsupportedQuery"),
        (
            r#"population:[* TO *] OR label:$fuzzy("Park")"#,
            "UnsupportedQuery",
        ),
        (
            r#"shape:polygon AND -label:$fuzzy("Park")"#,
            "UnsupportedQuery",
        ),
        (r#"NOT NOT label:$fuzzy("Park")"#, "UnsupportedQuery"),
        (r#"label:$fuzzy("Park")^1"#, "UnsupportedQuery"),
        (
            r#"(label:$fuzzy("Park") AND shape:polygon)^2"#,
            "UnsupportedQuery",
        ),
        (
            r#"label:$fuzzy("Park") AND label:$fuzzy("Park")"#,
            "UnsupportedQuery",
        ),
        (r#"+label:$fuzzy("Park") shape:polygon"#, "UnsupportedQuery"),
        (r#"label:$fuzzy("Park") -shape:point"#, "UnsupportedQuery"),
        (
            r#"shape:line AND tags.waterway:river label:$fuzzy("Park")"#,
            "UnsupportedQuery",
        ),
        (
            r#"shape:line AND missing:x AND label:$fuzzy("Park")"#,
            "FieldDoesNotExist",
        ),
    ] {
        refuse(&dir, bad, reason);
        refuse(&dir, &format!("{PARKS} AND -{}", join(bad)), reason);
    }
    let optional = format!("shape:polygon OR {PARK}");
    let reason = "optional clauses are unsupported here; use AND or +";
    refuse(&dir, &optional, &format!("root.$fuzzy: {reason}"));
    refuse(
        &dir,
        &format!("{PARKS} AND -{}", join(&optional)),
        &format!("root[2].geometry.$query.$fuzzy: {reason}"),
    );
    refuse(
        &dir,
        "shape:polygon ) AND -label:$fuzzy(bad)",
        "SyntaxError",
    );
    refuse(&dir, &format!("{PARK} shape:polygon"), "UnsupportedQuery");
    assert_eq!(
        search(
            &dir,
            &format!("({PARK}) AND (shape:polygon OR shape:line)"),
            &[]
        )
        .len(),
        2
    );
    assert_eq!(
        search(
            &dir,
            &format!("{PARK} AND -representation_id:a1140129908"),
            &[]
        )
        .len(),
        1
    );
}

#[test]
fn query_token_limits_and_single_alias_verification() {
    let root = TempDir::new().unwrap();
    let dir = root.path().join("index");
    let rows = [
        point(1, json!({"name":"North Market","alt_name":"South Street"})),
        point(2, json!({"name":"North Market","alt_name":"South Street"})),
        point(3, json!({"name":"St Paul","name:fr":"Île Verte"})),
    ];
    stage(root.path(), &rows.join("\n"));
    records(build(&dir, &["--batch-size", "1"]));
    let call = |text: &str| format!(r#"label:$fuzzy("{text}")"#);
    for input in ["a".repeat(255), "a ".repeat(32)] {
        assert!(search(&dir, &call(&input), &[]).is_empty());
    }
    refuse(
        &dir,
        &call(&"a ".repeat(33)),
        "$fuzzy accepts at most 32 tokens",
    );
    for input in [format!("{} Park", "a".repeat(256)), "é".repeat(128)] {
        refuse(&dir, &call(&input), "$fuzzy token exceeds 255 bytes");
    }
    let mixed = call("North Street");
    assert!(search(&dir, &mixed, &[]).is_empty());
    refusal(
        &dir,
        &mixed,
        &["--max-candidates", "1"],
        "root.label:$fuzzy: query has 2 candidates",
    );
    for (input, hits) in [("St Pual", 1), ("Stt Pual", 1), ("Sp Paul", 0)] {
        assert_eq!(search(&dir, &call(input), &[]).len(), hits);
    }
    let alias = search(&dir, &call("Ile Verte"), &[]);
    assert_eq!(alias[0]["match"]["folded"], true);
    assert_eq!(alias[0]["match"]["label"], "Île Verte");
}

#[test]
fn candidate_refusals_identify_the_overflowing_scope() {
    let (_root, dir) = replay();
    let both = format!("{PARKS} AND\n{PARK} AND\n{}", join(RIVER));
    let outer = JAMES.replace(r#"name:"Riverside Park""#, PARK);
    assert_eq!(search(&dir, &outer, &["--max-candidates", "1"]).len(), 1);
    for (query, path) in [
        (PARK.to_owned(), "root"),
        (both.clone(), "root[3].geometry.$query"),
        (
            format!("{PARKS} AND -{}", join(RIVER)),
            "root[2].geometry.$query",
        ),
        (
            format!("name:impossible AND {}", join(RIVER)),
            "root[1].geometry.$query",
        ),
        (format!("* OR {}", join(RIVER)), "root[1].geometry.$query"),
    ] {
        refusal(&dir, &query, &["--max-candidates","1"], &format!("{path}.label:$fuzzy: query has 2 candidates; refine it or raise the explicit 1-candidate bound"));
    }
    let args = ["--max-candidates", "2"];
    let rows = search(&dir, &both, &args);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source_id"], "osm:w570064954");
    assert_eq!(
        search(&dir, &format!("{PARKS} AND -{}", join(RIVER)), &args).len(),
        1
    );
}

#[test]
fn live_thresholds_and_stable_order_across_reload_and_merge() {
    let (_root, dir) = replay();
    let (schema, _) = declaration::declare().unwrap();
    let snapshot = || inspect(&dir).unwrap().snapshot(&schema).unwrap();
    let before = snapshot();
    assert_eq!(before.segments().len(), 3);
    assert!(before.count(RIVER, 1).is_err());
    let both = format!("{PARKS} AND {PARK} AND {}", join(RIVER));
    let parks = search(&dir, PARK, &[]);
    assert_eq!(parks, search(&dir, PARKS, FUZZY));
    assert_eq!(parks[0]["source_id"], "osm:w478351634");
    assert_eq!(search(&dir, PARK, &["--limit", "1"]), parks[..1]);
    let park = search(&dir, &both, &["--limit", "1"]);
    delete(&dir, "osm:w324923313");
    let current = snapshot();
    assert_eq!(current.count(RIVER, 1).unwrap(), 1);
    assert!(before.count(RIVER, 1).is_err());
    assert_eq!(current.count(&both, 1).unwrap(), 1);
    compact(&dir);
    assert_eq!(parks, search(&dir, PARK, &[]));
    assert_eq!(park, search(&dir, &both, &["--max-candidates", "1"]));
    delete(&dir, "osm:w219666055");
    assert!(search(&dir, &both, &[]).is_empty());
}

#[test]
#[ignore = "requires RIFFLE_SD_INDEX pointing at the retained South Dakota index"]
fn statewide_fuzzy_oracles() {
    let dir = std::path::PathBuf::from(std::env::var_os("RIFFLE_SD_INDEX").unwrap());
    let count = |text: &str, cap: &str| {
        let out = run(
            &dir,
            "search",
            &["--query", text, "--count", "--max-candidates", cap],
        );
        records(out)[0].as_u64().unwrap()
    };
    let refuse = |text: &str, cap: &str, expected: &str| {
        failure(
            run(
                &dir,
                "search",
                &["--query", text, "--count", "--max-candidates", cap],
            ),
            expected,
        );
    };
    let double = format!("{PARKS} AND\n{PARK} AND\n{}", join(RIVER));
    let outer = JAMES.replace(r#"name:"Riverside Park""#, PARK);
    let exact = search(&dir, &outer, &["--max-candidates", "1"]);
    let double_result = search(&dir, &double, &["--max-candidates", "45", "--limit", "1"]);
    assert_eq!(exact, double_result);
    assert_eq!(exact[0]["source_id"], "osm:w570064954");
    assert_eq!(exact[0]["representation_id"], "a1140129908");
    refuse(&double, "44", "45 candidates");
    assert_eq!(count(&format!("{PARKS} AND {PARK}"), "4"), 4);
    refuse(&format!("{PARKS} AND {PARK}"), "3", "4 candidates");
    let negative = outer.replace("AND geometry:", "AND -geometry:");
    assert_eq!(count(&negative, "3"), 3);
    refuse(&negative, "2", "3 candidates");
    assert_eq!(count(RIVER, "45"), 45);
    refuse(RIVER, "44", "45 candidates");
    let reverse = format!("{RIVER} AND {}", join("representation_id:a1140129908"));
    assert_eq!(count(&reverse, "2"), 2);
    assert_eq!(count(&reverse.replace("200ft", "90ft"), "1"), 1);
    assert_eq!(count(FALSE_ALIAS, "33"), 0);
    refuse(FALSE_ALIAS, "32", "33 candidates");
    assert_eq!(count(PARKS, "1"), 660);
    for (sign, verified, unverified) in [("", 0, 6), ("-", 660, 654)] {
        let text = format!("{PARKS} AND {sign}geometry:$within(1km, $query({FALSE_ALIAS}))");
        assert_eq!(count(&text, "33"), verified);
        refuse(&text, "32", "33 candidates");
        let raw = text.replace(
            FALSE_ALIAS,
            "shape:line AND name_text:interstate AND name_text:highway",
        );
        assert_eq!(count(&raw, "1"), unverified);
    }
    assert_eq!(count(r#"tags.place:town AND name:"Wazíbló""#, "1"), 0);
    assert_eq!(count(r#"tags.place:town AND label:"Wazíbló""#, "1"), 1);
    let alias = search(&dir, r#"tags.place:town AND label:$fuzzy("Wazíbló")"#, &[]);
    assert_eq!(alias[0]["source_id"], "osm:n30049581");
    assert_eq!(alias[0]["match"]["label"], "Wazíbló");
}
