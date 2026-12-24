//! Bounded lexical fuzzy matching with explicit candidate accounting.

use std::cmp::Ordering;

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::{BooleanQuery, DisjunctionMaxQuery, FuzzyTermQuery, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::{
    AsciiFoldingFilter, LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer, TokenStream,
};
use tantivy::{DocAddress, DocId, Index, Score, Searcher, SegmentOrdinal, SegmentReader, Term};

pub const NAME_TOKENIZER: &str = "riffle_name_v1";
pub const FOLDED_NAME_TOKENIZER: &str = "riffle_name_folded_v1";

#[derive(Clone, Copy, Debug)]
pub struct Fields {
    pub canonical: Field,
    pub folded: Field,
    pub stored: Field,
    pub identity: Field,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub address: DocAddress,
    pub source_id: String,
    pub name: String,
    pub edit_distance: usize,
    pub extra_tokens: usize,
    pub folded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub candidates: usize,
    pub hits: Vec<Hit>,
}

struct BoundedDocCollector {
    max_docs: usize,
}

struct BoundedSegmentCollector {
    segment_ord: SegmentOrdinal,
    max_docs: usize,
    count: usize,
    docs: Vec<DocId>,
}

struct BoundedDocs {
    count: usize,
    addresses: Vec<DocAddress>,
}

impl Collector for BoundedDocCollector {
    type Fruit = BoundedDocs;
    type Child = BoundedSegmentCollector;

    fn for_segment(
        &self,
        segment_ord: SegmentOrdinal,
        _reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        Ok(BoundedSegmentCollector {
            segment_ord,
            max_docs: self.max_docs,
            count: 0,
            docs: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, fruits: Vec<BoundedDocs>) -> tantivy::Result<Self::Fruit> {
        let count = fruits.iter().map(|fruit| fruit.count).sum();
        let addresses = if count <= self.max_docs {
            fruits
                .into_iter()
                .flat_map(|fruit| fruit.addresses)
                .collect()
        } else {
            Vec::new()
        };
        Ok(BoundedDocs { count, addresses })
    }
}

impl SegmentCollector for BoundedSegmentCollector {
    type Fruit = BoundedDocs;

    fn collect(&mut self, doc: DocId, _score: Score) {
        self.count += 1;
        if self.docs.len() < self.max_docs {
            self.docs.push(doc);
        }
    }

    fn harvest(self) -> Self::Fruit {
        BoundedDocs {
            count: self.count,
            addresses: self
                .docs
                .into_iter()
                .map(|doc| DocAddress::new(self.segment_ord, doc))
                .collect(),
        }
    }
}

pub fn register_tokenizers(index: &Index) {
    let canonical = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(256))
        .filter(LowerCaser)
        .build();
    let folded = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(256))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build();
    index.tokenizers().register(NAME_TOKENIZER, canonical);
    index.tokenizers().register(FOLDED_NAME_TOKENIZER, folded);
}

pub fn adaptive_distance(token: &str) -> u8 {
    match token.chars().count() {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    }
}

/// Search a complete, explicitly bounded fuzzy candidate population.
///
/// The optional filter participates in candidate generation. A result broader
/// than `max_candidates` is refused rather than partially ranked.
pub fn search(
    index: &Index,
    searcher: &Searcher,
    fields: Fields,
    input: &str,
    filter: Option<Box<dyn Query>>,
    limit: usize,
    max_candidates: usize,
) -> tantivy::Result<SearchResult> {
    if limit == 0 || max_candidates == 0 {
        return Err(tantivy::TantivyError::InvalidArgument(
            "limit and max_candidates must be positive".to_string(),
        ));
    }

    let canonical = analyze(index, NAME_TOKENIZER, input)?;
    let folded = analyze(index, FOLDED_NAME_TOKENIZER, input)?;
    if canonical.is_empty() {
        return Err(tantivy::TantivyError::InvalidArgument(
            "name query has no searchable tokens".to_string(),
        ));
    }

    let mut clauses = vec![name_query(fields, &canonical, &folded)];
    if let Some(filter) = filter {
        clauses.push(filter);
    }
    let query = BooleanQuery::intersection(clauses);
    let addresses = bounded_matches(searcher, &query, max_candidates)?;
    let candidates = addresses.len();
    let mut hits = Vec::with_capacity(candidates);
    for address in addresses {
        use tantivy::schema::Value;
        let doc: tantivy::TantivyDocument = searcher.doc(address)?;
        let source_id = stored_text(&doc, fields.identity).ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("missing stored source identity".into())
        })?;
        // Postings can combine tokens from different aliases. Require a
        // single stored value and analyzer to witness the entire query.
        let mut best = None;
        for label in doc.get_all(fields.stored) {
            let name = label.as_str().ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("invalid stored label".into())
            })?;
            for (tokenizer, tokens, is_folded) in [
                (NAME_TOKENIZER, &canonical, false),
                (FOLDED_NAME_TOKENIZER, &folded, true),
            ] {
                let candidate = analyze(index, tokenizer, name)?;
                if let Some(edit_distance) = token_cost(tokens, &candidate) {
                    let hit = Hit {
                        address,
                        source_id: source_id.clone(),
                        name: name.to_owned(),
                        edit_distance,
                        extra_tokens: candidate.len().saturating_sub(tokens.len()),
                        folded: is_folded,
                    };
                    if best
                        .as_ref()
                        .is_none_or(|old| compare_hits(&hit, old).is_lt())
                    {
                        best = Some(hit);
                    }
                }
            }
        }
        hits.extend(best);
    }

    hits.sort_by(compare_hits);
    hits.truncate(limit);
    Ok(SearchResult { candidates, hits })
}

