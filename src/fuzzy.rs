//! Bounded lexical fuzzy matching with explicit candidate accounting.

use std::cmp::Ordering;

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::query::{
    BooleanQuery, DisjunctionMaxQuery, EnableScoring, FuzzyTermQuery, Query, TermQuery, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::{
    AsciiFoldingFilter, LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer, TokenStream,
    TokenizerManager,
};
use tantivy::{DocAddress, DocId, Index, Score, Searcher, SegmentOrdinal, SegmentReader, Term};

/// SimpleTokenizer tokens are measured in UTF-8 bytes before lowercasing.
pub const MAX_TOKEN_BYTES: usize = 255;
pub const MAX_QUERY_TOKENS: usize = 32;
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
        .filter(RemoveLongFilter::limit(MAX_TOKEN_BYTES + 1))
        .filter(LowerCaser)
        .build();
    let folded = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(MAX_TOKEN_BYTES + 1))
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

/// One validated label operation. Neither its posting approximation nor its
/// unverified filter can be extracted as public document membership.
#[derive(Clone, Debug)]
pub(crate) struct Prepared {
    fields: Fields,
    canonical: Vec<String>,
    folded: Vec<String>,
    max_candidates: usize,
    path: String,
}

impl Prepared {
    pub(crate) fn new(
        tokenizers: &TokenizerManager,
        fields: Fields,
        input: &str,
        max_candidates: usize,
        path: String,
    ) -> tantivy::Result<Self> {
        use tantivy::TantivyError::InvalidArgument;
        if max_candidates == 0 {
            return Err(InvalidArgument("max_candidates must be positive".into()));
        }
        // Inspect tokens before RemoveLongFilter can turn a malformed query into
        // a valid but broader one. Count repetitions before deduplicating postings.
        let mut simple = TextAnalyzer::from(SimpleTokenizer::default());
        let mut stream = simple.token_stream(input);
        let mut count = 0;
        while stream.advance() {
            count += 1;
            if count > MAX_QUERY_TOKENS {
                return Err(InvalidArgument(format!(
                    "$fuzzy accepts at most {MAX_QUERY_TOKENS} tokens"
                )));
            }
            if stream.token().text.len() > MAX_TOKEN_BYTES {
                return Err(InvalidArgument(format!(
                    "$fuzzy token exceeds {MAX_TOKEN_BYTES} bytes"
                )));
            }
        }
        if count == 0 {
            return Err(InvalidArgument("$fuzzy has no searchable tokens".into()));
        }
        let canonical = analyze(tokenizers, NAME_TOKENIZER, input)?;
        let folded = analyze(tokenizers, FOLDED_NAME_TOKENIZER, input)?;
        if canonical.len() != count || folded.len() != count {
            return Err(InvalidArgument("incompatible fuzzy analyzers".into()));
        }
        Ok(Self {
            fields,
            canonical,
            folded,
            max_candidates,
            path,
        })
    }

    pub(crate) fn compile(self, filter: Option<Box<dyn Query>>) -> Plan {
        let postings = name_query(self.fields, &self.canonical, &self.folded);
        let candidates = match filter {
            Some(filter) => {
                Box::new(BooleanQuery::intersection(vec![postings, filter])) as Box<dyn Query>
            }
            None => postings,
        };
        Plan {
            operation: self,
            candidates,
        }
    }

    fn witness(&self, searcher: &Searcher, address: DocAddress) -> tantivy::Result<Option<Hit>> {
        use tantivy::schema::Value;
        let doc: tantivy::TantivyDocument = searcher.doc(address)?;
        let source_id = stored_text(&doc, self.fields.identity).ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("missing stored source identity".into())
        })?;
        // Postings can combine tokens from different aliases. Require a
        // single stored value and analyzer to witness the entire query.
        let mut best = None;
        for label in doc.get_all(self.fields.stored) {
            let name = label.as_str().ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("invalid stored label".into())
            })?;
            for (tokenizer, tokens, is_folded) in [
                (NAME_TOKENIZER, &self.canonical, false),
                (FOLDED_NAME_TOKENIZER, &self.folded, true),
            ] {
                let candidate = analyze(searcher.index().tokenizers(), tokenizer, name)?;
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
        Ok(best)
    }
}

/// A complete document scope. Ranking is optional and never enters a join.
#[derive(Debug)]
pub struct Plan {
    operation: Prepared,
    candidates: Box<dyn Query>,
}

impl Clone for Plan {
    fn clone(&self) -> Self {
        Self {
            operation: self.operation.clone(),
            candidates: self.candidates.box_clone(),
        }
    }
}

