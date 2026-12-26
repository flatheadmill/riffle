use std::sync::Arc;

use raddle::{Child, Group, RaddlePlugin};
use riffle::fuzzy;
use riffle::query::{ExistsPlan, QueryParser, QueryPlan, RowPredicate as Row};
use riffle::query_grammar::{self, UserInputLeaf};
use tantivy::collector::Count;
use tantivy::indexer::NoMergePolicy;
use tantivy::query::{BooleanQuery, EmptyQuery, EnableScoring, Query, Weight};
use tantivy::schema::{Schema, TextFieldIndexing, TextOptions, STORED, STRING};
use tantivy::{DocSet, Index, IndexWriter, SegmentReader, TantivyDocument, Term, TERMINATED};

fn schema() -> tantivy::Result<Schema> {
    let mut builder = Schema::builder();
    builder.add_text_field("parent", STRING);
    builder.add_custom_field("geometry", "spatial", serde_json::json!({"index":"sphere"}));
    Group::add_to_schema(
        &mut builder,
        "history",
        [
            Child::u64(2, "year"),
            Child::string(5, "crop", true),
            Child::string(9, "comment", false),
        ],
    )?;
    Ok(builder.build())
}

#[test]
fn empty_index_rejects_invalid_groups_and_children_at_resolution() -> tantivy::Result<()> {
    let schema = schema()?;
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(riffle::spatial_plugin())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .create_in_ram()?;
    let searcher = index.reader()?.searcher();
    assert!(searcher.segment_readers().is_empty());
    for name in ["", "missing", "parent", "geometry"] {
        assert!(ExistsPlan::resolve(&schema, name, [Row::equal("crop", "red")]).is_err());
    }
    assert!(ExistsPlan::resolve(&schema, "history", []).is_err());
    for leaf in [
        Row::equal("parent", "red"),
        Row::equal("missing", "red"),
        Row::equal("year", "2020"),
        Row::equal("comment", ""),
        Row::u64_range("missing", 0, 1),
        Row::u64_range("crop", 0, 1),
        Row::u64_range("year", 1, 0),
        Row::u64_range("year", -1, 1),
        Row::u64_range("year", 0, i128::from(u64::MAX) + 1),
    ] {
        // Even a later leaf must resolve before any segment is visited.
        assert!(ExistsPlan::resolve(
            &schema,
            "history",
            [Row::equal("crop", "no such crop"), leaf]
        )
        .is_err());
    }
    let predicates = [
        Row::equal("crop", "red"),
        Row::u64_range("year", 0, u64::MAX),
    ];
    let plan = ExistsPlan::resolve(&schema, "history", predicates.clone())?;
    assert_eq!(searcher.search(&plan, &Count)?, 0);
    assert_eq!(plan.group(), "history");
    assert_eq!(plan.predicates().collect::<Vec<_>>(), predicates);
    assert!(plan
        .weight(EnableScoring::disabled_from_schema(
            &Schema::builder().build()
        ))
        .is_err());
    Ok(())
}