/// Collect every candidate or fail before fetching stored documents.
pub fn bounded_matches(
    searcher: &Searcher,
    query: &dyn Query,
    max_candidates: usize,
) -> tantivy::Result<Vec<DocAddress>> {
    let candidates = searcher.search(
        query,
        &BoundedDocCollector {
            max_docs: max_candidates,
        },
    )?;
    if candidates.count > max_candidates {
        return Err(tantivy::TantivyError::InvalidArgument(format!(
            "query has {} candidates; refine it or raise the explicit {max_candidates}-candidate bound",
            candidates.count,
        )));
    }
    Ok(candidates.addresses)
}

fn name_query(fields: Fields, canonical: &[String], folded: &[String]) -> Box<dyn Query> {
    Box::new(DisjunctionMaxQuery::new(vec![
        per_field_query(fields.canonical, canonical),
        per_field_query(fields.folded, folded),
    ]))
}

fn per_field_query(field: Field, tokens: &[String]) -> Box<dyn Query> {
    let mut unique = tokens.to_vec();
    unique.sort();
    unique.dedup();
    let clauses = unique
        .into_iter()
        .map(|token| {
            let term = Term::from_field_text(field, &token);
            let distance = adaptive_distance(&token);
            if distance == 0 {
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)) as Box<dyn Query>
            } else {
                Box::new(FuzzyTermQuery::new(term, distance, true)) as Box<dyn Query>
            }
        })
        .collect();
    Box::new(BooleanQuery::intersection(clauses))
}

fn analyze(index: &Index, tokenizer_name: &str, text: &str) -> tantivy::Result<Vec<String>> {
    let mut analyzer = index.tokenizers().get(tokenizer_name).ok_or_else(|| {
        tantivy::TantivyError::InvalidArgument(format!(
            "tokenizer {tokenizer_name} is not registered"
        ))
    })?;
    let mut tokens = Vec::new();
    analyzer
        .token_stream(text)
        .process(&mut |token| tokens.push(token.text.clone()));
    Ok(tokens)
}

fn stored_text(doc: &tantivy::TantivyDocument, field: Field) -> Option<String> {
    use tantivy::schema::Value;
    doc.get_first(field)
        .and_then(|value| value.as_value().as_str())
        .map(str::to_string)
}

fn token_cost(query: &[String], candidate: &[String]) -> Option<usize> {
    query
        .iter()
        .map(|token| {
            candidate
                .iter()
                .map(|other| damerau_osa(token, other))
                .min()
                .filter(|cost| *cost <= adaptive_distance(token) as usize)
        })
        .sum()
}