impl Plan {
    fn verify(&self, searcher: &Searcher) -> tantivy::Result<SearchResult> {
        let addresses = collect_candidates(
            searcher,
            &*self.candidates,
            self.operation.max_candidates,
            &self.operation.path,
        )?;
        let candidates = addresses.len();
        let mut hits = Vec::with_capacity(candidates);
        for address in addresses {
            hits.extend(self.operation.witness(searcher, address)?);
        }
        Ok(SearchResult { candidates, hits })
    }

    /// Order all verified hits by lexical evidence before applying the result limit.
    pub fn search(&self, searcher: &Searcher, limit: usize) -> tantivy::Result<SearchResult> {
        if limit == 0 {
            return Err(tantivy::TantivyError::InvalidArgument(
                "limit must be positive".into(),
            ));
        }
        let mut result = self.verify(searcher)?;
        result.hits.sort_by(compare_hits);
        result.hits.truncate(limit);
        Ok(result)
    }

    pub(crate) fn into_query(self) -> Box<dyn Query> {
        Box::new(VerifiedQuery(self))
    }
}

#[derive(Clone, Debug)]
struct VerifiedQuery(Plan);

impl Query for VerifiedQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        use tantivy::TantivyError::InvalidArgument;
        if scoring.is_scoring_enabled() {
            return Err(InvalidArgument(
                "$fuzzy membership is unscored; use the ranked fuzzy plan".into(),
            ));
        }
        let searcher = scoring
            .searcher()
            .ok_or_else(|| InvalidArgument("$fuzzy membership requires a Searcher".into()))?;
        let result = self.0.verify(searcher)?;
        let mut sets = std::collections::HashMap::new();
        for hit in result.hits {
            let segment = searcher.segment_reader(hit.address.segment_ord);
            let docs = sets
                .entry(segment.segment_id())
                .or_insert_with(|| common::BitSet::with_max_value(segment.max_doc()));
            docs.insert(hit.address.doc_id);
        }
        Ok(Box::new(VerifiedWeight(sets)))
    }
}

// Membership is tied to this weight's Searcher, not cached on the Query.
struct VerifiedWeight(std::collections::HashMap<tantivy::index::SegmentId, common::BitSet>);

impl Weight for VerifiedWeight {
    fn scorer(
        &self,
        reader: &SegmentReader,
        _boost: Score,
    ) -> tantivy::Result<Box<dyn tantivy::query::Scorer>> {
        use tantivy::query::{BitSetDocSet, ConstScorer};
        let docs = self
            .0
            .get(&reader.segment_id())
            .cloned()
            .unwrap_or_else(|| common::BitSet::with_max_value(reader.max_doc()));
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(docs), 0.0)))
    }

    fn explain(
        &self,
        _reader: &SegmentReader,
        _doc: DocId,
    ) -> tantivy::Result<tantivy::query::Explanation> {
        Err(tantivy::TantivyError::InvalidArgument(
            "$fuzzy membership is unscored".into(),
        ))
    }
}

/// Typed convenience API. The same verifier serves the parsed language.
pub fn search(
    index: &Index,
    searcher: &Searcher,
    fields: Fields,
    input: &str,
    filter: Option<Box<dyn Query>>,
    limit: usize,
    max_candidates: usize,
) -> tantivy::Result<SearchResult> {
    Prepared::new(
        index.tokenizers(),
        fields,
        input,
        max_candidates,
        String::new(),
    )?
    .compile(filter)
    .search(searcher, limit)
}

/// Collect every candidate or fail before fetching stored documents.
pub fn bounded_matches(
    searcher: &Searcher,
    query: &dyn Query,
    max_candidates: usize,
) -> tantivy::Result<Vec<DocAddress>> {
    collect_candidates(searcher, query, max_candidates, "")
}

fn collect_candidates(
    searcher: &Searcher,
    query: &dyn Query,
    max_candidates: usize,
    path: &str,
) -> tantivy::Result<Vec<DocAddress>> {
    let candidates = searcher.search(
        query,
        &BoundedDocCollector {
            max_docs: max_candidates,
        },
    )?;
    if candidates.count > max_candidates {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}: ")
        };
        return Err(tantivy::TantivyError::InvalidArgument(format!(
            "{prefix}query has {} candidates; refine it or raise the explicit {max_candidates}-candidate bound",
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

fn analyze(
    tokenizers: &TokenizerManager,
    tokenizer_name: &str,
    text: &str,
) -> tantivy::Result<Vec<String>> {
    let mut analyzer = tokenizers.get(tokenizer_name).ok_or_else(|| {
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