#[test]
fn row_calls_resolve_before_search_and_cannot_disappear_under_exclusion() -> tantivy::Result<()> {
    let schema = schema()?;
    let parser = QueryParser::new(
        schema.clone(),
        vec![schema.get_field("parent")?],
        Default::default(),
    );
    let one = parser
        .parse_query(r#"history:$exists(crop:Red AND crop:"red")"#)
        .unwrap();
    let plan = one.downcast_ref::<ExistsPlan>().unwrap();
    assert_eq!(plan.group(), "history");
    assert_eq!(
        plan.predicates().collect::<Vec<_>>(),
        [Row::equal("crop", "Red"), Row::equal("crop", "red")]
    );
    let call = "history:$exists(crop:Red)";
    let two = parser.parse_query(&format!("{call} AND {call}")).unwrap();
    let clauses = two.downcast_ref::<BooleanQuery>().unwrap().clauses();
    assert_eq!(clauses.len(), 2);
    assert!(clauses.iter().all(|(_, q)| q.is::<ExistsPlan>()));

    for bad in [
        "missing:$exists(crop:Red)",
        "parent:$exists(crop:Red)",
        "geometry:$exists(crop:Red)",
        "history.path:$exists(crop:Red)",
        "history:$exists(crop:x AND missing:y)",
        "history:$exists(parent:x)",
        "history:$exists(comment:x)",
        "history:$exists(year:2020)",
        "$exists(crop:Red)",
        "history:($exists(crop:Red))",
        "parent:(history:$exists(crop:Red))",
        "history:$exists(crop:Red OR crop:blue)",
        "history:$exists (crop:Red)",
        "history:$unknown(crop:Red)",
        "geometry:$within(1km, $query(history:$exists(comment:x)))",
        "geometry:$within(1km, $query(history:$exists(crop:)))",
    ] {
        let text = format!("parent:ok AND -{bad}");
        assert!(parser.parse_query(&text).is_err(), "{text}");
        let (ast, _) = query_grammar::parse_query_lenient(&text);
        assert!(
            parser.build_query_from_user_input_ast(ast.clone()).is_err(),
            "{text}"
        );
        for (query, errors) in [
            parser.parse_query_lenient(&text),
            parser.build_query_from_user_input_ast_lenient(ast),
        ] {
            assert!(
                query.is::<EmptyQuery>() && !errors.is_empty(),
                "{text}: {query:?}"
            );
        }
    }
    assert!(parser.parse_query(&format!("-{call}")).is_err());
    let empty = UserInputLeaf::RowExists {
        field: "history".into(),
        predicates: vec![],
    };
    assert!(parser
        .build_query_from_user_input_ast(empty.into())
        .is_err());
    Ok(())
}

fn scored(weight: &dyn Weight, reader: &SegmentReader) -> tantivy::Result<Vec<(u32, f32)>> {
    let mut hits = Vec::new();
    let mut scorer = weight.scorer(reader, 1.0)?;
    while scorer.doc() != TERMINATED {
        hits.push((scorer.doc(), scorer.score()));
        scorer.advance();
    }
    Ok(hits)
}

#[test]
fn one_weight_obeys_each_supplied_snapshot() -> tantivy::Result<()> {
    let mut builder = Schema::builder();
    let id = builder.add_text_field("parent", STRING);
    Group::add_to_schema(
        &mut builder,
        "history",
        [Child::u64(2, "year"), Child::string(5, "crop", true)],
    )?;
    let schema = builder.build();
    let group = Group::from_schema(&schema)?;
    let year = group.u64_field("year")?;
    let crop = group.string_field("crop")?;
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .create_in_ram()?;
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 30_000_000)?;
    writer.set_merge_policy(Box::new(NoMergePolicy));
    for (parent, data) in [
        ("first", vec![(Some(2020), "Red")]),
        ("split", vec![(Some(2019), "Red"), (Some(2020), "red")]),
        ("twice", vec![(Some(2021), "Red"), (Some(2020), "Red")]),
        ("zero", vec![(Some(0), "")]),
        ("missing", vec![(None, "")]),
        ("max", vec![(Some(u64::MAX), "Red")]),
    ] {
        let mut rows = vec![];
        for (number, name) in data {
            let mut row = group.row();
            if let Some(value) = number {
                row.set_u64(year, value)?;
            }
            row.set_str(crop, name)?;
            rows.push(row);
        }
        let mut document = TantivyDocument::new();
        document.add_text(id, parent);
        group.attach(&mut document, rows)?;
        writer.add_document(document)?;
    }
    writer.commit()?;

    let plan = ExistsPlan::resolve(
        &schema,
        "history",
        [
            Row::equal("crop", "Red"),
            Row::u64_range("year", 2020, 2021),
        ],
    )?;
    let weight = plan.weight(EnableScoring::disabled_from_schema(&schema))?;
    let old = index.reader()?.searcher();
    let segment = old.segment_reader(0);
    assert_eq!(scored(&*weight, segment)?, [(0, 1.0), (2, 1.0)]);
    assert_eq!(old.search(&plan, &Count)?, 2);

    let parser = QueryParser::for_index(&index, vec![]);
    // More witnesses don't change a call's score. Explicit duplicate
    // calls, unlike duplicate rows, contribute two parent scores.
    let red = "history:$exists(crop:Red)";
    for (text, score) in [(format!("{red}^3"), 3.), (format!("{red} OR {red}"), 2.)] {
        let query = parser.parse_query(&text).unwrap();
        let weight = query.weight(EnableScoring::enabled_from_searcher(&old))?;
        assert_eq!(
            scored(&*weight, segment)?,
            [(0, score), (1, score), (2, score), (5, score)]
        );
    }
    for (formula, count) in [
        ("crop:Red AND crop:red", 0),
        ("crop:Red AND crop:Red", 4),
        (r#"crop:"""#, 2),
    ] {
        let query = parser
            .parse_query(&format!("history:$exists({formula})"))
            .unwrap();
        assert_eq!(old.search(&*query, &Count)?, count);
    }
    // Parent "twice" has both years, but no row can witness both ranges.
    let impossible = ExistsPlan::resolve(
        &schema,
        "history",
        [
            Row::equal("crop", "Red"),
            Row::u64_range("year", 0, 2020),
            Row::u64_range("year", 2021, u64::MAX),
        ],
    )?;
    assert_eq!(old.search(&impossible, &Count)?, 0);
    assert!(weight.explain(segment, 1).is_err());
    let explanation = weight.explain(segment, 2)?.to_pretty_json();
    for term in ["history", "crop", "Red", "year", "2020", "2021"] {
        assert!(explanation.contains(term));
    }
    for (number, value, expected) in [(0, "", 3), (u64::MAX, "Red", 5)] {
        let filter = ExistsPlan::resolve(
            &schema,
            "history",
            [
                Row::u64_range("year", number, number),
                Row::equal("crop", value),
            ],
        )?;
        assert_eq!(
            scored(
                &*filter.weight(EnableScoring::enabled_from_searcher(&old))?,
                segment
            )?,
            [(expected, 1.0)]
        );
    }

    // Same segment ID as both snapshots below, but a caller-supplied alive restriction.
    let mut subset = tantivy::BitSet::with_max_value(segment.max_doc());
    subset.insert(0);
    let mut data = vec![];
    tantivy::fastfield::write_alive_bitset(&subset, &mut data)?;
    let alive = tantivy::fastfield::AliveBitSet::open(tantivy::directory::OwnedBytes::new(data));
    let restricted =
        SegmentReader::open_with_custom_alive_set(&index.searchable_segments()?[0], Some(alive))?;
    assert_eq!(scored(&*weight, &restricted)?, [(0, 1.0)]);

    writer.delete_term(Term::from_field_text(id, "first"));
    writer.commit()?;
    let new = index.reader()?.searcher();
    assert_eq!(segment.segment_id(), new.segment_reader(0).segment_id());
    assert_eq!(scored(&*weight, new.segment_reader(0))?, [(2, 1.0)]);
    assert_eq!(scored(&*weight, segment)?, [(0, 1.0), (2, 1.0)]);
    assert!(weight.explain(new.segment_reader(0), 0).is_err());
    Ok(())
}

#[test]
fn row_equality_is_exact_and_filters_before_the_fuzzy_bound() -> tantivy::Result<()> {
    let mut builder = Schema::builder();
    let analyzed = |tokenizer| {
        TextOptions::default()
            .set_indexing_options(TextFieldIndexing::default().set_tokenizer(tokenizer))
    };
    let fields = fuzzy::Fields {
        canonical: builder.add_text_field("name", analyzed(fuzzy::NAME_TOKENIZER)),
        folded: builder.add_text_field("folded", analyzed(fuzzy::FOLDED_NAME_TOKENIZER)),
        stored: builder.add_text_field("label", STORED),
        identity: builder.add_text_field("id", STRING | STORED),
    };
    Group::add_to_schema(&mut builder, "tags", [Child::string(1, "name", true)])?;
    let schema = builder.build();
    let group = Group::from_schema(&schema)?;
    let name = group.string_field("name")?;
    let index = Index::builder()
        .schema(schema.clone())
        .register_plugin(Arc::new(RaddlePlugin::new(&schema)?))
        .create_in_ram()?;
    fuzzy::register_tokenizers(&index);
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 30_000_000)?;
    for (id, value) in [("a", "École"), ("b", "E\u{301}cole"), ("c", "école")] {
        let mut doc = TantivyDocument::new();
        doc.add_text(fields.identity, id);
        for field in [fields.canonical, fields.folded, fields.stored] {
            doc.add_text(field, "School");
        }
        let mut row = group.row();
        row.set_str(name, value)?;
        group.attach(&mut doc, vec![row])?;
        writer.add_document(doc)?;
    }
    writer.commit()?;
    let searcher = index.reader()?.searcher();
    let mut parser = QueryParser::for_index(&index, vec![]);
    parser.register_fuzzy(fields, 1).unwrap();
    let call = r#"label:$fuzzy("Schol")"#;
    let query = parser.parse_query(call).unwrap();
    assert!(searcher
        .search(&*query, &Count)
        .unwrap_err()
        .to_string()
        .contains("3 candidates"));
    let text = format!("{call} AND tags:$exists(name:École)");
    let QueryPlan::Fuzzy(plan) = parser.parse_plan(&text).unwrap() else {
        panic!()
    };
    let result = plan.search(&searcher, 10)?;
    assert_eq!(result.candidates, 1);
    assert_eq!(result.hits.len(), 1);
    assert_eq!(result.hits[0].source_id, "a");
    Ok(())
}
