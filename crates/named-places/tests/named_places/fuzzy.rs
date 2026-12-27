use riffle::fuzzy::{self, Fields, MAX_QUERY_TOKENS, MAX_TOKEN_BYTES};
use riffle::query::{QueryParser, QueryPlan};
use riffle::query_grammar::{self, UserInputAst};
use tantivy::collector::{Count, DocSetCollector, TopDocs};
use tantivy::indexer::NoMergePolicy;
use tantivy::query::Query;
use tantivy::{Index, IndexWriter, Searcher};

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

fn replay() -> (TempDir, Index) {
    let root = TempDir::new().unwrap();
    stage(root.path(), REPLAY);
    let dir = root.path().join("index");
    records(build(&dir, &["--batch-size", "2"]));
    let index = riffle::open_opaque_index(dir).unwrap();
    fuzzy::register_tokenizers(&index);
    (root, index)
}

fn parser(index: &Index, cap: usize) -> QueryParser {
    let field = |name| index.schema().get_field(name).unwrap();
    let fields = Fields {
        canonical: field("name_text"),
        folded: field("name_folded"),
        stored: field("label"),
        identity: field("source_id"),
    };
    let mut parser = QueryParser::for_index(index, vec![fields.canonical]);
    parser.register_fuzzy(fields, cap).unwrap();
    parser
}

fn routes(parser: &QueryParser, text: &str) -> Vec<Box<dyn Query>> {
    let ast = query_grammar::parse_query(text).unwrap();
    let (recovered, errors) = query_grammar::parse_query_lenient(text);
    assert!(errors.is_empty(), "{text}: {errors:?}");
    assert_eq!(ast, recovered);
    let (lenient, errors) = parser.parse_query_lenient(text);
    assert!(errors.is_empty(), "{text}: {errors:?}");
    let (lenient_ast, errors) = parser.build_query_from_user_input_ast_lenient(recovered);
    assert!(errors.is_empty(), "{errors:?}");
    vec![
        parser.parse_query(text).unwrap(),
        parser.build_query_from_user_input_ast(ast.clone()).unwrap(),
        parser.parse_plan(text).unwrap().into_query(),
        parser
            .build_plan_from_user_input_ast(ast)
            .unwrap()
            .into_query(),
        lenient,
        lenient_ast,
    ]
}

fn membership(parser: &QueryParser, s: &Searcher, text: &str, expected: usize) {
    for query in routes(parser, text) {
        assert_eq!(s.search(&*query, &Count).unwrap(), expected, "{text}");
        assert_eq!(
            s.search(&*query, &DocSetCollector).unwrap().len(),
            expected,
            "{text}"
        );
    }
}

fn overflow(parser: &QueryParser, s: &Searcher, text: &str, expected: usize) {
    for query in routes(parser, text) {
        for error in [
            s.search(&*query, &Count).unwrap_err(),
            s.search(&*query, &DocSetCollector).unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(
                message.contains(&format!("{expected} candidates")),
                "{text}: {message}"
            );
            if text.contains("$query") {
                assert!(message.contains("$query"), "{message}");
            }
        }
    }
}

fn invalid(parser: &QueryParser, s: &Searcher, text: &str) {
    assert!(parser.parse_query(text).is_err(), "{text}");
    assert!(parser.parse_plan(text).is_err(), "{text}");
    let (q, errors) = parser.parse_query_lenient(text);
    assert!(!errors.is_empty(), "{text}: {q:?}");
    assert_eq!(s.search(&*q, &Count).unwrap(), 0, "{text}");
    let (ast, _) = query_grammar::parse_query_lenient(text);
    assert!(
        parser.build_query_from_user_input_ast(ast.clone()).is_err(),
        "{text}: {ast:?}"
    );
    assert!(parser.build_plan_from_user_input_ast(ast.clone()).is_err());
    let (q, errors) = parser.build_query_from_user_input_ast_lenient(ast);
    assert!(!errors.is_empty(), "{text}");
    assert_eq!(s.search(&*q, &Count).unwrap(), 0, "{text}");
}