fn compare_hits(left: &Hit, right: &Hit) -> Ordering {
    left.edit_distance
        .cmp(&right.edit_distance)
        .then_with(|| left.folded.cmp(&right.folded))
        .then_with(|| left.extra_tokens.cmp(&right.extra_tokens))
        .then_with(|| left.name.chars().count().cmp(&right.name.chars().count()))
        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        .then_with(|| left.source_id.cmp(&right.source_id))
}

fn damerau_osa(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut matrix = vec![vec![0usize; right.len() + 1]; left.len() + 1];
    for (row, value) in matrix.iter_mut().enumerate() {
        value[0] = row;
    }
    for (column, value) in matrix[0].iter_mut().enumerate() {
        *value = column;
    }
    for row in 1..=left.len() {
        for column in 1..=right.len() {
            let substitution = usize::from(left[row - 1] != right[column - 1]);
            matrix[row][column] = (matrix[row - 1][column] + 1)
                .min(matrix[row][column - 1] + 1)
                .min(matrix[row - 1][column - 1] + substitution);
            if row > 1
                && column > 1
                && left[row - 1] == right[column - 2]
                && left[row - 2] == right[column - 1]
            {
                matrix[row][column] = matrix[row][column].min(matrix[row - 2][column - 2] + 1);
            }
        }
    }
    matrix[left.len()][right.len()]
}

#[cfg(test)]
mod tests {
    use tantivy::schema::{
        IndexRecordOption, Schema, TextFieldIndexing, TextOptions, STORED, STRING,
    };
    use tantivy::{doc, IndexWriter};

    use super::*;

    fn fixture() -> tantivy::Result<(Index, Fields)> {
        let indexed = |tokenizer: &str| {
            TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(tokenizer)
                    .set_index_option(IndexRecordOption::WithFreqs),
            )
        };
        let mut schema = Schema::builder();
        let canonical = schema.add_text_field("name", indexed(NAME_TOKENIZER));
        let folded = schema.add_text_field("name_folded", indexed(FOLDED_NAME_TOKENIZER));
        let stored = schema.add_text_field("name_stored", STRING | STORED);
        let schema = schema.build();
        let index = Index::create_in_ram(schema);
        register_tokenizers(&index);
        let fields = Fields {
            canonical,
            folded,
            stored,
            identity: stored,
        };
        let mut writer: IndexWriter = index.writer(15_000_000)?;
        for name in ["Cadillac", "Traverse City", "L'Anse", "Å", "Lake City"] {
            writer.add_document(doc!(canonical => name, folded => name, stored => name))?;
        }
        writer.commit()?;
        Ok((index, fields))
    }

    #[test]
    fn adaptive_budget_and_transposition() {
        assert_eq!(adaptive_distance("ox"), 0);
        assert_eq!(adaptive_distance("ann"), 1);
        assert_eq!(adaptive_distance("cadillac"), 2);
        assert_eq!(damerau_osa("traverse", "travrese"), 1);
    }

    #[test]
    fn reranks_complete_candidates_and_folds_ascii() -> tantivy::Result<()> {
        let (index, fields) = fixture()?;
        let searcher = index.reader()?.searcher();
        let result = search(&index, &searcher, fields, "Cadilac", None, 5, 100)?;
        assert_eq!(result.hits[0].name, "Cadillac");
        assert_eq!(result.hits[0].edit_distance, 1);
        let result = search(&index, &searcher, fields, "Travrese Ctiy", None, 5, 100)?;
        assert_eq!(result.hits[0].name, "Traverse City");
        let result = search(&index, &searcher, fields, "A", None, 5, 100)?;
        assert_eq!(result.hits[0].name, "Å");
        assert!(result.hits[0].folded);
        Ok(())
    }

    #[test]
    fn refuses_partial_population() -> tantivy::Result<()> {
        let (index, fields) = fixture()?;
        let searcher = index.reader()?.searcher();
        let error = search(&index, &searcher, fields, "city", None, 5, 1).unwrap_err();
        assert!(error.to_string().contains("candidates"));
        Ok(())
    }
}
