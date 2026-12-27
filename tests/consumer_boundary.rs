//! Boundary proofs for the consumer module: what its types must not offer.
use std::error::Error as _;
use std::ops::Deref;

use riffle::consumer::{
    inspect, Child, Declaration, Error, ErrorKind, Field, GeoJson, Group, Hit, Inspection, Limits,
    Maintenance, Merges, Prepared, Record, Row, Snapshot, Writer,
};
use tantivy::schema::Value as _;
use tempfile::TempDir;

const MEMORY: usize = 15_000_000;

// Ambiguity trick: inference is unique only when T lacks the forbidden trait.
macro_rules! assert_not_impl {
    ($t:ty: $($tr:tt)+) => {{
        trait Amb<A> { fn item() {} }
        impl<T: ?Sized> Amb<()> for T {}
        impl<T: ?Sized + $($tr)+> Amb<u8> for T {}
        let _ = <$t as Amb<_>>::item;
    }};
}

fn send_sync_static<T: Send + Sync + 'static>() {}
fn send<T: Send>() {}

#[test]
fn boundary_types_have_no_engine_conversions_or_deref() {
    assert_not_impl!(Error: From<tantivy::TantivyError>);
    assert_not_impl!(Error: From<riffle::query::QueryParserError>);
    assert_not_impl!(Error: From<std::io::Error>);
    assert_not_impl!(Error: From<serde_json::Error>);
    assert_not_impl!(Maintenance: Deref);
    assert_not_impl!(Maintenance: AsRef<tantivy::IndexWriter>);
    assert_not_impl!(Merges<'static>: Deref);
    assert_not_impl!(Writer<'static>: Deref);
    assert_not_impl!(Prepared<'static>: Deref);
    assert_not_impl!(Record<'static>: Deref);
    assert_not_impl!(Group: Deref);
    assert_not_impl!(Group: AsRef<raddle::Group>);
    assert_not_impl!(Child: Into<raddle::StringField>);
    assert_not_impl!(Child: Deref);
    assert_not_impl!(Row: Deref);
    assert_not_impl!(Row: Into<raddle::Row>);
    assert_not_impl!(Snapshot: Deref);
    assert_not_impl!(Inspection: Deref);
    assert_not_impl!(Hit: Deref);
    assert_not_impl!(Declaration: Deref);
    assert_not_impl!(Declaration: Clone);
    assert_not_impl!(Writer<'static>: AsRef<tantivy::IndexWriter>);
    assert_not_impl!(Snapshot: AsRef<tantivy::Searcher>);
    assert_not_impl!(Record<'static>: Into<tantivy::TantivyDocument>);
    assert_not_impl!(Field<GeoJson>: Copy);
    send_sync_static::<Error>();
    send_sync_static::<Snapshot>();
    send_sync_static::<Hit>();
    send_sync_static::<Declaration>();
    send::<Writer<'static>>();
}

struct Fields {
    number: Field<u64>,
    tag: Field<String>,
    blob: Field<Vec<u8>>,
}

fn declare() -> (Declaration, Fields) {
    let mut b = Declaration::builder();
    let number = b.unsigned("number").unwrap();
    b.labels("key", "alias", "terms", "folded").unwrap();
    let tag = b.text("tag").unwrap();
    let blob = b.bytes("blob").unwrap();
    (b.build().unwrap(), Fields { number, tag, blob })
}

const ONE: Limits = Limits {
    limit: 10,
    max_candidates: 10,
    max_results: 10,
};

#[test]
fn delete_and_add_order_within_one_batch() {
    let root = TempDir::new().unwrap();
    let (schema, f) = declare();
    let mut w = schema.create_writer(root.path(), MEMORY).unwrap();
    let mut a = schema.record("a").unwrap();
    a.unsigned(&f.number, 1).unwrap();
    w.add(a).unwrap();
    w.prepare("one").unwrap().publish().unwrap();

    // Replacement: delete the old row, then admit the new one.
    w.delete("a").unwrap();
    let mut a2 = schema.record("a").unwrap();
    a2.unsigned(&f.number, 2).unwrap();
    w.add(a2).unwrap();
    // Admit then delete in the same batch: gone.
    w.add(schema.record("b").unwrap()).unwrap();
    w.delete("b").unwrap();
    w.prepare("two").unwrap().publish().unwrap();
    let s = w.snapshot().unwrap();
    assert_eq!(s.num_docs(), 1);
    let hit = s.search("*", None, ONE).unwrap().next().unwrap().unwrap();
    assert_eq!(hit.identity, "a");
    assert_eq!(hit.unsigned(&f.number).unwrap(), Some(2));
    assert_eq!(s.count("key:b", 1).unwrap(), 0);
    w.finish().unwrap();
}

#[test]
fn collect_and_finish_never_move_the_generation() {
    let root = TempDir::new().unwrap();
    let (schema, _) = declare();
    let mut w = schema.create_writer(root.path(), MEMORY).unwrap();
    w.add(schema.record("a").unwrap()).unwrap();
    w.prepare("tag").unwrap().publish().unwrap();
    let published = w.generation().unwrap();
    // Pending, unpublished work must not ride along with collect or finish.
    w.add(schema.record("pending").unwrap()).unwrap();
    assert_eq!(w.snapshot().unwrap().num_docs(), 1);
    assert_eq!(inspect(root.path()).unwrap().payload(), Some("tag"));
    w.collect_garbage().unwrap();
    let after_gc = w.generation().unwrap();
    assert_eq!(
        (after_gc.opstamp, after_gc.payload.as_deref()),
        (published.opstamp, Some("tag"))
    );
    w.finish().unwrap();
    let w = schema.open_writer(root.path(), MEMORY).unwrap();
    let reopened = w.generation().unwrap();
    assert_eq!(
        (reopened.opstamp, reopened.payload.as_deref()),
        (published.opstamp, Some("tag"))
    );
    assert_eq!(w.snapshot().unwrap().num_docs(), 1);
    w.finish().unwrap();
}

#[test]
fn stored_values_keep_call_order_and_one_label_reaches_three_fields() {
    let root = TempDir::new().unwrap();
    let (schema, f) = declare();
    let mut w = schema.create_writer(root.path(), MEMORY).unwrap();
    let mut r = schema.record("a").unwrap();
    r.bytes(&f.blob, b"z").unwrap();
    r.text(&f.tag, "second").unwrap();
    r.label("Île Verte").unwrap();
    // A refused label must reach neither the stored aliases nor either analyzer.
    let over = format!("Refused {}", "z".repeat(65_530));
    assert_eq!(
        r.label(&over).unwrap_err().kind(),
        ErrorKind::InvalidArgument
    );
    r.text(&f.tag, "first").unwrap();
    r.unsigned(&f.number, 9).unwrap();
    r.label("North Market").unwrap();
    w.add(r).unwrap();
    w.prepare("p").unwrap().publish().unwrap();
    let s = w.snapshot().unwrap();
    let hit = s.search("*", None, ONE).unwrap().next().unwrap().unwrap();
    assert_eq!(hit.texts(&f.tag).unwrap(), ["second", "first"]);
    assert_eq!(s.count("terms:refused", 1).unwrap(), 0);
    assert_eq!(s.count("folded:refused", 1).unwrap(), 0);
    w.finish().unwrap();

    // Look underneath with the engine: stored order is call order, identity first.
    let index = riffle::open_opaque_index(root.path()).unwrap();
    let searcher = index.reader().unwrap().searcher();
    let doc: tantivy::TantivyDocument = searcher.doc(tantivy::DocAddress::new(0, 0)).unwrap();
    let schema = index.schema();
    let order: Vec<String> = doc
        .field_values()
        .map(|(field, value)| {
            let name = schema.get_field_name(field).to_owned();
            match value.as_str() {
                Some(text) => format!("{name}={text}"),
                None => name,
            }
        })
        .collect();
    assert_eq!(
        order,
        [
            "key=a",
            "blob",
            "tag=second",
            "alias=Île Verte",
            "tag=first",
            "number",
            "alias=North Market"
        ]
    );
    for (field, term) in [
        ("terms", "île"),
        ("folded", "ile"),
        ("terms", "market"),
        ("folded", "market"),
    ] {
        let field = schema.get_field(field).unwrap();
        let query = tantivy::query::TermQuery::new(
            tantivy::Term::from_field_text(field, term),
            tantivy::schema::IndexRecordOption::Basic,
        );
        assert_eq!(
            searcher.search(&query, &tantivy::collector::Count).unwrap(),
            1,
            "{term}"
        );
    }
}

#[test]
fn errors_carry_no_engine_object() {
    let root = TempDir::new().unwrap();
    let (schema, _) = declare();
    let mut w = schema.create_writer(root.path(), MEMORY).unwrap();
    let errors = vec![
        schema.create_writer(root.path(), MEMORY).err().unwrap(),
        w.prepare("").err().unwrap(),
        schema.record("").err().unwrap(),
        inspect(root.path().join("absent")).err().unwrap(),
    ];
    for error in &errors {
        assert!(error.source().is_none(), "{error:?}");
        let dynamic: &(dyn std::error::Error + 'static) = error;
        assert!(dynamic.downcast_ref::<tantivy::TantivyError>().is_none());
        assert!(!format!("{error:?}").is_empty() && !error.to_string().is_empty());
    }
    assert_eq!(errors[1].kind(), ErrorKind::InvalidArgument);
    // The refused empty payload must not have poisoned the writer.
    w.prepare("ok").unwrap().publish().unwrap();
    w.finish().unwrap();
}