#[test]
fn placement_is_checked_before_rewriting_or_recovery() {
    let (_root, index) = replay();
    let s = index.reader().unwrap().searcher();
    let mut p = parser(&index, 2);
    for bad in [
        r#"$fuzzy("Park")"#,
        r#"name:$fuzzy("Park")"#,
        r#"label:$unknown("Park")"#,
        r#"label:$fuzzy ("Park")"#,
        "label:$fuzzy()",
        "label:$fuzzy(Park)",
        r#"label:$fuzzy("Park", 2)"#,
        r#"label:$fuzzy("...")"#,
        r#"label:$fuzzy("Park""#,
        r#"label:($fuzzy("Park"))"#,
        r#"name:(label:$fuzzy("Park"))"#,
        r#"shape:line OR label:$fuzzy("Park")"#,
        r#"population:[* TO *] OR label:$fuzzy("Park")"#,
        r#"shape:polygon AND -label:$fuzzy("Park")"#,
        r#"NOT NOT label:$fuzzy("Park")"#,
        r#"label:$fuzzy("Park")^1"#,
        r#"(label:$fuzzy("Park") AND shape:polygon)^2"#,
        r#"label:$fuzzy("Park") AND label:$fuzzy("Park")"#,
        r#"+label:$fuzzy("Park") shape:polygon"#,
        r#"label:$fuzzy("Park") -shape:point"#,
        r#"shape:line AND tags.waterway:river label:$fuzzy("Park")"#,
        r#"shape:line AND missing:x AND label:$fuzzy("Park")"#,
    ] {
        invalid(&p, &s, bad);
        invalid(&p, &s, &format!("{PARKS} AND -{}", join(bad)));
    }
    invalid(&p, &s, "shape:polygon ) AND -label:$fuzzy(bad)");
    invalid(&p, &s, &format!("{PARK} shape:polygon"));
    p.set_conjunction_by_default();
    membership(&p, &s, &format!("{PARK} shape:polygon"), 2);
    membership(
        &p,
        &s,
        &format!("({PARK}) AND (shape:polygon OR shape:line)"),
        2,
    );
    membership(
        &p,
        &s,
        &format!("{PARK} AND -representation_id:a1140129908"),
        1,
    );
    let mut unregistered = QueryParser::for_index(&index, vec![]);
    let field = |name| index.schema().get_field(name).unwrap();
    let fields = Fields {
        canonical: field("name_text"),
        folded: field("name_folded"),
        stored: field("label"),
        identity: field("source_id"),
    };
    assert!(unregistered.register_fuzzy(fields, 0).is_err());
    assert!(unregistered
        .register_fuzzy(
            Fields {
                folded: fields.canonical,
                ..fields
            },
            1
        )
        .is_err());
    unregistered.set_field_fuzzy(fields.stored, false, 1, true);
    invalid(&unregistered, &s, PARK);
    let ast = UserInputAst::and(vec![query_grammar::parse_query(PARK).unwrap(); 2]);
    assert!(p.build_plan_from_user_input_ast(ast).is_err());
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
    let index = riffle::open_opaque_index(&dir).unwrap();
    fuzzy::register_tokenizers(&index);
    let s = index.reader().unwrap().searcher();
    let p = parser(&index, 2);
    let call = |text: &str| format!(r#"label:$fuzzy("{text}")"#);
    for input in ["a".repeat(MAX_TOKEN_BYTES), "a ".repeat(MAX_QUERY_TOKENS)] {
        p.parse_plan(&call(&input)).unwrap();
    }
    for input in [
        "a ".repeat(MAX_QUERY_TOKENS + 1),
        format!("{} Park", "a".repeat(MAX_TOKEN_BYTES + 1)),
        "é".repeat(128),
    ] {
        invalid(&p, &s, &call(&input));
    }
    let mixed = call("North Street");
    membership(&p, &s, &mixed, 0);
    overflow(&parser(&index, 1), &s, &mixed, 2);
    let QueryPlan::Fuzzy(plan) = p.parse_plan(&mixed).unwrap() else {
        panic!()
    };
    let ranked = plan.search(&s, 1).unwrap();
    assert_eq!(ranked.candidates, 2);
    assert!(ranked.hits.is_empty());
    membership(&p, &s, &call("St Pual"), 1);
    membership(&p, &s, &call("Stt Pual"), 1);
    membership(&p, &s, &call("Sp Paul"), 0);
    let st = p.parse_query(&call("St Paul")).unwrap();
    assert!(s
        .search(&*st, &TopDocs::with_limit(1).order_by_score())
        .unwrap_err()
        .to_string()
        .contains("unscored"));
    let alias = search(&dir, &call("Ile Verte"), &[]);
    assert_eq!(alias[0]["match"]["folded"], true);
    assert_eq!(alias[0]["match"]["label"], "Île Verte");
}

#[test]
fn independent_scope_bounds_and_unscored_membership() {
    let (_root, index) = replay();
    let s = index.reader().unwrap().searcher();
    assert_eq!(s.segment_readers().len(), 3);
    let one = parser(&index, 1);
    let two = parser(&index, 2);
    let both = format!("{PARKS} AND\n{PARK} AND\n{}", join(RIVER));
    let outer = JAMES.replace(r#"name:"Riverside Park""#, PARK);
    membership(&one, &s, &outer, 1);
    overflow(&one, &s, PARK, 2);
    membership(&two, &s, &both, 1);
    for text in [
        &both,
        &format!("{PARKS} AND -{}", join(RIVER)),
        &format!("name:impossible AND {}", join(RIVER)),
        &format!("* OR {}", join(RIVER)),
    ] {
        overflow(&one, &s, text, 2);
    }
    membership(&two, &s, &format!("{PARKS} AND -{}", join(RIVER)), 1);
    let QueryPlan::Fuzzy(plan) = one.parse_plan(&both).unwrap() else {
        panic!()
    };
    assert!(plan
        .search(&s, 1)
        .unwrap_err()
        .to_string()
        .contains("2 candidates"));
    let QueryPlan::Fuzzy(plan) = two.parse_plan(&both).unwrap() else {
        panic!()
    };
    let result = plan.search(&s, 1).unwrap();
    assert_eq!(result.hits[0].source_id, "osm:w570064954");
    let scored = TopDocs::with_limit(10).order_by_score();
    for q in routes(&two, &both) {
        assert!(s
            .search(&*q, &scored)
            .unwrap_err()
            .to_string()
            .contains("unscored"));
    }
    // Replacing only the inner population never changes the outer score.
    let exact = JAMES.replace("shape:polygon", "shape:polygon^2");
    let inner = exact.replace(r#"name:"James River""#, r#"label:$fuzzy("Jmaes River")"#);
    let baseline = s
        .search(&*two.parse_query(&exact).unwrap(), &scored)
        .unwrap();
    assert_eq!(baseline.len(), 1);
    for q in routes(&two, &inner) {
        assert_eq!(s.search(&*q, &scored).unwrap(), baseline);
    }
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for text in [PARK, &inner] {
        let error = writer
            .delete_query(two.parse_query(text).unwrap())
            .unwrap_err();
        assert!(error.to_string().contains("Searcher"));
    }
    writer.commit().unwrap();
    writer.wait_merging_threads().unwrap();
    assert_eq!(index.reader().unwrap().searcher().num_docs(), 5);
}

#[test]
fn policy_is_applied_inside_each_scope_after_validation() {
    let (_root, index) = replay();
    let s = index.reader().unwrap().searcher();
    let mut p = parser(&index, 1);
    let both = format!("{PARKS} AND {PARK} AND {}", join(RIVER));
    overflow(&p, &s, &both, 2);
    // One tenant owns only one park and one river line.
    p.set_scope_filter(
        p.parse_query("representation_id:a1140129908 OR representation_id:w324923313")
            .unwrap(),
    );
    membership(&p, &s, &both, 1);
    membership(&p, &s, PARK, 1);
    membership(&p, &s, RIVER, 1);
    membership(&p, &s, &join(""), 0);
    invalid(&p, &s, "-shape:line");
    invalid(&p, &s, &join("-shape:line"));
    // With no accessible rivers, nobody else's geometry may witness a match.
    p.set_scope_filter(
        parser(&index, 1)
            .parse_query("representation_id:a1140129908")
            .unwrap(),
    );
    membership(&p, &s, &both, 0);
}

#[test]
fn live_thresholds_and_stable_order_across_reload_and_merge() {
    let (root, index) = replay();
    let dir = root.path().join("index");
    let reader = index.reader().unwrap();
    let before = reader.searcher();
    let one = parser(&index, 1);
    let q = one.parse_query(RIVER).unwrap();
    assert!(before.search(&*q, &Count).is_err());
    let both = format!("{PARKS} AND {PARK} AND {}", join(RIVER));
    let parks = search(&dir, PARK, &[]);
    assert_eq!(parks, search(&dir, PARKS, FUZZY));
    assert_eq!(parks[0]["source_id"], "osm:w478351634");
    assert_eq!(search(&dir, PARK, &["--limit", "1"]), parks[..1]);
    let park = search(&dir, &both, &["--limit", "1"]);
    delete(&dir, "osm:w324923313");
    reader.reload().unwrap();
    assert_eq!(reader.searcher().search(&*q, &Count).unwrap(), 1);
    assert!(before.search(&*q, &Count).is_err());
    membership(&one, &reader.searcher(), &both, 1);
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
